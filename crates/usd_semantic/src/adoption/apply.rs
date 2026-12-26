//! Selective canonical `customData.nemeton` enrichment for generic USD models
//! using the shared atomic writer and round-trip verification engine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use openusd::sdf::{AbstractData, ChildrenKey, Data, Layer, Path as SdfPath};
use openusd::tf::Token;
use openusd::vt::{Dictionary, Value};
use thiserror::Error;
use usd_model::{HashDigest, SourceDocumentScope};

use crate::adoption::preview::{
    AdoptionConflict, PlannedSelectiveAdoption, SelectiveAdoptionPreview, SelectiveAdoptionSpec,
    plan_selective_adoption,
};
use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::verify::{ExpectedEnrichedPrim, LayerPlan};
use crate::profile::enrichment::{EnrichmentError, apply_and_verify_layer_plans};

/// Fail-closed error returned when selective adoption cannot safely apply.
#[derive(Debug, Error)]
pub enum AdoptionApplyError {
    #[error(
        "selective adoption preview is stale: expected matched prim set hash {expected}, found {actual}"
    )]
    StaleMatchSet {
        expected: HashDigest,
        actual: HashDigest,
    },

    #[error("selective adoption blocked by {} conflict(s)", conflicts.len())]
    BlockingConflicts { conflicts: Vec<AdoptionConflict> },

    #[error(transparent)]
    Enrichment(#[from] EnrichmentError),
}

/// Summary of an applied (or idempotently no-op) generic USD selective adoption run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectiveAdoptionApplyReport {
    pub enriched_count: u64,
    pub already_adopted_count: u64,
    pub untouched_generic_count: u64,
    pub modified_layers: Vec<String>,
    pub matched_prim_set_hash: HashDigest,
}

/// Single-pass validated selective adoption plan holding both the preview summary
/// and the precomputed per-layer edits ready to apply to a target closure directory
/// without re-running stage composition or conflict validation.
pub struct PreparedSelectiveAdoption {
    planned: PlannedSelectiveAdoption,
    source_scope: SourceDocumentScope,
}

impl PreparedSelectiveAdoption {
    /// Returns the deterministic preview computed for this prepared adoption plan.
    #[must_use]
    pub fn preview(&self) -> &SelectiveAdoptionPreview {
        &self.planned.preview
    }

