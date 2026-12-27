//! Owned-layer canonical `primChildren` normalization and `customData.nemeton`
//! enrichment engine with fail-closed validation, atomic rollback, and full
//! post-export round-trip verification.

pub(crate) mod confinement;
mod normalize;
pub(crate) mod plan;
pub(crate) mod verify;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use openusd::sdf::{ChildrenKey, FieldKey, Layer};
use openusd::vt::Value;
use thiserror::Error;
use usd_model::{EntityKey, HashDigest, SourceDocumentScope};

use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::plan::{EnrichmentAccumulator, plan_layer_canonicalization};
use crate::profile::enrichment::verify::{
    CustomDataEdit, LayerPlan, capture_composed_stage_snapshot, verify_composed_stage_round_trip,
    verify_layer_round_trip, verify_unedited_layer_identities,
};
use crate::profile::registry::{ProfileRegistry, ProfileRegistryError, read_layer_creator};
use crate::profile::schema::{ValidatedEngineeringProfile, compute_normalization_recipe_hash};

pub use crate::profile::enrichment::normalize::{
    NormalizationDiagnostic, NormalizationSkipReason, NormalizedParentRecord,
};

/// Top-level `customData` dictionary key authored by Nemeton profile enrichment.
pub const NEMETON_CUSTOM_DATA_KEY: &str = "nemeton";

/// Non-blocking or blocking diagnostic recorded while inspecting owned layers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EnrichmentDiagnostic {
    UnqualifiedIdentityAttribute {
        layer: String,
        prim_path: String,
        attribute: String,
        reason: String,
    },
    UnqualifiedDisplayAttribute {
        layer: String,
        prim_path: String,
        attribute: String,
        reason: String,
    },
    DuplicateIdentity {
        key: EntityKey,
        first_layer: String,
        first_prim_path: String,
        duplicate_layer: String,
        duplicate_prim_path: String,
    },
    NamespaceCollision {
        layer: String,
        prim_path: String,
        reason: String,
    },
}

/// Fail-closed error returned when engineering profile canonicalization or
/// enrichment cannot safely proceed.
#[derive(Debug, Error)]
pub enum EnrichmentError {
    #[error(
        "layer path '{}' is outside or not a confined regular file under owned root",
        path.display()
    )]
    NonOwnedLayer { path: PathBuf },

    #[error("layer '{}' must be an owned .usda layer for enrichment", path.display())]
    UnsupportedLayerFormat { path: PathBuf },

    #[error(transparent)]
    ProfileRegistry(#[from] ProfileRegistryError),

    #[error(
        "owned closure matched conflicting profiles '{first_profile}' and '{conflicting_profile}' at layer '{layer}'"
    )]
    MixedProfileLayers {
        first_profile: String,
        conflicting_profile: String,
        layer: String,
    },

    #[error("invalid authored layer structure in '{layer}' at '{parent_path}': {reason}")]
    InvalidLayerStructure {
        layer: String,
        parent_path: String,
        reason: String,
    },

    #[error(
        "profile '{profile_id}' ({profile_version}) enrichment blocked by {} conflict(s)",
        conflicts.len()
    )]
    BlockingConflicts {
        profile_id: String,
        profile_version: String,
        profile_hash: HashDigest,
        conflicts: Vec<EnrichmentDiagnostic>,
    },

    #[error("layer I/O error at '{}': {message}", path.display())]
    LayerIo { path: PathBuf, message: String },

    #[error("post-export round-trip verification failed for layer '{layer}': {reason}")]
    RoundTripVerification { layer: String, reason: String },
}

/// Summary of one prim enriched (or verified idempotently enriched) in an owned layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrichedPrimRecord {
    pub layer: String,
    pub prim_path: String,
    pub entity_key: EntityKey,
    pub native_id: String,
    pub display_name: Option<String>,
    pub type_entity_key: Option<EntityKey>,
    pub already_enriched: bool,
}

/// Derived engineering type entry indexed from instance attributes without
/// authoring any synthetic USD prims.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivedTypeRecord {
    pub entity_key: EntityKey,
    pub native_type_id: String,
    pub type_name: Option<String>,
    pub instance_keys: Vec<EntityKey>,
}

