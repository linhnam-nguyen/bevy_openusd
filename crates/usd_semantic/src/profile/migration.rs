//! Single-pass canonical working-tree engineering profile migration planner
//! and atomic verified applier.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use openusd::sdf::{Data, FieldKey, Layer, Path as SdfPath, SpecType, Specifier};
use openusd::vt::{Dictionary, Value};
use thiserror::Error;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, EntityKey, HashDigest, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, ProfileMigrationSummary, SourceDocumentScope,
};

use crate::adoption::GENERIC_ADOPTION_SOURCE_SYSTEM;
use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::plan::{
    build_nemeton_dictionary, collect_class_subtrees_from_data,
    collect_internal_prototype_prefixes_from_data, has_ancestor_in_set, is_excluded_prim,
    matches_boundary_from_data, parse_nemeton_identity, read_identity_value_from_data,
    read_optional_derived_type_from_data, read_optional_display_name_from_data,
    read_prim_specifier_from_data,
};
use crate::profile::enrichment::verify::{
    CustomDataEdit, ExpectedEnrichedPrim, ExpectedRemovedNemetonPrim, LayerPlan,
    snapshot_existing_prim_children,
};
use crate::profile::enrichment::{
    EnrichmentDiagnostic, EnrichmentError, NEMETON_CUSTOM_DATA_KEY, apply_and_verify_layer_plans,
};
use crate::profile::schema::{ValidatedEngineeringProfile, compute_normalization_recipe_hash};

const PROFILE_MIGRATION_PLAN_HASH_DOMAIN: &[u8] = b"nemeton.profile-migration-plan.v1\0";

/// Fail-closed error returned when a planned profile migration cannot safely apply.
#[derive(Debug, Error)]
pub enum ProfileMigrationApplyError {
    #[error("profile migration plan is stale: expected {expected}, found {actual}")]
    StalePlan {
        expected: HashDigest,
        actual: HashDigest,
    },

    #[error("profile migration blocked by {count} unresolved prim(s)")]
    UnresolvedMigration { count: usize },

    #[error("profile migration blocked by {} conflict(s)", conflicts.len())]
    BlockingConflicts {
        conflicts: Vec<EnrichmentDiagnostic>,
    },

    #[error(transparent)]
    Enrichment(#[from] EnrichmentError),
}

/// Deterministic preview plan produced by inspecting owned `.usda` layers
/// against a target installed engineering profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileMigrationPlan {
    pub prior_profile_hash: Option<HashDigest>,
    pub target_profile_id: String,
    pub target_profile_version: String,
    pub target_profile_hash: HashDigest,
    pub normalization_recipe_hash: HashDigest,
    pub source_system: String,
    pub summary: ProfileMigrationSummary,
    pub affected_layers: Vec<String>,
    pub untouched_generic_adoption_count: usize,
    pub requires_canonical_usda_write: bool,
    pub enriched_instance_count: u64,
    pub derived_type_count: u64,
    pub blocking_conflicts: Vec<EnrichmentDiagnostic>,
    pub plan_hash: HashDigest,
}

/// Summary returned after applying a prepared profile migration to canonical `.usda` layers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileMigrationApplyReport {
    pub summary: ProfileMigrationSummary,
    pub modified_layers: Vec<String>,
    pub untouched_generic_adoption_count: usize,
    pub enriched_instance_count: u64,
    pub derived_type_count: u64,
    pub normalization_recipe_hash: HashDigest,
    pub plan_hash: HashDigest,
}

struct PlannedMigrationLayer {
    planned_custom_data_edits: Vec<(SdfPath, CustomDataEdit)>,
    expected_prims: Vec<ExpectedEnrichedPrim>,
    expected_removed_prims: Vec<ExpectedRemovedNemetonPrim>,
}

/// Single-pass validated profile migration holding both the immutable preview
/// plan and the precomputed per-layer canonical edits ready for atomic apply.
pub struct PreparedProfileMigration {
    plan: ProfileMigrationPlan,
    source_scope: SourceDocumentScope,
    planned_layers: BTreeMap<String, PlannedMigrationLayer>,
}

impl PreparedProfileMigration {
    /// Returns the deterministic migration plan computed for this prepared migration.
    #[must_use]
    pub fn plan(&self) -> &ProfileMigrationPlan {
        &self.plan
    }

