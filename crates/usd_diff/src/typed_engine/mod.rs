//! Typed technical and engineering comparison engine over [`DerivedSemanticIndex`].

mod aggregate;
mod geometry_pass;
mod spec_diff;
mod technical;
pub(crate) mod values;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, ChangeCategorySet,
    ChangePresence, ComparisonDiagnostic, ComparisonIdentity, ComparisonRecipe, ComparisonSide,
    ComparisonSummary, DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION,
    DerivedSemanticIndex, EngineeringEntityChange, EngineeringEntityKey,
    EngineeringIdentityProvenance, EngineeringRole, ExtractionDiagnostic,
    GeometryEquivalenceOutcome, HashDigest, OccurrenceEngineeringBinding, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, ProfileMigrationSummary, SemanticComparisonResult,
    TechnicalSpecKey, TechnicalSpecKind, TypeAttributionStatus,
};

use crate::config::TypedDiffConfig;
use crate::impact::{ImpactPropagationInput, propagate_impacts};
use crate::typed_engine::aggregate::aggregate_comparison;
use crate::typed_engine::technical::run_technical_diff;
use crate::typed_engine::values::stage_units_equal;

/// Fail-closed compatibility error returned when two derived indices cannot be compared.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComparisonError {
    IncompatibleSchemaVersion {
        baseline: u32,
        target: u32,
        expected: u32,
    },
    IncompatibleExtractionRecipe {
        baseline: u32,
        target: u32,
        expected: u32,
    },
    IncompatibleSemanticConfig {
        baseline: HashDigest,
        target: HashDigest,
    },
    IncompatibleProfile {
        baseline_profile_id: Option<String>,
        baseline_profile_hash: Option<HashDigest>,
        target_profile_id: Option<String>,
        target_profile_hash: Option<HashDigest>,
    },
}

impl fmt::Display for ComparisonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleSchemaVersion {
                baseline,
                target,
                expected,
            } => write!(
                formatter,
                "incompatible derived index schema version: baseline={baseline}, target={target}, expected={expected}"
            ),
            Self::IncompatibleExtractionRecipe {
                baseline,
                target,
                expected,
            } => write!(
                formatter,
                "incompatible extraction recipe version: baseline={baseline}, target={target}, expected={expected}"
            ),
            Self::IncompatibleSemanticConfig { baseline, target } => write!(
                formatter,
                "incompatible semantic config hash: baseline={}, target={}",
                baseline.to_hex(),
                target.to_hex()
            ),
            Self::IncompatibleProfile {
                baseline_profile_id,
                baseline_profile_hash,
                target_profile_id,
                target_profile_hash,
            } => write!(
                formatter,
                "incompatible semantic profile: baseline=({baseline_profile_id:?}, {}), target=({target_profile_id:?}, {})",
                baseline_profile_hash
                    .map(HashDigest::to_hex)
                    .unwrap_or_else(|| "none".to_owned()),
                target_profile_hash
                    .map(HashDigest::to_hex)
                    .unwrap_or_else(|| "none".to_owned())
            ),
        }
    }
}

impl std::error::Error for ComparisonError {}

/// Collision and unsupported-field lookup context shared across comparison passes.
pub(crate) struct CollisionContext {
    pub(crate) colliding_keys: BTreeSet<EngineeringEntityKey>,
    colliding_layer_prefixes: BTreeSet<(String, String)>,
    colliding_any_layer_prefixes: BTreeSet<String>,
    unsupported_fields: BTreeSet<(String, String, String)>,
}

impl CollisionContext {
    pub(crate) fn is_spec_colliding(&self, layer_id: &str, prim_path: &str) -> bool {
        if self.colliding_layer_prefixes.iter().any(|(layer, prefix)| {
            layer == layer_id && is_same_or_descendant_prim(prim_path, prefix)
        }) {
            return true;
        }
        self.colliding_any_layer_prefixes
            .iter()
            .any(|prefix| is_same_or_descendant_prim(prim_path, prefix))
    }