/// Complete report produced when a canonical closure matches an engineering profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrichmentReport {
    pub profile_id: String,
    pub profile_version: String,
    pub profile_hash: HashDigest,
    pub normalization_recipe_hash: HashDigest,
    pub source_system: String,
    pub enriched_prims: Vec<EnrichedPrimRecord>,
    pub derived_types: Vec<DerivedTypeRecord>,
    pub unqualified_diagnostics: Vec<EnrichmentDiagnostic>,
    pub normalized_parents: Vec<NormalizedParentRecord>,
    pub normalization_diagnostics: Vec<NormalizationDiagnostic>,
    pub generic_prim_count: usize,
    pub already_enriched_count: usize,
}

/// Result of running declarative profile canonicalization and enrichment over an
/// owned canonical closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EnrichmentOutcome {
    GenericUnmatched,
    Enriched(EnrichmentReport),
}

/// Deterministically normalizes eligible `primChildren` and enriches owned
/// canonical `.usda` layers under `owned_root` with namespaced `customData.nemeton`
/// engineering identity records when a single profile in `registry` matches the
/// closure and enables `capabilities.engineering_identity`.
///
/// The operation is fail-closed: all confinement, profile-matching, `primChildren`
/// structural integrity, duplicate-key, and namespace-collision checks complete in
/// memory before any layer file is written. After exporting modified layers
/// atomically as `.usda`, every modified layer is re-opened and verified for full
/// authored-field and composed-stage equivalence. Any export or verification
/// failure restores every exported file back to its pre-edit bytes (surfacing any
/// restoration I/O errors in the returned error).
pub fn enrich_canonical_closure(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    source_extension: Option<&str>,
    registry: &ProfileRegistry,
) -> Result<EnrichmentOutcome, EnrichmentError> {
    let targets = validate_owned_layers(owned_root, owned_layers)?;

    let mut opened_layers: Vec<(OwnedLayerTarget, Layer)> = Vec::with_capacity(targets.len());
    let mut selected_profile: Option<&ValidatedEngineeringProfile> = None;

    for target in targets {
        let layer = open_owned_layer(&target)?;
        let creator = read_layer_creator(&layer).map_err(|message| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        })?;
        if let Some(matched) = registry.match_layer_creator(creator.as_deref(), source_extension)? {
            match selected_profile {
                None => selected_profile = Some(matched),
                Some(first) if first.profile().profile_id != matched.profile().profile_id => {
                    return Err(EnrichmentError::MixedProfileLayers {
                        first_profile: first.profile().profile_id.clone(),
                        conflicting_profile: matched.profile().profile_id.clone(),
                        layer: target.rel_posix.clone(),
                    });
                }
                Some(_) => {}
            }
        }
        opened_layers.push((target, layer));
    }

    let Some(selected) = selected_profile else {
        return Ok(EnrichmentOutcome::GenericUnmatched);
    };
    if !selected.supports_engineering_identity() {
        return Ok(EnrichmentOutcome::GenericUnmatched);
    }
    let profile = selected.profile();
    let permit_safe_sibling_sort = selected.permits_safe_sibling_sort();
    let normalization_recipe_hash =
        compute_normalization_recipe_hash(selected.profile_hash(), permit_safe_sibling_sort);

    let mut acc = EnrichmentAccumulator::default();
    let mut layer_plans: Vec<LayerPlan> = Vec::with_capacity(opened_layers.len());

    for (target, layer) in &opened_layers {
        let plan = plan_layer_canonicalization(
            target,
            layer.data(),
            profile,
            permit_safe_sibling_sort,
            source_scope,
            &mut acc,
        )?;
        layer_plans.push(plan);
    }

    if !acc.blocking_conflicts.is_empty() {
        return Err(EnrichmentError::BlockingConflicts {
            profile_id: profile.profile_id.clone(),
            profile_version: profile.profile_version.clone(),
            profile_hash: selected.profile_hash(),
            conflicts: acc.blocking_conflicts,
        });
    }

    apply_and_verify_layer_plans(owned_root, &mut opened_layers, &layer_plans, source_scope)?;

    Ok(EnrichmentOutcome::Enriched(EnrichmentReport {
        profile_id: profile.profile_id.clone(),
        profile_version: profile.profile_version.clone(),
        profile_hash: selected.profile_hash(),
        normalization_recipe_hash,
        source_system: profile.source_system.clone(),
        enriched_prims: acc.enriched_prims,
        derived_types: acc.derived_types.into_values().collect(),
        unqualified_diagnostics: acc.unqualified_diagnostics,
        normalized_parents: acc.normalized_parents,
        normalization_diagnostics: acc.normalization_diagnostics,
        generic_prim_count: acc.generic_prim_count,
        already_enriched_count: acc.already_enriched_count,
    }))
}