    /// Applies the precomputed canonical `.usda` edits to `target_root` and
    /// `target_layers` (aligned by relative POSIX layer path), verifying
    /// `expected_plan_hash`, zero conflicts, zero unresolved prims, and full
    /// post-export authored-field and composed-stage round-trip equivalence.
    ///
    /// Performs zero disk writes when `requires_canonical_usda_write` is `false`.
    pub fn apply_to_directory(
        self,
        target_root: &Path,
        target_layers: &[PathBuf],
        expected_plan_hash: &HashDigest,
    ) -> Result<ProfileMigrationApplyReport, ProfileMigrationApplyError> {
        if self.plan.plan_hash != *expected_plan_hash {
            return Err(ProfileMigrationApplyError::StalePlan {
                expected: *expected_plan_hash,
                actual: self.plan.plan_hash,
            });
        }
        if !self.plan.blocking_conflicts.is_empty() {
            return Err(ProfileMigrationApplyError::BlockingConflicts {
                conflicts: self.plan.blocking_conflicts,
            });
        }
        if self.plan.summary.unresolved_count > 0 {
            return Err(ProfileMigrationApplyError::UnresolvedMigration {
                count: self.plan.summary.unresolved_count,
            });
        }

        if !self.plan.requires_canonical_usda_write {
            return Ok(ProfileMigrationApplyReport {
                summary: self.plan.summary,
                modified_layers: Vec::new(),
                untouched_generic_adoption_count: self.plan.untouched_generic_adoption_count,
                enriched_instance_count: self.plan.enriched_instance_count,
                derived_type_count: self.plan.derived_type_count,
                normalization_recipe_hash: self.plan.normalization_recipe_hash,
                plan_hash: self.plan.plan_hash,
            });
        }

        let mut planned_by_rel_posix = self.planned_layers;
        let target_targets = validate_owned_layers(target_root, target_layers)?;
        let mut opened_targets: Vec<(OwnedLayerTarget, Layer)> =
            Vec::with_capacity(target_targets.len());
        let mut layer_plans: Vec<LayerPlan> = Vec::with_capacity(target_targets.len());
        let mut modified_layers: Vec<String> = Vec::new();

        for target in target_targets {
            let Some(planned_layer) = planned_by_rel_posix.remove(&target.rel_posix) else {
                return Err(ProfileMigrationApplyError::Enrichment(
                    EnrichmentError::LayerIo {
                        path: target.path,
                        message: format!(
                            "target layer '{}' was not present in the prepared profile migration plan",
                            target.rel_posix
                        ),
                    },
                ));
            };
            let layer = open_owned_layer(&target)?;
            let has_edits = !planned_layer.planned_custom_data_edits.is_empty();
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
                planned_custom_data_edits: planned_layer.planned_custom_data_edits,
                expected_prims: planned_layer.expected_prims,
                expected_removed_prims: planned_layer.expected_removed_prims,
            });
            opened_targets.push((target, layer));
        }

        if !planned_by_rel_posix.is_empty() {
            let missing: Vec<String> = planned_by_rel_posix.into_keys().collect();
            return Err(ProfileMigrationApplyError::Enrichment(
                EnrichmentError::LayerIo {
                    path: target_root.to_path_buf(),
                    message: format!(
                        "target closure is missing prepared layer(s): {}",
                        missing.join(", ")
                    ),
                },
            ));
        }

        apply_and_verify_layer_plans(
            target_root,
            &mut opened_targets,
            &layer_plans,
            &self.source_scope,
        )?;

        Ok(ProfileMigrationApplyReport {
            summary: self.plan.summary,
            modified_layers,
            untouched_generic_adoption_count: self.plan.untouched_generic_adoption_count,
            enriched_instance_count: self.plan.enriched_instance_count,
            derived_type_count: self.plan.derived_type_count,
            normalization_recipe_hash: self.plan.normalization_recipe_hash,
            plan_hash: self.plan.plan_hash,
        })
    }
}

struct PriorNemetonInfo {
    eng_key: EngineeringEntityKey,
    type_key: Option<EngineeringEntityKey>,
    nemeton_dict: Dictionary,
    unrelated: HashMap<String, Value>,
}

