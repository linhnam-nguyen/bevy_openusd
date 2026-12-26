//! Dependency-impact propagation causes, impacted physical occurrences, and uncertainty records.

use serde::{Deserialize, Serialize};

use crate::comparison::category::ChangeCategorySet;
use crate::identity::EngineeringEntityKey;
use crate::index::{
    CompositionArcKind, DependencyNodeRef, OccurrenceEngineeringBinding, PhysicalOccurrenceKey,
};

/// Specific direct or propagated cause explaining why a physical occurrence is impacted.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImpactCauseKind {
    DirectInstanceChange {
        instance_key: EngineeringEntityKey,
        categories: ChangeCategorySet,
    },
    SharedTypeChange {
        type_key: EngineeringEntityKey,
        categories: ChangeCategorySet,
    },
    SharedMaterialChange {
        layer_id: String,
        material_prim_path: String,
        categories: ChangeCategorySet,
    },
    ParentGroupChange {
        prim_path: String,
        categories: ChangeCategorySet,
    },
    CompositionChange {
        source_node: DependencyNodeRef,
        arc_kind: CompositionArcKind,
    },
    RelationshipChange {
        source_node: DependencyNodeRef,
        relationship_name: String,
    },
    StageUnitContextChange {
        field_name: String,
    },
    DirectGenericChange {
        layer_id: String,
        prim_path: String,
        categories: ChangeCategorySet,
    },
}

/// One causal contribution linking a revision change to an impacted physical occurrence.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ImpactCause {
    pub kind: ImpactCauseKind,
    pub is_direct: bool,
    pub hop_depth: u32,
}

/// Aggregated direct and indirect impact status for one composed physical occurrence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImpactedOccurrence {
    pub key: PhysicalOccurrenceKey,
    pub prim_path: String,
    pub binding: OccurrenceEngineeringBinding,
    pub owning_engineering_key: Option<EngineeringEntityKey>,
    pub type_key: Option<EngineeringEntityKey>,
    pub is_direct: bool,
    pub is_indirect: bool,
    pub effective_world_transform_changed: bool,
    pub effective_material_changed: bool,
    pub causes: Vec<ImpactCause>,
}

/// Reason why impact propagation for a prim or occurrence could not be resolved conclusively.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UncertainImpactReason {
    UncertainDependencyEdge {
        source_prim_path: String,
        detail: String,
    },
    UnresolvedIdentityCollision {
        conflicting_key: EngineeringEntityKey,
        reason: String,
    },
    UncertainGeometryEquivalence {
        layer_id: String,
        prim_path: String,
        reason: String,
    },
    UnknownTypeOrigin {
        detail: String,
    },
}

/// Non-silent uncertainty record emitted when occurrence impact cannot be proven deterministically.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct UncertainImpactRecord {
    pub occurrence_key: Option<PhysicalOccurrenceKey>,
    pub prim_path: String,
    pub owning_engineering_key: Option<EngineeringEntityKey>,
    pub reason: UncertainImpactReason,
}