/// Applies planned owned-layer edits atomically as `.usda`, verifies full
/// authored-field and composed-stage round-trip equivalence, and rolls back
/// all exported files to their pre-edit bytes on any error.
pub(crate) fn apply_and_verify_layer_plans(
    owned_root: &Path,
    opened_layers: &mut [(OwnedLayerTarget, Layer)],
    layer_plans: &[LayerPlan],
    source_scope: &SourceDocumentScope,
) -> Result<(), EnrichmentError> {
    let any_edits = layer_plans.iter().any(LayerPlan::has_edits);
    let baseline_stage = if any_edits {
        match opened_layers.first() {
            Some((root_target, _)) => {
                Some(capture_composed_stage_snapshot(owned_root, root_target)?)
            }
            None => None,
        }
    } else {
        None
    };

    let mut pre_edit_bytes: Vec<Option<Vec<u8>>> = Vec::with_capacity(opened_layers.len());
    if any_edits {
        for ((target, _), plan) in opened_layers.iter().zip(layer_plans) {
            if plan.has_edits() {
                let bytes = fs::read(&target.path).map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to snapshot pre-edit layer bytes: {err}"),
                })?;
                pre_edit_bytes.push(Some(bytes));
            } else {
                pre_edit_bytes.push(None);
            }
        }
    }

    let mut exported_backups: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let apply_and_verify = (|| -> Result<(), EnrichmentError> {
        for (index, ((target, layer), plan)) in
            opened_layers.iter_mut().zip(layer_plans).enumerate()
        {
            if !plan.has_edits() {
                continue;
            }
            layer
                .edit(|edit| {
                    let data = edit.data_mut();
                    for (parent_path, sorted_children) in &plan.planned_prim_children_edits {
                        data.set_field(
                            parent_path,
                            ChildrenKey::PrimChildren.as_str(),
                            Value::TokenVec(sorted_children.clone()),
                        );
                    }
                    for (prim_path, edit_action) in &plan.planned_custom_data_edits {
                        match edit_action {
                            CustomDataEdit::Set(merged_custom_data) => {
                                data.set_field(
                                    prim_path,
                                    FieldKey::CustomData.as_str(),
                                    Value::Dictionary(merged_custom_data.clone()),
                                );
                            }
                            CustomDataEdit::Clear => {
                                data.erase_field(prim_path, FieldKey::CustomData.as_str());
                            }
                        }
                    }
                    Ok(())
                })
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to stage canonical layer edits: {err}"),
                })?;
            if let Some(original_bytes) = pre_edit_bytes[index].take() {
                exported_backups.push((target.path.clone(), original_bytes));
            }
            layer
                .export_as_usda(&target.path_str)
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to export canonical layer as usda: {err}"),
                })?;
        }

        let mut verified_keys: BTreeSet<EntityKey> = BTreeSet::new();
        for ((target, layer), plan) in opened_layers.iter().zip(layer_plans) {
            if plan.has_edits() {
                verify_layer_round_trip(target, plan, source_scope, &mut verified_keys)?;
            } else {
                verify_unedited_layer_identities(
                    target,
                    layer.data(),
                    &plan.expected_prims,
                    source_scope,
                    &mut verified_keys,
                )?;
            }
        }

        if let (Some(baseline), Some((root_target, _))) =
            (baseline_stage.as_ref(), opened_layers.first())
        {
            verify_composed_stage_round_trip(owned_root, root_target, baseline)?;
        }

        Ok(())
    })();

    if let Err(err) = apply_and_verify {
        return Err(rollback_exported_layers(&exported_backups, err));
    }

    Ok(())
}

fn rollback_exported_layers(
    exported_backups: &[(PathBuf, Vec<u8>)],
    err: EnrichmentError,
) -> EnrichmentError {
    let mut rollback_failures: Vec<String> = Vec::new();
    for (path, original_bytes) in exported_backups.iter().rev() {
        if let Err(io_err) = fs::write(path, original_bytes) {
            rollback_failures.push(format!("'{}': {io_err}", path.display()));
        }
    }
    if rollback_failures.is_empty() {
        return err;
    }
    let detail = format!("; rollback incomplete for {}", rollback_failures.join(", "));
    match err {
        EnrichmentError::LayerIo { path, mut message } => {
            message.push_str(&detail);
            EnrichmentError::LayerIo { path, message }
        }
        EnrichmentError::RoundTripVerification { layer, mut reason } => {
            reason.push_str(&detail);
            EnrichmentError::RoundTripVerification { layer, reason }
        }
        other => other,
    }
}