/// Plans a deterministic canonical `.usda` profile migration over owned layers
/// under `owned_root` without mutating any files on disk.
///
/// Generic selective adoption prims (`customData.nemeton.source == "generic_adoption"`)
/// and authored type prims are preserved untouched. Any missing/unqualified native
/// identity on a previously enriched prim or duplicate identity collision is
/// recorded as `Unresolved` and blocks [`PreparedProfileMigration::apply_to_directory`]
/// fail-closed.
pub fn plan_profile_migration(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    prior_profile_id: Option<&str>,
    prior_profile_version: Option<&str>,
    prior_profile_hash: Option<HashDigest>,
    target_profile: &ValidatedEngineeringProfile,
) -> Result<PreparedProfileMigration, EnrichmentError> {
    let targets = validate_owned_layers(owned_root, owned_layers)?;
    let profile = target_profile.profile();
    let target_profile_hash = target_profile.profile_hash();
    let normalization_recipe_hash = compute_normalization_recipe_hash(
        target_profile_hash,
        target_profile.permits_safe_sibling_sort(),
    );

    if !target_profile.supports_engineering_identity() {
        let mut planned_layers = BTreeMap::new();
        for target in targets {
            let _ = open_owned_layer(&target)?;
            planned_layers.insert(
                target.rel_posix,
                PlannedMigrationLayer {
                    planned_custom_data_edits: Vec::new(),
                    expected_prims: Vec::new(),
                    expected_removed_prims: Vec::new(),
                },
            );
        }
        let summary = ProfileMigrationSummary {
            prior_profile_id: prior_profile_id.map(str::to_owned),
            prior_profile_version: prior_profile_version.map(str::to_owned),
            prior_profile_hash,
            active_profile_id: Some(profile.profile_id.clone()),
            active_profile_version: Some(profile.profile_version.clone()),
            active_profile_hash: Some(target_profile_hash),
            diagnostics: vec![
                "target profile does not enable engineering_identity capability".to_owned(),
            ],
            ..ProfileMigrationSummary::default()
        };
        let plan_hash = compute_migration_plan_hash(
            prior_profile_hash,
            profile.profile_id.as_str(),
            profile.profile_version.as_str(),
            target_profile_hash,
            normalization_recipe_hash,
            &summary,
            &[],
            &[],
            0,
            0,
            0,
            false,
        );
        return Ok(PreparedProfileMigration {
            plan: ProfileMigrationPlan {
                prior_profile_hash,
                target_profile_id: profile.profile_id.clone(),
                target_profile_version: profile.profile_version.clone(),
                target_profile_hash,
                normalization_recipe_hash,
                source_system: profile.source_system.clone(),
                summary,
                affected_layers: Vec::new(),
                untouched_generic_adoption_count: 0,
                requires_canonical_usda_write: false,
                enriched_instance_count: 0,
                derived_type_count: 0,
                blocking_conflicts: Vec::new(),
                plan_hash,
            },
            source_scope: source_scope.clone(),
            planned_layers,
        });
    }

    let mut seen_instance_keys: BTreeMap<EntityKey, (String, String)> = BTreeMap::new();
    let mut colliding_instance_keys: BTreeSet<EntityKey> = BTreeSet::new();
    let mut derived_type_keys: BTreeSet<EntityKey> = BTreeSet::new();
    let mut blocking_conflicts: Vec<EnrichmentDiagnostic> = Vec::new();
    let mut diagnostics: Vec<String> = Vec::new();
    let mut entries: Vec<ProfileMigrationEntry> = Vec::new();
    let mut planned_layers: BTreeMap<String, PlannedMigrationLayer> = BTreeMap::new();
    let mut affected_layers: Vec<String> = Vec::new();
    let mut untouched_generic_adoption_count: usize = 0;
    let mut enriched_instance_count: u64 = 0;

    for target in targets {
        let layer = open_owned_layer(&target)?;
        let data = layer.data();

        let mut all_specs = data.spec_paths();
        all_specs.sort();
        let prim_paths: Vec<SdfPath> = all_specs
            .iter()
            .filter(|path| data.spec_type(path) == Some(SpecType::Prim))
            .cloned()
            .collect();

        let class_subtrees =
            collect_class_subtrees_from_data(data, &prim_paths).map_err(|message| {
                EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message,
                }
            })?;
        let prototype_prefixes = if profile.exclusions.exclude_prototype_subtrees {
            collect_internal_prototype_prefixes_from_data(data, &prim_paths).map_err(|message| {
                EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message,
                }
            })?
        } else {
            BTreeSet::new()
        };

        let mut identified_in_layer: BTreeSet<SdfPath> = BTreeSet::new();
        let mut planned_custom_data_edits: Vec<(SdfPath, CustomDataEdit)> = Vec::new();
        let mut expected_prims: Vec<ExpectedEnrichedPrim> = Vec::new();
        let mut expected_removed_prims: Vec<ExpectedRemovedNemetonPrim> = Vec::new();

        for prim_path in &prim_paths {
            let prim_str = prim_path.as_str();
            let existing_custom_data = data
                .try_field(prim_path, FieldKey::CustomData.as_str())
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to read customData on {prim_str}: {err}"),
                })?;

            let mut prior_info: Option<PriorNemetonInfo> = None;
            let mut existing_unrelated: HashMap<String, Value> = HashMap::new();
            let mut non_dict_custom_data = false;
            let mut skip_prim = false;

            match existing_custom_data.as_deref() {
                None => {}
                Some(Value::Dictionary(existing_dict)) => {
                    existing_unrelated = existing_dict
                        .iter()
                        .filter(|(key, _)| key.as_str() != NEMETON_CUSTOM_DATA_KEY)
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    match existing_dict.get(NEMETON_CUSTOM_DATA_KEY) {
                        None => {}
                        Some(nemeton_val @ Value::Dictionary(existing_nemeton)) => {
                            match parse_nemeton_identity(nemeton_val, source_scope) {
                                Ok((eng_key, _, type_id)) => {
                                    if eng_key.source_system() == GENERIC_ADOPTION_SOURCE_SYSTEM {
                                        untouched_generic_adoption_count += 1;
                                        let preserved_key = eng_key.to_entity_key();
                                        seen_instance_keys
                                            .entry(preserved_key.clone())
                                            .or_insert_with(|| {
                                                (target.rel_posix.clone(), prim_str.to_owned())
                                            });
                                        expected_prims.push(ExpectedEnrichedPrim {
                                            prim_path: prim_path.clone(),
                                            expected_nemeton: existing_nemeton.clone(),
                                            expected_unrelated_custom_data: existing_unrelated
                                                .clone(),
                                            expected_entity_key: preserved_key,
                                        });
                                        skip_prim = true;
                                    } else if eng_key.role() == EngineeringRole::Type {
                                        let preserved_key = eng_key.to_entity_key();
                                        seen_instance_keys
                                            .entry(preserved_key.clone())
                                            .or_insert_with(|| {
                                                (target.rel_posix.clone(), prim_str.to_owned())
                                            });
                                        expected_prims.push(ExpectedEnrichedPrim {
                                            prim_path: prim_path.clone(),
                                            expected_nemeton: existing_nemeton.clone(),
                                            expected_unrelated_custom_data: existing_unrelated
                                                .clone(),
                                            expected_entity_key: preserved_key,
                                        });
                                        skip_prim = true;
                                    } else {
                                        let prior_type_key = type_id.and_then(|raw_type_id| {
                                            EngineeringEntityKey::try_new(
                                                source_scope.clone(),
                                                eng_key.source_system(),
                                                EngineeringRole::Type,
                                                raw_type_id,
                                            )
                                            .ok()
                                        });
                                        prior_info = Some(PriorNemetonInfo {
                                            eng_key,
                                            type_key: prior_type_key,
                                            nemeton_dict: existing_nemeton.clone(),
                                            unrelated: existing_unrelated.clone(),
                                        });
                                    }
                                }
                                Err(reason) => {
                                    let detail = format!(
                                        "existing customData.nemeton on {prim_str} is invalid: {reason}"
                                    );
                                    blocking_conflicts.push(
                                        EnrichmentDiagnostic::NamespaceCollision {
                                            layer: target.rel_posix.clone(),
                                            prim_path: prim_str.to_owned(),
                                            reason: detail.clone(),
                                        },
                                    );
                                    diagnostics.push(detail.clone());
                                    entries.push(ProfileMigrationEntry {
                                        layer_id: target.rel_posix.clone(),
                                        prim_path: prim_str.to_owned(),
                                        status: ProfileMigrationMappingStatus::Unresolved,
                                        prior_key: None,
                                        current_key: None,
                                        prior_type_key: None,
                                        current_type_key: None,
                                        reason: detail,
                                    });
                                    skip_prim = true;
                                }
                            }
                        }
                        Some(_) => {
                            let reason =
                                "existing customData.nemeton is not a dictionary".to_owned();
                            blocking_conflicts.push(EnrichmentDiagnostic::NamespaceCollision {
                                layer: target.rel_posix.clone(),
                                prim_path: prim_str.to_owned(),
                                reason: reason.clone(),
                            });
                            diagnostics.push(format!("{prim_str}: {reason}"));
                            entries.push(ProfileMigrationEntry {
                                layer_id: target.rel_posix.clone(),
                                prim_path: prim_str.to_owned(),
                                status: ProfileMigrationMappingStatus::Unresolved,
                                prior_key: None,
                                current_key: None,
                                prior_type_key: None,
                                current_type_key: None,
                                reason,
                            });
                            skip_prim = true;
                        }
                    }
                }
                Some(_) => {
                    non_dict_custom_data = true;
                }
            }

            if skip_prim {
                continue;
            }

            let specifier = read_prim_specifier_from_data(data, prim_path).map_err(|message| {
                EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message,
                }
            })?;
            let outside_boundary = specifier == Some(Specifier::Class)
                || has_ancestor_in_set(prim_path, &class_subtrees)
                || is_excluded_prim(prim_path, profile, &prototype_prefixes)
                || !matches_boundary_from_data(data, prim_path, specifier, profile).map_err(
                    |message| EnrichmentError::LayerIo {
                        path: target.path.clone(),
                        message,
                    },
                )?
                || (!profile.boundary.allow_nested_identified_prims
                    && has_ancestor_in_set(prim_path, &identified_in_layer));

            if outside_boundary {
                if let Some(prior) = prior_info {
                    if prior.unrelated.is_empty() {
                        planned_custom_data_edits.push((prim_path.clone(), CustomDataEdit::Clear));
                    } else {
                        let cleaned: Dictionary = prior.unrelated.clone().into();
                        planned_custom_data_edits
                            .push((prim_path.clone(), CustomDataEdit::Set(cleaned)));
                    }
                    expected_removed_prims.push(ExpectedRemovedNemetonPrim {
                        prim_path: prim_path.clone(),
                        expected_unrelated_custom_data: prior.unrelated,
                    });
                    entries.push(ProfileMigrationEntry {
                        layer_id: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        status: ProfileMigrationMappingStatus::BoundaryRemoved,
                        prior_key: Some(prior.eng_key),
                        current_key: None,
                        prior_type_key: prior.type_key,
                        current_type_key: None,
                        reason: "prim is outside or excluded by target profile boundary".to_owned(),
                    });
                }
                continue;
            }

            let id_attr = &profile.identity.instance_id_attribute;
            let id_attr_path = prim_path.append_property(id_attr.as_str()).map_err(|err| {
                EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("invalid identity attribute path for {prim_str}: {err}"),
                }
            })?;
            let has_id_attr = data.spec_type(&id_attr_path) == Some(SpecType::Attribute);
            if !has_id_attr {
                if let Some(prior) = prior_info {
                    let reason = format!(
                        "missing native identity attribute '{id_attr}' under target profile"
                    );
                    diagnostics.push(format!("{prim_str}: {reason}"));
                    entries.push(ProfileMigrationEntry {
                        layer_id: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: Some(prior.eng_key),
                        current_key: None,
                        prior_type_key: prior.type_key,
                        current_type_key: None,
                        reason,
                    });
                }
                continue;
            }

            let raw_id = match read_identity_value_from_data(
                data,
                &id_attr_path,
                &profile.identity.allowed_value_types,
            )
            .map_err(|message| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message,
            })? {
                Ok(value) => value,
                Err(reason) => {
                    diagnostics.push(format!("{prim_str}: {reason}"));
                    entries.push(ProfileMigrationEntry {
                        layer_id: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: prior_info.as_ref().map(|p| p.eng_key.clone()),
                        current_key: None,
                        prior_type_key: prior_info.as_ref().and_then(|p| p.type_key.clone()),
                        current_type_key: None,
                        reason,
                    });
                    continue;
                }
            };

            let eng_key = match EngineeringEntityKey::try_new(
                source_scope.clone(),
                profile.source_system.as_str(),
                EngineeringRole::Instance,
                raw_id.as_str(),
            ) {
                Ok(key) => key,
                Err(err) => {
                    let reason = err.to_string();
                    diagnostics.push(format!("{prim_str}: {reason}"));
                    entries.push(ProfileMigrationEntry {
                        layer_id: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: prior_info.as_ref().map(|p| p.eng_key.clone()),
                        current_key: None,
                        prior_type_key: prior_info.as_ref().and_then(|p| p.type_key.clone()),
                        current_type_key: None,
                        reason,
                    });
                    continue;
                }
            };

            if non_dict_custom_data {
                let reason = "existing customData is not a dictionary".to_owned();
                blocking_conflicts.push(EnrichmentDiagnostic::NamespaceCollision {
                    layer: target.rel_posix.clone(),
                    prim_path: prim_str.to_owned(),
                    reason: reason.clone(),
                });
                diagnostics.push(format!("{prim_str}: {reason}"));
                entries.push(ProfileMigrationEntry {
                    layer_id: target.rel_posix.clone(),
                    prim_path: prim_str.to_owned(),
                    status: ProfileMigrationMappingStatus::Unresolved,
                    prior_key: None,
                    current_key: Some(eng_key),
                    prior_type_key: None,
                    current_type_key: None,
                    reason,
                });
                continue;
            }

            let entity_key = eng_key.to_entity_key();
            if let Some((first_layer, first_prim_path)) = seen_instance_keys.get(&entity_key) {
                let reason = format!(
                    "duplicate engineering identity '{}' also claimed at {}:{}",
                    entity_key.as_str(),
                    first_layer,
                    first_prim_path
                );
                colliding_instance_keys.insert(entity_key.clone());
                blocking_conflicts.push(EnrichmentDiagnostic::DuplicateIdentity {
                    key: entity_key,
                    first_layer: first_layer.clone(),
                    first_prim_path: first_prim_path.clone(),
                    duplicate_layer: target.rel_posix.clone(),
                    duplicate_prim_path: prim_str.to_owned(),
                });
                diagnostics.push(format!("{prim_str}: {reason}"));
                entries.push(ProfileMigrationEntry {
                    layer_id: target.rel_posix.clone(),
                    prim_path: prim_str.to_owned(),
                    status: ProfileMigrationMappingStatus::Unresolved,
                    prior_key: prior_info.as_ref().map(|p| p.eng_key.clone()),
                    current_key: Some(eng_key),
                    prior_type_key: prior_info.as_ref().and_then(|p| p.type_key.clone()),
                    current_type_key: None,
                    reason,
                });
                continue;
            }

            seen_instance_keys.insert(
                entity_key.clone(),
                (target.rel_posix.clone(), prim_str.to_owned()),
            );
            identified_in_layer.insert(prim_path.clone());

            let display_name = match read_optional_display_name_from_data(
                data,
                prim_path,
                profile.identity.display_name_attribute.as_deref(),
            )
            .map_err(|message| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message,
            })? {
                Ok(name) => name,
                Err(reason) => {
                    diagnostics.push(format!("{prim_str} display attribute skipped: {reason}"));
                    None
                }
            };

            let current_type_key =
                read_optional_derived_type_from_data(data, prim_path, profile, source_scope)
                    .map_err(|message| EnrichmentError::LayerIo {
                        path: target.path.clone(),
                        message,
                    })?
                    .map(|(type_key, _)| {
                        derived_type_keys.insert(type_key.to_entity_key());
                        type_key
                    });

            let target_nemeton = build_nemeton_dictionary(&eng_key, display_name.as_deref());
            enriched_instance_count += 1;

            match prior_info {
                Some(prior) => {
                    if prior.nemeton_dict == target_nemeton && prior.eng_key == eng_key {
                        entries.push(ProfileMigrationEntry {
                            layer_id: target.rel_posix.clone(),
                            prim_path: prim_str.to_owned(),
                            status: ProfileMigrationMappingStatus::Preserved,
                            prior_key: Some(prior.eng_key),
                            current_key: Some(eng_key),
                            prior_type_key: prior.type_key,
                            current_type_key,
                            reason: "authored identity already matches target profile".to_owned(),
                        });
                    } else {
                        let mut merged: Dictionary = prior.unrelated.clone().into();
                        merged.insert(
                            NEMETON_CUSTOM_DATA_KEY.to_owned(),
                            Value::Dictionary(target_nemeton.clone()),
                        );
                        planned_custom_data_edits
                            .push((prim_path.clone(), CustomDataEdit::Set(merged)));
                        let reason = if prior.eng_key == eng_key {
                            "updated authored identity metadata to match target profile".to_owned()
                        } else {
                            "reconciled authored identity to target profile selector".to_owned()
                        };
                        entries.push(ProfileMigrationEntry {
                            layer_id: target.rel_posix.clone(),
                            prim_path: prim_str.to_owned(),
                            status: ProfileMigrationMappingStatus::Reconciled,
                            prior_key: Some(prior.eng_key),
                            current_key: Some(eng_key),
                            prior_type_key: prior.type_key,
                            current_type_key,
                            reason,
                        });
                    }
                    expected_prims.push(ExpectedEnrichedPrim {
                        prim_path: prim_path.clone(),
                        expected_nemeton: target_nemeton,
                        expected_unrelated_custom_data: prior.unrelated,
                        expected_entity_key: entity_key,
                    });
                }
                None => {
                    let mut merged: Dictionary = existing_unrelated.clone().into();
                    merged.insert(
                        NEMETON_CUSTOM_DATA_KEY.to_owned(),
                        Value::Dictionary(target_nemeton.clone()),
                    );
                    planned_custom_data_edits
                        .push((prim_path.clone(), CustomDataEdit::Set(merged)));
                    expected_prims.push(ExpectedEnrichedPrim {
                        prim_path: prim_path.clone(),
                        expected_nemeton: target_nemeton,
                        expected_unrelated_custom_data: existing_unrelated,
                        expected_entity_key: entity_key,
                    });
                    entries.push(ProfileMigrationEntry {
                        layer_id: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        status: ProfileMigrationMappingStatus::BoundaryAdded,
                        prior_key: None,
                        current_key: Some(eng_key),
                        prior_type_key: None,
                        current_type_key,
                        reason: "prim newly qualified under target profile boundary".to_owned(),
                    });
                }
            }
        }

        if !planned_custom_data_edits.is_empty() {
            affected_layers.push(target.rel_posix.clone());
        }
        planned_layers.insert(
            target.rel_posix,
            PlannedMigrationLayer {
                planned_custom_data_edits,
                expected_prims,
                expected_removed_prims,
            },
        );
    }

    if !colliding_instance_keys.is_empty() {
        for entry in &mut entries {
            if entry.status != ProfileMigrationMappingStatus::Unresolved
                && entry
                    .current_key
                    .as_ref()
                    .is_some_and(|key| colliding_instance_keys.contains(&key.to_entity_key()))
            {
                entry.status = ProfileMigrationMappingStatus::Unresolved;
                entry.reason =
                    "duplicate engineering identity collision under target profile".to_owned();
            }
        }
    }

    entries.sort();
    affected_layers.sort();
    diagnostics.sort();
    diagnostics.dedup();

    let mut summary = ProfileMigrationSummary {
        prior_profile_id: prior_profile_id.map(str::to_owned),
        prior_profile_version: prior_profile_version.map(str::to_owned),
        prior_profile_hash,
        active_profile_id: Some(profile.profile_id.clone()),
        active_profile_version: Some(profile.profile_version.clone()),
        active_profile_hash: Some(target_profile_hash),
        preserved_count: 0,
        reconciled_count: 0,
        boundary_added_count: 0,
        boundary_removed_count: 0,
        unresolved_count: 0,
        entries,
        diagnostics,
    };

    for entry in &summary.entries {
        match entry.status {
            ProfileMigrationMappingStatus::Preserved => summary.preserved_count += 1,
            ProfileMigrationMappingStatus::Reconciled => summary.reconciled_count += 1,
            ProfileMigrationMappingStatus::BoundaryAdded => summary.boundary_added_count += 1,
            ProfileMigrationMappingStatus::BoundaryRemoved => summary.boundary_removed_count += 1,
            ProfileMigrationMappingStatus::Unresolved => summary.unresolved_count += 1,
        }
    }

    let requires_canonical_usda_write = !affected_layers.is_empty();
    let derived_type_count = derived_type_keys.len() as u64;
    let plan_hash = compute_migration_plan_hash(
        prior_profile_hash,
        profile.profile_id.as_str(),
        profile.profile_version.as_str(),
        target_profile_hash,
        normalization_recipe_hash,
        &summary,
        &affected_layers,
        &blocking_conflicts,
        untouched_generic_adoption_count,
        enriched_instance_count,
        derived_type_count,
        requires_canonical_usda_write,
    );

    let plan = ProfileMigrationPlan {
        prior_profile_hash,
        target_profile_id: profile.profile_id.clone(),
        target_profile_version: profile.profile_version.clone(),
        target_profile_hash,
        normalization_recipe_hash,
        source_system: profile.source_system.clone(),
        summary,
        affected_layers,
        untouched_generic_adoption_count,
        requires_canonical_usda_write,
        enriched_instance_count,
        derived_type_count,
        blocking_conflicts,
        plan_hash,
    };

    Ok(PreparedProfileMigration {
        plan,
        source_scope: source_scope.clone(),
        planned_layers,
    })
}