    pub(crate) fn is_field_unsupported(
        &self,
        spec_key: &TechnicalSpecKey,
        field_name: &str,
    ) -> bool {
        let layer_id = spec_key.logical_layer_id();
        let spec_path = spec_key.spec_path();
        if self.unsupported_fields.contains(&(
            layer_id.to_owned(),
            spec_path.to_owned(),
            field_name.to_owned(),
        )) {
            return true;
        }
        if spec_key.spec_kind() == TechnicalSpecKind::Attribute
            && spec_path
                .rsplit_once('.')
                .is_some_and(|(_, prop)| prop == field_name)
        {
            return self.unsupported_fields.contains(&(
                layer_id.to_owned(),
                spec_path.to_owned(),
                "default".to_owned(),
            )) || self.unsupported_fields.contains(&(
                layer_id.to_owned(),
                spec_path.to_owned(),
                "timeSamples".to_owned(),
            ));
        }
        false
    }
}

/// Validates compatibility between `baseline` and `target` derived indices and
/// constructs the canonical [`ComparisonIdentity`] for `config`.
///
/// # Errors
///
/// Fails closed with [`ComparisonError`] when schema version, extraction recipe
/// version, semantic config hash, or semantic profile metadata do not match.
pub fn comparison_identity(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
) -> Result<ComparisonIdentity, ComparisonError> {
    validate_compatibility(baseline, target)?;
    Ok(build_comparison_identity(baseline, target, config))
}

/// Compares two [`DerivedSemanticIndex`] revisions into a deterministic
/// [`SemanticComparisonResult`].
///
/// # Errors
///
/// Fails closed with [`ComparisonError`] when schema version, extraction recipe
/// version, semantic config hash, or semantic profile metadata do not match.
pub fn compare_derived_indices(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
) -> Result<SemanticComparisonResult, ComparisonError> {
    let identity = comparison_identity(baseline, target, config)?;

    if can_use_unchanged_fast_path(baseline, target) {
        return Ok(build_fast_path_unchanged(baseline, identity));
    }

    let (collisions, mut diagnostics) = collect_collisions_and_diagnostics(baseline, target);
    let (migrated_prims, migration_summary, migration_diagnostics) =
        collect_profile_migration_context(baseline, target);
    diagnostics.extend(migration_diagnostics);

    let technical = run_technical_diff(baseline, target, config, &collisions, &migrated_prims);
    let mut aggregated = aggregate_comparison(baseline, target, config, &collisions, &technical);
    let impact = propagate_impacts(&ImpactPropagationInput {
        baseline,
        target,
        collisions: &collisions,
        technical_records: &technical.records,
        engineering_instances: &aggregated.engineering_instances,
        engineering_types: &aggregated.engineering_types,
        shared_materials: &aggregated.shared_materials,
        stage_and_layer_changes: &aggregated.stage_and_layer_changes,
        generic_technical_changes: &aggregated.generic_technical_changes,
        geometry_evaluations: &technical.geometry_evaluations,
    });

    aggregated.summary.geometry_proven_equivalent_count = technical
        .geometry_evaluations
        .iter()
        .filter(|eval| {
            matches!(
                eval.outcome,
                GeometryEquivalenceOutcome::ProvenEquivalent { .. }
            )
        })
        .count();
    aggregated.summary.geometry_uncertain_count = technical
        .geometry_evaluations
        .iter()
        .filter(|eval| matches!(eval.outcome, GeometryEquivalenceOutcome::Uncertain { .. }))
        .count();
    aggregated.summary.impacted_occurrence_count = impact.impacted_occurrences.len();
    aggregated.summary.direct_impacted_occurrence_count = impact
        .impacted_occurrences
        .iter()
        .filter(|occ| occ.is_direct)
        .count();
    aggregated.summary.indirect_impacted_occurrence_count = impact
        .impacted_occurrences
        .iter()
        .filter(|occ| occ.is_indirect)
        .count();
    aggregated.summary.uncertain_impact_count = impact.uncertain_impacts.len();

    let profile_migration = finalize_profile_migration_summary(
        migration_summary,
        aggregated.summary.migration_only_change_count,
    );
    if let Some(summary) = profile_migration.as_ref() {
        aggregated.summary.migration_reconciled_count = summary.reconciled_count;
        aggregated.summary.migration_unresolved_count = summary.unresolved_count;
    }

    diagnostics.extend(technical.diagnostics);
    diagnostics.extend(aggregated.extra_diagnostics);
    diagnostics.extend(impact.extra_diagnostics);
    diagnostics.sort();
    diagnostics.dedup();
    aggregated.summary.diagnostic_count = diagnostics.len();

    Ok(SemanticComparisonResult {
        identity,
        summary: aggregated.summary,
        engineering_instances: aggregated.engineering_instances,
        engineering_types: aggregated.engineering_types,
        shared_materials: aggregated.shared_materials,
        stage_and_layer_changes: aggregated.stage_and_layer_changes,
        generic_technical_changes: aggregated.generic_technical_changes,
        technical_changes: technical.records,
        geometry_evaluations: technical.geometry_evaluations,
        impacted_occurrences: impact.impacted_occurrences,
        uncertain_impacts: impact.uncertain_impacts,
        diagnostics,
        fast_path_unchanged: false,
        profile_migration,
    })
}

