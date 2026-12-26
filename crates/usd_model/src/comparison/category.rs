//! Change presence states, non-additive change categories, and temporal qualifiers.

use std::fmt;

use serde::de;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Lifecycle presence status of a compared entity or scope between baseline and target.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangePresence {
    Created,
    Deleted,
    Modified,
    Unchanged,
}

impl ChangePresence {
    /// Returns the canonical snake-case string representation of this presence state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Deleted => "deleted",
            Self::Modified => "modified",
            Self::Unchanged => "unchanged",
        }
    }
}

impl fmt::Display for ChangePresence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Independent domain categories describing how an entity or technical spec changed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeCategory {
    Transform,
    Geometry,
    Type,
    SchemaAndKind,
    Properties,
    Hierarchy,
    Appearance,
    VisibilityAndState,
    Relationships,
    Composition,
    Instancing,
    Behavior,
    Other,
}

impl ChangeCategory {
    /// All categories in deterministic canonical order.
    pub const ALL: [ChangeCategory; 13] = [
        Self::Transform,
        Self::Geometry,
        Self::Type,
        Self::SchemaAndKind,
        Self::Properties,
        Self::Hierarchy,
        Self::Appearance,
        Self::VisibilityAndState,
        Self::Relationships,
        Self::Composition,
        Self::Instancing,
        Self::Behavior,
        Self::Other,
    ];

    /// Returns the canonical snake-case string representation of this category.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transform => "transform",
            Self::Geometry => "geometry",
            Self::Type => "type",
            Self::SchemaAndKind => "schema_and_kind",
            Self::Properties => "properties",
            Self::Hierarchy => "hierarchy",
            Self::Appearance => "appearance",
            Self::VisibilityAndState => "visibility_and_state",
            Self::Relationships => "relationships",
            Self::Composition => "composition",
            Self::Instancing => "instancing",
            Self::Behavior => "behavior",
            Self::Other => "other",
        }
    }

    /// Returns the unique single-bit mask assigned to this category.
    #[must_use]
    pub const fn bit(self) -> u32 {
        match self {
            Self::Transform => 1 << 0,
            Self::Geometry => 1 << 1,
            Self::Type => 1 << 2,
            Self::SchemaAndKind => 1 << 3,
            Self::Properties => 1 << 4,
            Self::Hierarchy => 1 << 5,
            Self::Appearance => 1 << 6,
            Self::VisibilityAndState => 1 << 7,
            Self::Relationships => 1 << 8,
            Self::Composition => 1 << 9,
            Self::Instancing => 1 << 10,
            Self::Behavior => 1 << 11,
            Self::Other => 1 << 12,
        }
    }
}

impl fmt::Display for ChangeCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Deterministic bitmask-backed set of independent non-additive [`ChangeCategory`] values.
///
/// Serializes as a deterministic sorted sequence of category names and rejects
/// duplicate or unknown category entries during deserialization.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ChangeCategorySet {
    bits: u32,
}

impl ChangeCategorySet {
    /// Returns an empty category set.
    #[must_use]
    pub const fn empty() -> Self {
        Self { bits: 0 }
    }

    /// Returns a singleton set containing only `category`.
    #[must_use]
    pub const fn from_category(category: ChangeCategory) -> Self {
        Self {
            bits: category.bit(),
        }
    }

    /// Inserts `category` into this set.
    pub fn insert(&mut self, category: ChangeCategory) {
        self.bits |= category.bit();
    }

    /// Returns `true` when `category` is present in this set.
    #[must_use]
    pub const fn contains(self, category: ChangeCategory) -> bool {
        (self.bits & category.bit()) != 0
    }

    /// Returns `true` when this set contains no categories.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// Returns the number of distinct categories in this set.
    #[must_use]
    pub const fn len(self) -> usize {
        self.bits.count_ones() as usize
    }

    /// Iterates over all present categories in deterministic [`ChangeCategory::ALL`] order.
    pub fn iter(self) -> impl Iterator<Item = ChangeCategory> {
        ChangeCategory::ALL
            .into_iter()
            .filter(move |&category| self.contains(category))
    }
}

impl From<ChangeCategory> for ChangeCategorySet {
    fn from(category: ChangeCategory) -> Self {
        Self::from_category(category)
    }
}

impl Serialize for ChangeCategorySet {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for category in self.iter() {
            seq.serialize_element(&category)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for ChangeCategorySet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let categories = Vec::<ChangeCategory>::deserialize(deserializer)?;
        let mut set = Self::empty();
        for category in categories {
            if set.contains(category) {
                return Err(de::Error::custom(format!(
                    "duplicate change category '{}'",
                    category.as_str()
                )));
            }
            set.insert(category);
        }
        Ok(set)
    }
}

/// Orthogonal temporal qualifier describing time-varying or timing changes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TemporalQualifier {
    TimeSamplesAdded,
    TimeSamplesRemoved,
    TimeSamplesModified,
    SplineModified,
    InterpolationModified,
    VariabilityModified,
    StageTimingModified,
}

impl TemporalQualifier {
    /// Returns the canonical snake-case string representation of this temporal qualifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TimeSamplesAdded => "time_samples_added",
            Self::TimeSamplesRemoved => "time_samples_removed",
            Self::TimeSamplesModified => "time_samples_modified",
            Self::SplineModified => "spline_modified",
            Self::InterpolationModified => "interpolation_modified",
            Self::VariabilityModified => "variability_modified",
            Self::StageTimingModified => "stage_timing_modified",
        }
    }
}

impl fmt::Display for TemporalQualifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured temporal diff detail attached to a technical change record.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TemporalChangeDetail {
    pub qualifiers: Vec<TemporalQualifier>,
    pub added_time_codes: Vec<f64>,
    pub removed_time_codes: Vec<f64>,
    pub modified_time_codes: Vec<f64>,
    pub old_interpolation: Option<String>,
    pub new_interpolation: Option<String>,
}