#[allow(clippy::too_many_arguments)]
fn compute_migration_plan_hash(
    prior_profile_hash: Option<HashDigest>,
    target_profile_id: &str,
    target_profile_version: &str,
    target_profile_hash: HashDigest,
    normalization_recipe_hash: HashDigest,
    summary: &ProfileMigrationSummary,
    affected_layers: &[String],
    blocking_conflicts: &[EnrichmentDiagnostic],
    untouched_generic_adoption_count: usize,
    enriched_instance_count: u64,
    derived_type_count: u64,
    requires_canonical_usda_write: bool,
) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PROFILE_MIGRATION_PLAN_HASH_DOMAIN);
    hash_opt_digest(&mut hasher, prior_profile_hash);
    hash_str(&mut hasher, target_profile_id);
    hash_str(&mut hasher, target_profile_version);
    hasher.update(target_profile_hash.as_bytes());
    hasher.update(normalization_recipe_hash.as_bytes());
    hash_u64(&mut hasher, affected_layers.len() as u64);
    for layer in affected_layers {
        hash_str(&mut hasher, layer);
    }
    hash_u64(&mut hasher, untouched_generic_adoption_count as u64);
    hash_u64(&mut hasher, enriched_instance_count);
    hash_u64(&mut hasher, derived_type_count);
    hasher.update(&[u8::from(requires_canonical_usda_write)]);
    hash_u64(&mut hasher, summary.entries.len() as u64);
    for entry in &summary.entries {
        hash_str(&mut hasher, &entry.layer_id);
        hash_str(&mut hasher, &entry.prim_path);
        hash_str(&mut hasher, entry.status.as_str());
        hash_opt_str(
            &mut hasher,
            entry
                .prior_key
                .as_ref()
                .map(EngineeringEntityKey::to_entity_key)
                .as_ref()
                .map(EntityKey::as_str),
        );
        hash_opt_str(
            &mut hasher,
            entry
                .current_key
                .as_ref()
                .map(EngineeringEntityKey::to_entity_key)
                .as_ref()
                .map(EntityKey::as_str),
        );
        hash_opt_str(
            &mut hasher,
            entry
                .prior_type_key
                .as_ref()
                .map(EngineeringEntityKey::to_entity_key)
                .as_ref()
                .map(EntityKey::as_str),
        );
        hash_opt_str(
            &mut hasher,
            entry
                .current_type_key
                .as_ref()
                .map(EngineeringEntityKey::to_entity_key)
                .as_ref()
                .map(EntityKey::as_str),
        );
        hash_str(&mut hasher, &entry.reason);
    }
    hash_u64(&mut hasher, blocking_conflicts.len() as u64);
    for conflict in blocking_conflicts {
        hash_str(&mut hasher, &format!("{conflict:?}"));
    }
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn hash_u64(hasher: &mut blake3::Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

fn hash_str(hasher: &mut blake3::Hasher, value: &str) {
    hash_u64(hasher, value.len() as u64);
    hasher.update(value.as_bytes());
}

fn hash_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_opt_digest(hasher: &mut blake3::Hasher, value: Option<HashDigest>) {
    match value {
        Some(digest) => {
            hasher.update(&[1]);
            hasher.update(digest.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
}