    /// Applies the already-validated selective adoption edits directly to `target_root`
    /// and `target_layers` (aligned by relative POSIX layer path), verifying conflicts,
    /// `expected_matched_prim_set_hash`, and full post-export round-trip equivalence.
    ///
    /// Performs zero disk writes when `to_enrich_count == 0`, preserves original
    /// `primChildren` order with zero sibling sorting, and never re-runs stage planning.
    pub fn apply_to_directory(
        self,
        target_root: &Path,
        target_layers: &[PathBuf],
        expected_matched_prim_set_hash: &HashDigest,
    ) -> Result<SelectiveAdoptionApplyReport, AdoptionApplyError> {
        if !self.planned.preview.conflicts.is_empty() {
            return Err(AdoptionApplyError::BlockingConflicts {
                conflicts: self.planned.preview.conflicts,
            });
        }
        if self.planned.preview.matched_prim_set_hash != *expected_matched_prim_set_hash {
            return Err(AdoptionApplyError::StaleMatchSet {
                expected: *expected_matched_prim_set_hash,
                actual: self.planned.preview.matched_prim_set_hash,
            });
        }

        if self.planned.preview.to_enrich_count == 0 {
            return Ok(SelectiveAdoptionApplyReport {
                enriched_count: 0,
                already_adopted_count: self.planned.preview.already_adopted_count,
                untouched_generic_count: self.planned.preview.untouched_generic_count,
                modified_layers: Vec::new(),
                matched_prim_set_hash: self.planned.preview.matched_prim_set_hash,
            });
        }

        type PlannedLayerPayload = (Vec<(SdfPath, Dictionary)>, Vec<ExpectedEnrichedPrim>);
        let mut planned_by_rel_posix: BTreeMap<String, PlannedLayerPayload> = BTreeMap::new();
        for (((target, _), edits), expected) in self
            .planned
            .opened_layers
            .into_iter()
            .zip(self.planned.per_layer_custom_data_edits)
            .zip(self.planned.per_layer_expected_prims)
        {
            planned_by_rel_posix.insert(target.rel_posix, (edits, expected));
        }

        let target_targets = validate_owned_layers(target_root, target_layers)?;
        let mut opened_targets: Vec<(OwnedLayerTarget, Layer)> =
            Vec::with_capacity(target_targets.len());
        let mut layer_plans: Vec<LayerPlan> = Vec::with_capacity(target_targets.len());
        let mut modified_layers: Vec<String> = Vec::new();

        for target in target_targets {
            let Some((custom_data_edits, expected_prims)) =
                planned_by_rel_posix.remove(&target.rel_posix)
            else {
                return Err(AdoptionApplyError::Enrichment(EnrichmentError::LayerIo {
                    path: target.path,
                    message: format!(
                        "target layer '{}' was not present in the prepared selective adoption plan",
                        target.rel_posix
                    ),
                }));
            };
            let layer = open_owned_layer(&target)?;
            let has_edits = !custom_data_edits.is_empty();
            let (baseline_data, expected_prim_children) = if has_edits {
                modified_layers.push(target.rel_posix.clone());
                let baseline =
                    Data::from_abstract(layer.data()).map_err(|err| EnrichmentError::LayerIo {
                        path: target.path.clone(),
                        message: format!("failed to snapshot authored layer data: {err}"),
                    })?;
                let prim_children = snapshot_existing_prim_children(&target, layer.data())?;
                (Some(baseline), prim_children)
            } else {
                (None, BTreeMap::new())
            };

            layer_plans.push(LayerPlan {
                baseline_data,
                expected_prim_children,
                planned_prim_children_edits: Vec::new(),
                planned_custom_data_edits: custom_data_edits,
                expected_prims,
            });
            opened_targets.push((target, layer));
        }

        if !planned_by_rel_posix.is_empty() {
            let missing: Vec<String> = planned_by_rel_posix.into_keys().collect();
            return Err(AdoptionApplyError::Enrichment(EnrichmentError::LayerIo {
                path: target_root.to_path_buf(),
                message: format!(
                    "target closure is missing prepared layer(s): {}",
                    missing.join(", ")
                ),
            }));
        }

        apply_and_verify_layer_plans(
            target_root,
            &mut opened_targets,
            &layer_plans,
            &self.source_scope,
        )?;

        Ok(SelectiveAdoptionApplyReport {
            enriched_count: self.planned.preview.to_enrich_count,
            already_adopted_count: self.planned.preview.already_adopted_count,
            untouched_generic_count: self.planned.preview.untouched_generic_count,
            modified_layers,
            matched_prim_set_hash: self.planned.preview.matched_prim_set_hash,
        })
    }
}

/// Validates and prepares a single-pass selective adoption plan over an owned `.usda`
/// closure without writing any files.
pub fn prepare_selective_adoption(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    spec: &SelectiveAdoptionSpec,
) -> Result<PreparedSelectiveAdoption, EnrichmentError> {
    let planned = plan_selective_adoption(owned_root, owned_layers, source_scope, spec)?;
    Ok(PreparedSelectiveAdoption {
        planned,
        source_scope: source_scope.clone(),
    })
}

fn snapshot_existing_prim_children(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
) -> Result<BTreeMap<SdfPath, Vec<Token>>, EnrichmentError> {
    let mut expected: BTreeMap<SdfPath, Vec<Token>> = BTreeMap::new();
    for spec_path in data.spec_paths() {
        let raw_children = data
            .try_field(&spec_path, ChildrenKey::PrimChildren.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read primChildren at {spec_path}: {err}"),
            })?;
        if let Some(Value::TokenVec(tokens)) = raw_children.as_deref() {
            expected.insert(spec_path, tokens.clone());
        }
    }
    Ok(expected)
}
