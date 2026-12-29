//! Typed BIM read models returned by the application service.

use serde::{Deserialize, Serialize};
use usd_model::{BimPropertyScope, CanonicalValue, MeasurementMetadata, UnitId};

use super::super::editor::EditorValue;
use super::super::read_models::SceneAnchor;
use super::constants::UNCLASSIFIED_LABEL;
use super::query::BimFieldKey;

/// Bounded model-wide field catalogue used by the classification editor.
///
/// The revision is the authoritative semantic live-stage revision that
/// produced the catalogue. Selection-scoped property reads must not be used
/// to construct this list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BimClassificationFieldCatalogue {
    pub semantic_revision: u64,
    pub fields: Vec<BimClassificationFieldDescriptor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BimClassificationFieldDescriptor {
    pub key: BimFieldKey,
    pub label: String,
    pub scope: BimPropertyScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl BimClassificationFieldDescriptor {
    pub fn new(key: BimFieldKey, label: impl Into<String>, scope: BimPropertyScope) -> Self {
        Self {
            key,
            label: label.into(),
            scope,
            group: None,
        }
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        let group = group.into();
        let trimmed = group.trim();
        self.group = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }
}

/// One bounded transport page of a model-wide classification field catalogue.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimClassificationFieldCataloguePage {
    pub semantic_revision: u64,
    pub page_index: u32,
    pub page_count: u32,
    pub total_fields: u32,
    pub fields: Vec<BimClassificationFieldDescriptor>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CommonValue {
    Same(CanonicalValue),
    Multiple,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimUnitOption {
    pub unit: UnitId,
    pub label: String,
    /// Preview-only scale supplied by the authoritative registry. Clients
    /// must still send the stable unit ID; the backend resolves conversion
    /// factors independently before authoring.
    #[serde(default = "default_unit_scale")]
    pub scale_to_canonical: f64,
    /// Preview-only affine offset supplied by the authoritative registry.
    #[serde(default)]
    pub offset_to_canonical: f64,
}

fn default_unit_scale() -> f64 {
    1.0
}

/// Identifies the authoritative source group for one projected BIM property.
///
/// `SourceFallback` is reserved for validated source properties that are not
/// part of the normalized semantic property set. It is intentionally distinct
/// from `Semantic` so a client cannot silently merge provenance groups.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BimPropertyGroupId {
    #[default]
    Semantic,
    Instance,
    Type,
    SourceFallback,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertyReadModel {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub scope: BimPropertyScope,
    #[serde(default)]
    pub group_id: BimPropertyGroupId,
    pub value: CommonValue,
    /// Canonical compare-and-set values aligned with the read-model targets.
    /// This is authoritative batch-edit input, not presentation text.
    #[serde(default)]
    pub target_values: Vec<CanonicalValue>,
    pub measurement: Option<MeasurementMetadata>,
    pub units: Vec<BimUnitOption>,
    /// The authoritative unit used for display and input. The UI must not
    /// offer a unit selector; this value is chosen by the backend registry.
    #[serde(default)]
    pub current_display_unit: Option<UnitId>,
    pub editable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertyGroupReadModel {
    pub id: BimPropertyGroupId,
    pub name: String,
    pub editable_group: bool,
    pub properties: Vec<BimPropertyReadModel>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BimPropertyProvenanceStatus {
    Available,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertyProvenanceReadModel {
    pub target: SceneAnchor,
    pub property: String,
    /// Git history head used to compute this result and validate cache use.
    pub history_head: String,
    pub status: BimPropertyProvenanceStatus,
    pub commit_id: Option<String>,
    pub commit_message: Option<String>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub authored_at_seconds: Option<i64>,
    pub old_value: Option<CanonicalValue>,
    pub new_value: Option<CanonicalValue>,
}

/// Explicit hint identifying the nearest ancestor BIM entity when the current
/// single selection is a non-BIM descendant or carries only material metadata.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BimParentEntityHint {
    pub anchor: SceneAnchor,
    pub display_name: String,
    pub property_count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BimPropertiesReadModel {
    pub targets: Vec<SceneAnchor>,
    #[serde(default)]
    pub selection_revision: u64,
    pub groups: Vec<BimPropertyGroupReadModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_bim_entity: Option<BimParentEntityHint>,
}

/// One bounded transport page of an authoritative BIM property result.
///
/// `targets`, `diff`, and `parent_bim_entity` are carried only on the first
/// page by the server. The client must assemble pages by `page_index`, never
/// by arrival count.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertiesPage {
    pub selection_revision: u64,
    pub page_index: u32,
    pub page_count: u32,
    pub total_properties: u32,
    #[serde(default)]
    pub targets: Vec<SceneAnchor>,
    pub groups: Vec<BimPropertyGroupReadModel>,
    #[serde(default)]
    pub diff: Option<super::diff::BimPropertyDiffReadModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_bim_entity: Option<BimParentEntityHint>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BimPropertiesDeliveryErrorKind {
    OversizedPropertyValue,
    OversizedMetadata,
    TooManyProperties,
}

/// Explicit failure for a property result that cannot be represented by the
/// bounded application transport. The server must emit this instead of
/// silently dropping the result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertiesDeliveryError {
    pub selection_revision: u64,
    pub kind: BimPropertiesDeliveryErrorKind,
    #[serde(default)]
    pub property: Option<String>,
    pub encoded_bytes: u32,
    pub max_bytes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertyNameMatch {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub measurement: Option<MeasurementMetadata>,
    pub object_count: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimPropertyValueMatch {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub value: CanonicalValue,
    pub display_value: String,
    pub measurement: Option<MeasurementMetadata>,
    pub object_count: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimObjectMatch {
    pub anchor: SceneAnchor,
    pub label: String,
    pub property: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_group: Option<String>,
    pub value: CanonicalValue,
    pub display_value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BimReplacementPreviewRow {
    pub anchor: SceneAnchor,
    pub label: String,
    pub property: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property_group: Option<String>,
    pub old_value: String,
    pub proposed_value: String,
    /// The typed compare-and-set value captured when the preview was built.
    pub expected_old_value: CanonicalValue,
    /// `None` means the replacement text cannot be represented by the
    /// original semantic value type and must be rejected on Apply.
    pub proposed_canonical_value: Option<CanonicalValue>,
    pub measurement: Option<MeasurementMetadata>,
}

impl BimReplacementPreviewRow {
    /// Converts a typed preview value to the JSON-native editor value while
    /// preserving the canonical value's scalar/array representation.
    pub fn proposed_editor_value(&self) -> Option<EditorValue> {
        match self.proposed_canonical_value.as_ref()? {
            CanonicalValue::Null => Some(EditorValue::Null),
            CanonicalValue::Bool(value) => Some(EditorValue::Bool(*value)),
            CanonicalValue::Integer(value) => Some(EditorValue::from(*value)),
            CanonicalValue::Real(value) => {
                serde_json::Number::from_f64(*value).map(EditorValue::Number)
            }
            CanonicalValue::Text(value) => Some(EditorValue::String(value.clone())),
            CanonicalValue::TextArray(values) => serde_json::to_value(values).ok(),
            CanonicalValue::NumberArray(values) => serde_json::to_value(values).ok(),
            CanonicalValue::Json(value) => serde_json::from_str(value).ok(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum BimSearchResult {
    PropertyNames {
        offset: u32,
        total: u32,
        matches: Vec<BimPropertyNameMatch>,
        has_more: bool,
    },
    PropertyValues {
        offset: u32,
        total: u32,
        matches: Vec<BimPropertyValueMatch>,
        has_more: bool,
    },
    Objects {
        offset: u32,
        total: u32,
        matches: Vec<BimObjectMatch>,
        has_more: bool,
    },
    ReplacementPreview {
        offset: u32,
        total: u32,
        rows: Vec<BimReplacementPreviewRow>,
        has_more: bool,
    },
}

impl BimSearchResult {
    pub const fn unclassified_label() -> &'static str {
        UNCLASSIFIED_LABEL
    }
}