fn validate_compatibility(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> Result<(), ComparisonError> {
    if baseline.provenance.schema_version != DERIVED_INDEX_SCHEMA_VERSION
        || target.provenance.schema_version != DERIVED_INDEX_SCHEMA_VERSION
    {
        return Err(ComparisonError::IncompatibleSchemaVersion {
            baseline: baseline.provenance.schema_version,
            target: target.provenance.schema_version,
            expected: DERIVED_INDEX_SCHEMA_VERSION,
        });
    }

    if baseline.provenance.extraction_recipe_version != DERIVED_EXTRACTION_RECIPE_VERSION
        || target.provenance.extraction_recipe_version != DERIVED_EXTRACTION_RECIPE_VERSION
    {
        return Err(ComparisonError::IncompatibleExtractionRecipe {
            baseline: baseline.provenance.extraction_recipe_version,
            target: target.provenance.extraction_recipe_version,
            expected: DERIVED_EXTRACTION_RECIPE_VERSION,
        });
    }

    if baseline.provenance.config_hash != target.provenance.config_hash {
        return Err(ComparisonError::IncompatibleSemanticConfig {
            baseline: baseline.provenance.config_hash,
            target: target.provenance.config_hash,
        });
    }

    if baseline.provenance.profile_id != target.provenance.profile_id
        || baseline.provenance.profile_version != target.provenance.profile_version
        || baseline.provenance.profile_hash != target.provenance.profile_hash
    {
        return Err(ComparisonError::IncompatibleProfile {
            baseline_profile_id: baseline.provenance.profile_id.clone(),
            baseline_profile_hash: baseline.provenance.profile_hash,
            target_profile_id: target.provenance.profile_id.clone(),
            target_profile_hash: target.provenance.profile_hash,
        });
    }

    Ok(())
}

fn build_comparison_identity(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
) -> ComparisonIdentity {
    let recipe = ComparisonRecipe {
        engine_recipe_version: COMPARISON_ENGINE_RECIPE_VERSION,
        schema_version: COMPARISON_RESULT_SCHEMA_VERSION,
        profile_id: baseline.provenance.profile_id.clone(),
        profile_version: baseline.provenance.profile_version.clone(),
        profile_hash: baseline.provenance.profile_hash,
        semantic_config_hash: baseline.provenance.config_hash,
        extraction_recipe_version: baseline.provenance.extraction_recipe_version,
        derived_index_schema_version: baseline.provenance.schema_version,
        geometry: config.geometry,
        collect_field_details: config.collect_field_details,
        include_representation_order_changes: config.include_representation_order_changes,
    };

    ComparisonIdentity {
        baseline_index_id: baseline.index_id,
        target_index_id: target.index_id,
        baseline_source_proof_hash: baseline.provenance.source_proof_hash,
        target_source_proof_hash: target.provenance.source_proof_hash,
        baseline_revision_id: baseline.provenance.revision_id.clone(),
        target_revision_id: target.provenance.revision_id.clone(),
        baseline_is_dirty_working: baseline.provenance.is_dirty_working,
        target_is_dirty_working: target.provenance.is_dirty_working,
        recipe,
    }
}

fn can_use_unchanged_fast_path(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> bool {
    baseline.index_id == target.index_id
        && baseline.provenance.source_proof_hash == target.provenance.source_proof_hash
        && !baseline.has_identity_collisions()
        && !target.has_identity_collisions()
        && baseline.diagnostics.is_empty()
        && target.diagnostics.is_empty()
        && baseline.migration_entries.is_empty()
        && target.migration_entries.is_empty()
        && baseline.prior_profile_hash.is_none()
        && target.prior_profile_hash.is_none()
        && stage_units_equal(&baseline.stage_units, &target.stage_units)
        && baseline.technical_specs.len() == target.technical_specs.len()
        && baseline.engineering_entities.len() == target.engineering_entities.len()
        && baseline.engineering_types.len() == target.engineering_types.len()
}

fn build_fast_path_unchanged(
    baseline: &DerivedSemanticIndex,
    identity: ComparisonIdentity,
) -> SemanticComparisonResult {
    let engineering_instances: Vec<EngineeringEntityChange> = baseline
        .engineering_entities
        .iter()
        .map(|(key, entity)| {
            let prim_path = match &entity.provenance {
                EngineeringIdentityProvenance::AuthoredNemetonCustomData { prim_path, .. } => {
                    prim_path.clone()
                }
            };
            EngineeringEntityChange {
                key: key.clone(),
                role: EngineeringRole::Instance,
                presence: ChangePresence::Unchanged,
                categories: ChangeCategorySet::empty(),
                temporal_qualifiers: Vec::new(),
                old_display_name: entity.display_name.clone(),
                new_display_name: entity.display_name.clone(),
                old_prim_path: Some(prim_path.clone()),
                new_prim_path: Some(prim_path),
                old_type_key: entity.type_key.clone(),
                new_type_key: entity.type_key.clone(),
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            }
        })
        .collect();

    let engineering_types: Vec<EngineeringEntityChange> = baseline
        .engineering_types
        .iter()
        .map(|(key, record)| {
            let prim_path = match &record.attribution {
                TypeAttributionStatus::VerifiedAuthoredTypePrim { prim_path, .. } => {
                    Some(prim_path.clone())
                }
                TypeAttributionStatus::VerifiedInstanceMetadata { .. }
                | TypeAttributionStatus::Unknown { .. } => None,
            };
            EngineeringEntityChange {
                key: key.clone(),
                role: EngineeringRole::Type,
                presence: ChangePresence::Unchanged,
                categories: ChangeCategorySet::empty(),
                temporal_qualifiers: Vec::new(),
                old_display_name: record.type_name.clone(),
                new_display_name: record.type_name.clone(),
                old_prim_path: prim_path.clone(),
                new_prim_path: prim_path,
                old_type_key: None,
                new_type_key: None,
                technical_change_ids: Vec::new(),
                metadata_changes: Vec::new(),
            }
        })
        .collect();

    let mut summary = ComparisonSummary::default();
    summary.instances.unchanged = engineering_instances.len();
    summary.types.unchanged = engineering_types.len();

    SemanticComparisonResult {
        identity,
        summary,
        engineering_instances,
        engineering_types,
        shared_materials: Vec::new(),
        stage_and_layer_changes: Vec::new(),
        generic_technical_changes: Vec::new(),
        technical_changes: Vec::new(),
        geometry_evaluations: Vec::new(),
        impacted_occurrences: Vec::new(),
        uncertain_impacts: Vec::new(),
        diagnostics: Vec::new(),
        fast_path_unchanged: true,
        profile_migration: None,
    }
}

fn collect_profile_migration_context(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> (
    BTreeSet<(String, String)>,
    ProfileMigrationSummary,
    Vec<ComparisonDiagnostic>,
) {
    let mut migrated_prims: BTreeSet<(String, String)> = BTreeSet::new();
    let mut merged_entries: BTreeMap<(String, String), ProfileMigrationEntry> = BTreeMap::new();
    let mut base_unresolved: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut target_unresolved: BTreeMap<(String, String), String> = BTreeMap::new();

    for entry in &baseline.migration_entries {
        let key = (entry.layer_id.clone(), entry.prim_path.clone());
        match entry.status {
            ProfileMigrationMappingStatus::Preserved
            | ProfileMigrationMappingStatus::Reconciled
            | ProfileMigrationMappingStatus::BoundaryAdded
            | ProfileMigrationMappingStatus::BoundaryRemoved => {
                migrated_prims.insert(key.clone());
            }
            ProfileMigrationMappingStatus::Unresolved => {
                base_unresolved
                    .entry(key.clone())
                    .or_insert_with(|| entry.reason.clone());
            }
        }
        merge_migration_entry(&mut merged_entries, key, entry);
    }

    for entry in &target.migration_entries {
        let key = (entry.layer_id.clone(), entry.prim_path.clone());
        match entry.status {
            ProfileMigrationMappingStatus::Preserved
            | ProfileMigrationMappingStatus::Reconciled
            | ProfileMigrationMappingStatus::BoundaryAdded
            | ProfileMigrationMappingStatus::BoundaryRemoved => {
                migrated_prims.insert(key.clone());
            }
            ProfileMigrationMappingStatus::Unresolved => {
                target_unresolved
                    .entry(key.clone())
                    .or_insert_with(|| entry.reason.clone());
            }
        }
        merge_migration_entry(&mut merged_entries, key, entry);
    }

    let mut diagnostics = Vec::new();
    let mut summary_diagnostics = Vec::new();
    let mut all_unresolved_keys: BTreeSet<(String, String)> = BTreeSet::new();
    all_unresolved_keys.extend(base_unresolved.keys().cloned());
    all_unresolved_keys.extend(target_unresolved.keys().cloned());

    for (layer_id, prim_path) in all_unresolved_keys {
        let lookup = (layer_id.clone(), prim_path.clone());
        let (side, reason) = match (base_unresolved.get(&lookup), target_unresolved.get(&lookup)) {
            (Some(b_reason), Some(_)) => (ComparisonSide::Both, b_reason.clone()),
            (Some(b_reason), None) => (ComparisonSide::Baseline, b_reason.clone()),
            (None, Some(t_reason)) => (ComparisonSide::Target, t_reason.clone()),
            (None, None) => continue,
        };
        summary_diagnostics.push(format!("{layer_id}:{prim_path} ({side}): {reason}"));
        diagnostics.push(ComparisonDiagnostic::ProfileMigrationUnresolved {
            layer_id,
            prim_path,
            side,
            reason,
        });
    }

    let prior_profile_hash = baseline
        .prior_profile_hash
        .filter(|hash| Some(*hash) != target.provenance.profile_hash)
        .or_else(|| {
            target
                .prior_profile_hash
                .filter(|hash| Some(*hash) != baseline.provenance.profile_hash)
        })
        .or(baseline.prior_profile_hash)
        .or(target.prior_profile_hash);

    let active_systems: BTreeSet<&str> = merged_entries
        .values()
        .filter_map(|entry| entry.current_key.as_ref().map(|k| k.source_system()))
        .collect();
    let prior_systems: BTreeSet<&str> = merged_entries
        .values()
        .filter_map(|entry| entry.prior_key.as_ref().map(|k| k.source_system()))
        .collect();
    let unambiguous_same_family = !prior_systems.is_empty()
        && prior_systems.len() == 1
        && (active_systems.is_empty() || active_systems == prior_systems);
    let prior_profile_id = if unambiguous_same_family
        || (prior_profile_hash.is_some()
            && prior_profile_hash != target.provenance.profile_hash
            && prior_systems.len() <= 1)
    {
        target.provenance.profile_id.clone()
    } else {
        None
    };

    let entries: Vec<ProfileMigrationEntry> = merged_entries.into_values().collect();
    let mut summary = ProfileMigrationSummary {
        prior_profile_id,
        prior_profile_version: None,
        prior_profile_hash,
        active_profile_id: target.provenance.profile_id.clone(),
        active_profile_version: target.provenance.profile_version.clone(),
        active_profile_hash: target.provenance.profile_hash,
        preserved_count: 0,
        reconciled_count: 0,
        boundary_added_count: 0,
        boundary_removed_count: 0,
        unresolved_count: 0,
        entries,
        diagnostics: summary_diagnostics,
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

    (migrated_prims, summary, diagnostics)
}

fn merge_migration_entry(
    merged: &mut BTreeMap<(String, String), ProfileMigrationEntry>,
    key: (String, String),
    incoming: &ProfileMigrationEntry,
) {
    match merged.get(&key) {
        None => {
            merged.insert(key, incoming.clone());
        }
        Some(existing)
            if migration_status_priority(incoming.status)
                > migration_status_priority(existing.status) =>
        {
            merged.insert(key, incoming.clone());
        }
        Some(_) => {}
    }
}

const fn migration_status_priority(status: ProfileMigrationMappingStatus) -> u8 {
    match status {
        ProfileMigrationMappingStatus::Preserved => 0,
        ProfileMigrationMappingStatus::BoundaryAdded => 1,
        ProfileMigrationMappingStatus::BoundaryRemoved => 2,
        ProfileMigrationMappingStatus::Reconciled => 3,
        ProfileMigrationMappingStatus::Unresolved => 4,
    }
}

fn finalize_profile_migration_summary(
    summary: ProfileMigrationSummary,
    migration_only_change_count: usize,
) -> Option<ProfileMigrationSummary> {
    let has_non_trivial_migration = summary.reconciled_count > 0
        || summary.boundary_added_count > 0
        || summary.boundary_removed_count > 0
        || summary.unresolved_count > 0
        || migration_only_change_count > 0;
    has_non_trivial_migration.then_some(summary)
}

#[derive(Default)]
struct SideDiagnostics {
    collisions: BTreeMap<EngineeringEntityKey, String>,
    colliding_layer_prefixes: BTreeSet<(String, String)>,
    colliding_any_layer_prefixes: BTreeSet<String>,
    unknown_type: BTreeMap<EngineeringEntityKey, String>,
    unsupported_values: BTreeMap<(TechnicalSpecKey, String), String>,
    unsupported_fields: BTreeSet<(String, String, String)>,
    invalid_metadata: BTreeSet<(String, String, String)>,
    uncertain_dependencies: BTreeSet<(String, String)>,
}

fn collect_collisions_and_diagnostics(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> (CollisionContext, Vec<ComparisonDiagnostic>) {
    let base_diag = collect_side_diagnostics(baseline);
    let target_diag = collect_side_diagnostics(target);

    let mut colliding_keys = BTreeSet::new();
    let mut colliding_layer_prefixes = base_diag.colliding_layer_prefixes;
    colliding_layer_prefixes.extend(target_diag.colliding_layer_prefixes);

    let mut colliding_any_layer_prefixes = base_diag.colliding_any_layer_prefixes;
    colliding_any_layer_prefixes.extend(target_diag.colliding_any_layer_prefixes);

    let mut unsupported_fields = base_diag.unsupported_fields;
    unsupported_fields.extend(target_diag.unsupported_fields);

    let mut diagnostics = Vec::new();

    let mut all_collision_keys: BTreeSet<EngineeringEntityKey> = BTreeSet::new();
    all_collision_keys.extend(base_diag.collisions.keys().cloned());
    all_collision_keys.extend(target_diag.collisions.keys().cloned());

    for key in all_collision_keys {
        colliding_keys.insert(key.clone());
        let (side, reason) = match (
            base_diag.collisions.get(&key),
            target_diag.collisions.get(&key),
        ) {
            (Some(b_reason), Some(_)) => (ComparisonSide::Both, b_reason.clone()),
            (Some(b_reason), None) => (ComparisonSide::Baseline, b_reason.clone()),
            (None, Some(t_reason)) => (ComparisonSide::Target, t_reason.clone()),
            (None, None) => continue,
        };
        diagnostics.push(ComparisonDiagnostic::AmbiguousEngineeringIdentity { key, side, reason });
    }

    // Ensure specs owned by any colliding key are also marked colliding even when
    // the key appeared in engineering maps alongside a collision diagnostic.
    for index in [baseline, target] {
        for key in &colliding_keys {
            if let Some(entity) = index.engineering_entities.get(key) {
                let EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                    layer_id,
                    prim_path,
                } = &entity.provenance;
                colliding_layer_prefixes.insert((layer_id.clone(), prim_path.clone()));
                for spec_key in &entity.owned_technical_specs {
                    if let Some(spec) = index.technical_specs.get(spec_key) {
                        colliding_layer_prefixes.insert((
                            spec_key.logical_layer_id().to_owned(),
                            spec.prim_path.clone(),
                        ));
                    }
                }
            }
            if let Some(record) = index.engineering_types.get(key) {
                if let TypeAttributionStatus::VerifiedAuthoredTypePrim {
                    layer_id,
                    prim_path,
                } = &record.attribution
                {
                    colliding_layer_prefixes.insert((layer_id.clone(), prim_path.clone()));
                }
                for spec_key in &record.owned_technical_specs {
                    if let Some(spec) = index.technical_specs.get(spec_key) {
                        colliding_layer_prefixes.insert((
                            spec_key.logical_layer_id().to_owned(),
                            spec.prim_path.clone(),
                        ));
                    }
                }
            }
        }
    }

    let mut all_unknown_type_keys: BTreeSet<EngineeringEntityKey> = BTreeSet::new();
    all_unknown_type_keys.extend(base_diag.unknown_type.keys().cloned());
    all_unknown_type_keys.extend(target_diag.unknown_type.keys().cloned());

    for instance_key in all_unknown_type_keys {
        let (side, reason) = match (
            base_diag.unknown_type.get(&instance_key),
            target_diag.unknown_type.get(&instance_key),
        ) {
            (Some(b_reason), Some(_)) => (ComparisonSide::Both, b_reason.clone()),
            (Some(b_reason), None) => (ComparisonSide::Baseline, b_reason.clone()),
            (None, Some(t_reason)) => (ComparisonSide::Target, t_reason.clone()),
            (None, None) => continue,
        };
        diagnostics.push(ComparisonDiagnostic::UnknownTypeAttribution {
            instance_key,
            side,
            reason,
        });
    }

    let mut all_unsupported_keys: BTreeSet<(TechnicalSpecKey, String)> = BTreeSet::new();
    all_unsupported_keys.extend(base_diag.unsupported_values.keys().cloned());
    all_unsupported_keys.extend(target_diag.unsupported_values.keys().cloned());

    for (spec_key, field_name) in all_unsupported_keys {
        let lookup = (spec_key.clone(), field_name.clone());
        let (side, detail) = match (
            base_diag.unsupported_values.get(&lookup),
            target_diag.unsupported_values.get(&lookup),
        ) {
            (Some(b_detail), Some(_)) => (ComparisonSide::Both, b_detail.clone()),
            (Some(b_detail), None) => (ComparisonSide::Baseline, b_detail.clone()),
            (None, Some(t_detail)) => (ComparisonSide::Target, t_detail.clone()),
            (None, None) => continue,
        };
        diagnostics.push(ComparisonDiagnostic::UnsupportedValuePreserved {
            spec_key,
            field_name,
            side,
            detail,
        });
    }

    let mut all_invalid_metadata: BTreeSet<(String, String, String)> = BTreeSet::new();
    all_invalid_metadata.extend(base_diag.invalid_metadata.iter().cloned());
    all_invalid_metadata.extend(target_diag.invalid_metadata.iter().cloned());

    for entry in all_invalid_metadata {
        let side = match (
            base_diag.invalid_metadata.contains(&entry),
            target_diag.invalid_metadata.contains(&entry),
        ) {
            (true, true) => ComparisonSide::Both,
            (true, false) => ComparisonSide::Baseline,
            (false, true) => ComparisonSide::Target,
            (false, false) => continue,
        };
        let (layer_id, prim_path, reason) = entry;
        diagnostics.push(ComparisonDiagnostic::InvalidEngineeringMetadata {
            layer_id,
            prim_path,
            side,
            reason,
        });
    }

    let mut all_uncertain_deps: BTreeSet<(String, String)> = BTreeSet::new();
    all_uncertain_deps.extend(base_diag.uncertain_dependencies.iter().cloned());
    all_uncertain_deps.extend(target_diag.uncertain_dependencies.iter().cloned());

    for entry in all_uncertain_deps {
        let side = match (
            base_diag.uncertain_dependencies.contains(&entry),
            target_diag.uncertain_dependencies.contains(&entry),
        ) {
            (true, true) => ComparisonSide::Both,
            (true, false) => ComparisonSide::Baseline,
            (false, true) => ComparisonSide::Target,
            (false, false) => continue,
        };
        let (prim_path, detail) = entry;
        diagnostics.push(ComparisonDiagnostic::UncertainDependency {
            prim_path,
            side,
            detail,
        });
    }

    (
        CollisionContext {
            colliding_keys,
            colliding_layer_prefixes,
            colliding_any_layer_prefixes,
            unsupported_fields,
        },
        diagnostics,
    )
}

fn collect_side_diagnostics(index: &DerivedSemanticIndex) -> SideDiagnostics {
    let mut out = SideDiagnostics::default();

    for diagnostic in &index.diagnostics {
        match diagnostic {
            ExtractionDiagnostic::DuplicateEngineeringIdentity {
                key,
                first_layer,
                first_prim_path,
                duplicate_layer,
                duplicate_prim_path,
            } => {
                out.colliding_layer_prefixes
                    .insert((first_layer.clone(), first_prim_path.clone()));
                out.colliding_layer_prefixes
                    .insert((duplicate_layer.clone(), duplicate_prim_path.clone()));
                out.collisions.entry(key.clone()).or_insert_with(|| {
                    format!(
                        "duplicate engineering identity claimed at {first_layer}:{first_prim_path} and {duplicate_layer}:{duplicate_prim_path}"
                    )
                });
            }
            ExtractionDiagnostic::UnknownTypeAttribution {
                instance_key,
                reason,
                ..
            } => {
                out.unknown_type
                    .entry(instance_key.clone())
                    .or_insert_with(|| reason.clone());
            }
            ExtractionDiagnostic::UnsupportedFieldValue {
                layer_id,
                spec_path,
                field,
                detail,
            } => {
                out.unsupported_fields
                    .insert((layer_id.clone(), spec_path.clone(), field.clone()));
                if let Some(spec_key) = resolve_diagnostic_spec_key(index, layer_id, spec_path) {
                    out.unsupported_values
                        .entry((spec_key, field.clone()))
                        .or_insert_with(|| detail.clone());
                }
            }
            ExtractionDiagnostic::InvalidNemetonCustomData {
                layer_id,
                prim_path,
                reason,
            } => {
                out.invalid_metadata
                    .insert((layer_id.clone(), prim_path.clone(), reason.clone()));
            }
            ExtractionDiagnostic::UncertainDependency { prim_path, detail } => {
                out.uncertain_dependencies
                    .insert((prim_path.clone(), detail.clone()));
            }
        }
    }

    for occurrence in index.physical_occurrences.values() {
        if let OccurrenceEngineeringBinding::UnresolvedCollision {
            conflicting_key,
            reason,
        } = &occurrence.binding
        {
            out.colliding_any_layer_prefixes
                .insert(occurrence.prim_path.clone());
            out.collisions
                .entry(conflicting_key.clone())
                .or_insert_with(|| reason.clone());
        }
    }

    out
}

fn resolve_diagnostic_spec_key(
    index: &DerivedSemanticIndex,
    layer_id: &str,
    spec_path: &str,
) -> Option<TechnicalSpecKey> {
    if let Some(existing) = index
        .technical_specs
        .keys()
        .find(|key| key.logical_layer_id() == layer_id && key.spec_path() == spec_path)
    {
        return Some(existing.clone());
    }

    let inferred_kind = if spec_path == "/" {
        TechnicalSpecKind::PseudoRoot
    } else if spec_path.contains('.') {
        TechnicalSpecKind::Attribute
    } else {
        TechnicalSpecKind::Prim
    };
    TechnicalSpecKey::try_new(layer_id, spec_path, inferred_kind).ok()
}

/// Returns `true` when `candidate` equals `root` or is a hierarchical or
/// variant-selection descendant of `root`.
#[must_use]
pub(crate) fn is_same_or_descendant_prim(candidate: &str, root: &str) -> bool {
    if candidate == root {
        return true;
    }
    let Some(rest) = candidate.strip_prefix(root) else {
        return false;
    };
    if root.ends_with('}') {
        !rest.is_empty()
    } else {
        rest.starts_with('/') || rest.starts_with('{')
    }
}
