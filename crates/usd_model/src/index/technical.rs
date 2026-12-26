//! Authored technical spec identity and typed field values.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hash::HashDigest;
use crate::identity::IdentityScopeError;
use crate::index::push_length_prefixed;
use crate::measurement::MeasurementMetadata;
use crate::value::CanonicalValue;

const TECHNICAL_SPEC_KEY_PREFIX: &str = "spec:v1:";

/// Kind of authored scene description spec within a USD layer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TechnicalSpecKind {
    PseudoRoot,
    Prim,
    Attribute,
    Relationship,
    Variant,
    VariantSet,
}

impl TechnicalSpecKind {
    /// Returns the canonical snake-case string representation of this spec kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PseudoRoot => "pseudo_root",
            Self::Prim => "prim",
            Self::Attribute => "attribute",
            Self::Relationship => "relationship",
            Self::Variant => "variant",
            Self::VariantSet => "variant_set",
        }
    }
}

impl fmt::Display for TechnicalSpecKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Deserialize)]
struct RawTechnicalSpecKey {
    logical_layer_id: String,
    spec_path: String,
    spec_kind: TechnicalSpecKind,
}

/// Validated layer-scoped identity for an authored technical USD spec.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "RawTechnicalSpecKey")]
pub struct TechnicalSpecKey {
    logical_layer_id: String,
    spec_path: String,
    spec_kind: TechnicalSpecKind,
}

impl TechnicalSpecKey {
    /// Constructs a validated technical spec key.
    ///
    /// # Errors
    ///
    /// Returns an [`IdentityScopeError`] when `logical_layer_id` is empty or
    /// contains control characters, or when `spec_path` is empty, does not
    /// start with `'/'`, or contains control characters.
    pub fn try_new(
        logical_layer_id: impl Into<String>,
        spec_path: impl Into<String>,
        spec_kind: TechnicalSpecKind,
    ) -> Result<Self, IdentityScopeError> {
        let logical_layer_id = logical_layer_id.into();
        if logical_layer_id.trim().is_empty() {
            return Err(IdentityScopeError::EmptyLogicalLayerId);
        }
        if logical_layer_id.chars().any(char::is_control) {
            return Err(IdentityScopeError::InvalidLogicalLayerId);
        }

        let spec_path = spec_path.into();
        if spec_path.trim().is_empty() {
            return Err(IdentityScopeError::EmptySpecPath);
        }
        if !spec_path.starts_with('/') || spec_path.chars().any(char::is_control) {
            return Err(IdentityScopeError::InvalidSpecPath);
        }

        Ok(Self {
            logical_layer_id,
            spec_path,
            spec_kind,
        })
    }

    /// Returns the logical layer identifier that owns this spec.
    #[must_use]
    pub fn logical_layer_id(&self) -> &str {
        &self.logical_layer_id
    }

    /// Returns the authored spec path within the owning layer.
    #[must_use]
    pub fn spec_path(&self) -> &str {
        &self.spec_path
    }

    /// Returns the authored spec kind.
    #[must_use]
    pub const fn spec_kind(&self) -> TechnicalSpecKind {
        self.spec_kind
    }

    /// Encodes this key into an injective length-prefixed canonical string.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        let kind = self.spec_kind.as_str();
        let mut output = String::with_capacity(
            TECHNICAL_SPEC_KEY_PREFIX.len()
                + kind.len()
                + self.logical_layer_id.len()
                + self.spec_path.len()
                + 24,
        );
        output.push_str(TECHNICAL_SPEC_KEY_PREFIX);
        output.push_str(kind);
        output.push(':');
        push_length_prefixed(&mut output, &self.logical_layer_id);
        push_length_prefixed(&mut output, &self.spec_path);
        output
    }
}

impl TryFrom<RawTechnicalSpecKey> for TechnicalSpecKey {
    type Error = IdentityScopeError;

    fn try_from(raw: RawTechnicalSpecKey) -> Result<Self, Self::Error> {
        Self::try_new(raw.logical_layer_id, raw.spec_path, raw.spec_kind)
    }
}

/// One authored temporal sample pairing a USD time code with a typed value.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TimedValueSample {
    pub time_code: f64,
    pub value: CanonicalValue,
}

impl TimedValueSample {
    /// Compares two samples deterministically by time code, normalizing `-0.0` to `0.0`.
    #[must_use]
    pub fn cmp_time_code(&self, other: &Self) -> Ordering {
        normalize_time_code(self.time_code).total_cmp(&normalize_time_code(other.time_code))
    }
}

fn normalize_time_code(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

/// Typed authored field value, temporal samples, and ordered targets on a spec.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TypedAuthoredField {
    pub name: String,
    pub usd_type_name: Option<String>,
    pub default_value: Option<CanonicalValue>,
    #[serde(default)]
    pub time_samples: Vec<TimedValueSample>,
    #[serde(default)]
    pub ordered_targets: Vec<String>,
    #[serde(default)]
    pub measurement: Option<MeasurementMetadata>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_custom: bool,
}

/// Authored technical spec snapshot with deterministic field map and digest.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TechnicalSpecRecord {
    pub key: TechnicalSpecKey,
    pub prim_path: String,
    pub specifier: Option<String>,
    pub type_name: Option<String>,
    pub kind: Option<String>,
    /// Authored direct child prim names in exact declaration order for
    /// container specs (`PseudoRoot`, `Prim`, `Variant`); empty otherwise.
    #[serde(default)]
    pub authored_prim_children: Vec<String>,
    pub fields: BTreeMap<String, TypedAuthoredField>,
    pub signature: HashDigest,
}
