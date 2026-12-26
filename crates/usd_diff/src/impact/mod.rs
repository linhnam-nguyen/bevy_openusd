//! Dependency-impact propagation across composed physical occurrences and typed dependency edges.

mod catalog;
mod graph;
mod propagation;
mod traversal;
mod unattributed;
mod uncertainty;

use usd_model::{
    ComparisonDiagnostic, DerivedSemanticIndex, EngineeringEntityChange, EngineeringEntityKey,
    EngineeringIdentityProvenance, GenericTechnicalChange, GeometryEquivalenceRecord,
    ImpactedOccurrence, PhysicalOccurrenceKey, SharedMaterialChange, StageLayerChange,
    TechnicalChangeRecord, TechnicalSpecKey, TypeAttributionStatus, UncertainImpactRecord,
};

use self::catalog::OccurrenceCatalog;
use self::propagation::PropagationState;
use crate::typed_engine::CollisionContext;

/// Aggregated verified impacts, uncertain impacts, and extra diagnostics produced
/// by dependency-impact propagation.
pub(crate) struct ImpactPropagationOutput {
    pub(crate) impacted_occurrences: Vec<ImpactedOccurrence>,
    pub(crate) uncertain_impacts: Vec<UncertainImpactRecord>,
    pub(crate) extra_diagnostics: Vec<ComparisonDiagnostic>,
}

/// Read-only comparison outputs consumed by dependency-impact propagation.
pub(crate) struct ImpactPropagationInput<'a> {
    pub(crate) baseline: &'a DerivedSemanticIndex,
    pub(crate) target: &'a DerivedSemanticIndex,
    pub(crate) collisions: &'a CollisionContext,
    pub(crate) technical_records: &'a [TechnicalChangeRecord],
    pub(crate) engineering_instances: &'a [EngineeringEntityChange],
    pub(crate) engineering_types: &'a [EngineeringEntityChange],
    pub(crate) shared_materials: &'a [SharedMaterialChange],
    pub(crate) stage_and_layer_changes: &'a [StageLayerChange],
    pub(crate) generic_technical_changes: &'a [GenericTechnicalChange],
    pub(crate) geometry_evaluations: &'a [GeometryEquivalenceRecord],
}

/// Propagates verified engineering, material, parent-group, composition,
/// relationship, and stage-unit changes into deduplicated physical occurrences
/// and explicit non-silent uncertainty records.
#[must_use]
pub(crate) fn propagate_impacts(input: &ImpactPropagationInput<'_>) -> ImpactPropagationOutput {
    let mut state = PropagationState::new(input);
    state.collect_collision_occurrences();
    state.collect_uncertain_geometry_evaluations();
    state.seed_direct_instance_changes();
    state.seed_shared_type_changes();
    state.seed_shared_material_changes();
    state.seed_generic_technical_changes();
    state.seed_stage_unit_context_changes();
    state.drain_reverse_dependencies();
    state.collect_uncertain_dependency_edges();
    state.detect_unattributed_shared_geometry_changes();
    state.finish()
}

fn resolve_node_to_raw_occurrences_basic(
    node: &usd_model::DependencyNodeRef,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    catalog: &OccurrenceCatalog<'_>,
) -> Vec<PhysicalOccurrenceKey> {
    match node {
        usd_model::DependencyNodeRef::PhysicalOccurrence { key } => {
            if catalog.entry(key).is_some() {
                vec![key.clone()]
            } else {
                Vec::new()
            }
        }
        usd_model::DependencyNodeRef::StagePrim { prim_path } => {
            catalog.occurrences_at_prim(prim_path).to_vec()
        }
        usd_model::DependencyNodeRef::TechnicalSpec { key } => {
            let prim_path = spec_prim_path(key, baseline, target);
            catalog.occurrences_at_prim(&prim_path).to_vec()
        }
        usd_model::DependencyNodeRef::Engineering { .. }
        | usd_model::DependencyNodeRef::Asset { .. } => Vec::new(),
    }
}

fn node_prim_path(
    node: &usd_model::DependencyNodeRef,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    catalog: &OccurrenceCatalog<'_>,
) -> Option<String> {
    match node {
        usd_model::DependencyNodeRef::PhysicalOccurrence { key } => catalog
            .entry(key)
            .map(|entry| entry.preferred.prim_path.clone())
            .or_else(|| Some(key.anchor_prim_path().to_owned())),
        usd_model::DependencyNodeRef::StagePrim { prim_path } => Some(prim_path.clone()),
        usd_model::DependencyNodeRef::TechnicalSpec { key } => {
            Some(spec_prim_path(key, baseline, target))
        }
        usd_model::DependencyNodeRef::Engineering { .. }
        | usd_model::DependencyNodeRef::Asset { .. } => None,
    }
}

fn spec_prim_path(
    spec_key: &TechnicalSpecKey,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> String {
    if let Some(spec) = target
        .technical_specs
        .get(spec_key)
        .or_else(|| baseline.technical_specs.get(spec_key))
    {
        return spec.prim_path.clone();
    }
    spec_key.spec_path().split_once('.').map_or_else(
        || spec_key.spec_path().to_owned(),
        |(prim, _)| prim.to_owned(),
    )
}

fn engineering_prim_path(
    key: &EngineeringEntityKey,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
) -> Option<String> {
    if let Some(entity) = target
        .engineering_entities
        .get(key)
        .or_else(|| baseline.engineering_entities.get(key))
    {
        let EngineeringIdentityProvenance::AuthoredNemetonCustomData { prim_path, .. } =
            &entity.provenance;
        return Some(prim_path.clone());
    }
    if let Some(record) = target
        .engineering_types
        .get(key)
        .or_else(|| baseline.engineering_types.get(key))
        && let TypeAttributionStatus::VerifiedAuthoredTypePrim { prim_path, .. } =
            &record.attribution
    {
        return Some(prim_path.clone());
    }
    None
}
