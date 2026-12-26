//! Technical spec-level change scopes, kinds, and structured diff records.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::comparison::category::{ChangeCategory, TemporalChangeDetail};
use crate::identity::EngineeringEntityKey;
use crate::index::TechnicalSpecKey;
use crate::measurement::MeasurementMetadata;
use crate::value::CanonicalValue;

/// Domain scope to which a technical change record belongs.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TechnicalScopeKind {
    EngineeringInstance,
    EngineeringType,
    SharedMaterial,
    StageOrLayerMetadata,
    GenericTechnical,
    UnresolvedIdentity,
}

impl TechnicalScopeKind {
    /// Returns the canonical snake-case string representation of this scope kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EngineeringInstance => "engineering_instance",
            Self::EngineeringType => "engineering_type",
            Self::SharedMaterial => "shared_material",
            Self::StageOrLayerMetadata => "stage_or_layer_metadata",
            Self::GenericTechnical => "generic_technical",
            Self::UnresolvedIdentity => "unresolved_identity",
        }
    }
}

impl fmt::Display for TechnicalScopeKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Fine-grained technical mutation kind observed on an authored USD spec or stage context.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TechnicalChangeKind {
    SpecAdded,
    SpecRemoved,
    SpecMetadataChanged,
    FieldAdded,
    FieldRemoved,
    FieldValueChanged,
    OrderedListChanged,
    TimeSamplesChanged,
    RepresentationOrderOnly,
    StageUnitContextChanged,
}

impl TechnicalChangeKind {
    /// Returns the canonical snake-case string representation of this change kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpecAdded => "spec_added",
            Self::SpecRemoved => "spec_removed",
            Self::SpecMetadataChanged => "spec_metadata_changed",
            Self::FieldAdded => "field_added",
            Self::FieldRemoved => "field_removed",
            Self::FieldValueChanged => "field_value_changed",
            Self::OrderedListChanged => "ordered_list_changed",
            Self::TimeSamplesChanged => "time_samples_changed",
            Self::RepresentationOrderOnly => "representation_order_only",
            Self::StageUnitContextChanged => "stage_unit_context_changed",
        }
    }
}

impl fmt::Display for TechnicalChangeKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Complete technical diff record for one authored spec, field, order, or unit delta.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TechnicalChangeRecord {
    pub id: u32,
    pub scope: TechnicalScopeKind,
    pub spec_key: TechnicalSpecKey,
    pub prim_path: String,
    pub field_name: Option<String>,
    pub change_kind: TechnicalChangeKind,
    pub category: ChangeCategory,
    pub temporal: Option<TemporalChangeDetail>,
    pub usd_type_name_before: Option<String>,
    pub usd_type_name_after: Option<String>,
    pub old_value: Option<CanonicalValue>,
    pub new_value: Option<CanonicalValue>,
    pub old_ordered_targets: Vec<String>,
    pub new_ordered_targets: Vec<String>,
    pub old_measurement: Option<MeasurementMetadata>,
    pub new_measurement: Option<MeasurementMetadata>,
    pub attributed_engineering_key: Option<EngineeringEntityKey>,
    pub engineering_suppressed: bool,
    pub classification_reason: String,
}
