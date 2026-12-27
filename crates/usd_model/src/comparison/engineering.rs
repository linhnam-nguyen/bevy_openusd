//! Engineering entity rollups, scoped technical change buckets, and comparison diagnostics.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::comparison::category::{ChangeCategorySet, ChangePresence, TemporalQualifier};
use crate::identity::{EngineeringEntityKey, EngineeringRole};
use crate::index::TechnicalSpecKey;
use crate::measurement::MeasurementMetadata;
use crate::value::CanonicalValue;

/// Field-level metadata delta projected onto an engineering entity change.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FieldMetadataDelta {
    pub field_name: String,
    pub old_value: Option<CanonicalValue>,
    pub new_value: Option<CanonicalValue>,
    pub old_measurement: Option<MeasurementMetadata>,
    pub new_measurement: Option<MeasurementMetadata>,
}

/// Aggregated comparison result for one verified engineering instance or type.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EngineeringEntityChange {
    pub key: EngineeringEntityKey,
    pub role: EngineeringRole,
    pub presence: ChangePresence,
    pub categories: ChangeCategorySet,
    pub temporal_qualifiers: Vec<TemporalQualifier>,
    pub old_display_name: Option<String>,
    pub new_display_name: Option<String>,
    pub old_prim_path: Option<String>,
    pub new_prim_path: Option<String>,
    pub old_type_key: Option<EngineeringEntityKey>,
    pub new_type_key: Option<EngineeringEntityKey>,
    pub technical_change_ids: Vec<u32>,
    pub metadata_changes: Vec<FieldMetadataDelta>,
}

/// Aggregated comparison result for a shared material outside engineering entity ownership.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SharedMaterialChange {
    pub layer_id: String,
    pub material_prim_path: String,
    pub presence: ChangePresence,
    pub categories: ChangeCategorySet,
    pub temporal_qualifiers: Vec<TemporalQualifier>,
    pub technical_change_ids: Vec<u32>,
}

/// Aggregated comparison result for stage-level or layer-level metadata changes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StageLayerChange {
    pub layer_id: String,
    pub presence: ChangePresence,
    pub categories: ChangeCategorySet,
    pub temporal_qualifiers: Vec<TemporalQualifier>,
    pub technical_change_ids: Vec<u32>,
}

/// Aggregated comparison result for a generic non-engineering technical prim.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericTechnicalChange {
    pub layer_id: String,
    pub prim_path: String,
    pub presence: ChangePresence,
    pub categories: ChangeCategorySet,
    pub temporal_qualifiers: Vec<TemporalQualifier>,
    pub technical_change_ids: Vec<u32>,
}

/// Comparison input side referenced by a diagnostic.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonSide {
    Baseline,
    Target,
    Both,
}

impl ComparisonSide {
    /// Returns the canonical snake-case string representation of this comparison side.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Target => "target",
            Self::Both => "both",
        }
    }
}

impl fmt::Display for ComparisonSide {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Explicit non-silent diagnostic emitted during semantic and technical comparison.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComparisonDiagnostic {
    AmbiguousEngineeringIdentity {
        key: EngineeringEntityKey,
        side: ComparisonSide,
        reason: String,
    },
    UnclassifiedField {
        spec_key: TechnicalSpecKey,
        field_name: String,
        reason: String,
    },
    UnsupportedValuePreserved {
        spec_key: TechnicalSpecKey,
        field_name: String,
        side: ComparisonSide,
        detail: String,
    },
    GenericPathRenameNotAutoMatched {
        removed_prim_path: String,
        added_prim_path: String,
        detail: String,
    },
    UnknownTypeAttribution {
        instance_key: EngineeringEntityKey,
        side: ComparisonSide,
        reason: String,
    },
    InvalidEngineeringMetadata {
        layer_id: String,
        prim_path: String,
        side: ComparisonSide,
        reason: String,
    },
    UncertainDependency {
        prim_path: String,
        side: ComparisonSide,
        detail: String,
    },
    GeometryEquivalenceUncertain {
        layer_id: String,
        baseline_prim_path: String,
        target_prim_path: String,
        reason: String,
    },
    UnattributedSharedGeometryChange {
        instance_keys: Vec<EngineeringEntityKey>,
        detail: String,
    },
    ProfileMigrationUnresolved {
        layer_id: String,
        prim_path: String,
        side: ComparisonSide,
        reason: String,
    },
}
