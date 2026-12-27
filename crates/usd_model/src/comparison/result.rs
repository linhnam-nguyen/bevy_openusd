//! Comparison identity, recipe configuration, summary counts, and root comparison result.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::comparison::category::{ChangeCategory, ChangeCategorySet, ChangePresence};
use crate::comparison::engineering::{
    ComparisonDiagnostic, EngineeringEntityChange, GenericTechnicalChange, SharedMaterialChange,
    StageLayerChange,
};
use crate::comparison::geometry::GeometryEquivalenceRecord;
use crate::comparison::impact::{ImpactedOccurrence, UncertainImpactRecord};
use crate::comparison::migration::ProfileMigrationSummary;
use crate::comparison::technical::TechnicalChangeRecord;
use crate::hash::HashDigest;
use crate::index::push_length_prefixed;

/// Schema version of [`SemanticComparisonResult`].
pub const COMPARISON_RESULT_SCHEMA_VERSION: u32 = 2;

/// Recipe version of the semantic and technical comparison engine.
pub const COMPARISON_ENGINE_RECIPE_VERSION: u32 = 2;

/// Default geometry equivalence tolerance in nanometers (`0.1 mm` = `1e-4 m`).
pub const DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS: u64 = 100_000;

const COMPARISON_RECIPE_KEY_PREFIX: &str = "cmp-recipe:v1:";
const COMPARISON_IDENTITY_KEY_PREFIX: &str = "cmp-id:v1:";

/// Strategy used to compare geometry representations across revisions.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GeometryComparisonMode {
    ExactSignatureOnly,
    #[default]
    ProgressiveEquivalence,
}

impl GeometryComparisonMode {
    /// Returns the canonical snake-case string representation of this comparison mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactSignatureOnly => "exact_signature_only",
            Self::ProgressiveEquivalence => "progressive_equivalence",
        }
    }
}

impl fmt::Display for GeometryComparisonMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Tolerance and strategy configuration for geometry equivalence checks.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct GeometryEquivalenceConfig {
    pub tolerance_nanometers: u64,
    pub mode: GeometryComparisonMode,
}

impl Default for GeometryEquivalenceConfig {
    fn default() -> Self {
        Self {
            tolerance_nanometers: DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS,
            mode: GeometryComparisonMode::ProgressiveEquivalence,
        }
    }
}

/// Complete deterministic recipe governing how a comparison is computed.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ComparisonRecipe {
    pub engine_recipe_version: u32,
    pub schema_version: u32,
    pub profile_id: Option<String>,
    pub profile_version: Option<String>,
    pub profile_hash: Option<HashDigest>,
    pub semantic_config_hash: HashDigest,
    pub extraction_recipe_version: u32,
    pub derived_index_schema_version: u32,
    pub geometry: GeometryEquivalenceConfig,
    pub collect_field_details: bool,
    pub include_representation_order_changes: bool,
}

impl ComparisonRecipe {
    /// Encodes this recipe into an injective length-prefixed canonical key.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        let profile_hash_hex = self.profile_hash.map(HashDigest::to_hex);
        let semantic_config_hex = self.semantic_config_hash.to_hex();
        let mut output = String::with_capacity(256);
        output.push_str(COMPARISON_RECIPE_KEY_PREFIX);
        push_u32(&mut output, self.engine_recipe_version);
        push_u32(&mut output, self.schema_version);
        push_opt_length_prefixed(&mut output, self.profile_id.as_deref());
        push_opt_length_prefixed(&mut output, self.profile_version.as_deref());
        push_opt_length_prefixed(&mut output, profile_hash_hex.as_deref());
        push_length_prefixed(&mut output, &semantic_config_hex);
        push_u32(&mut output, self.extraction_recipe_version);
        push_u32(&mut output, self.derived_index_schema_version);
        push_u64(&mut output, self.geometry.tolerance_nanometers);
        push_length_prefixed(&mut output, self.geometry.mode.as_str());
        push_bool(&mut output, self.collect_field_details);
        push_bool(&mut output, self.include_representation_order_changes);
        output
    }
}

/// Complete cache and provenance identity for a semantic comparison result.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ComparisonIdentity {
    pub baseline_index_id: HashDigest,
    pub target_index_id: HashDigest,
    pub baseline_source_proof_hash: HashDigest,
    pub target_source_proof_hash: HashDigest,
    pub baseline_revision_id: String,
    pub target_revision_id: String,
    pub baseline_is_dirty_working: bool,
    pub target_is_dirty_working: bool,
    pub recipe: ComparisonRecipe,
}

impl ComparisonIdentity {
    /// Encodes this comparison identity into an injective length-prefixed canonical key.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        let recipe_key = self.recipe.to_canonical_key();
        let mut output = String::with_capacity(
            COMPARISON_IDENTITY_KEY_PREFIX.len()
                + 256
                + self.baseline_revision_id.len()
                + self.target_revision_id.len()
                + recipe_key.len()
                + 64,
        );
        output.push_str(COMPARISON_IDENTITY_KEY_PREFIX);
        push_length_prefixed(&mut output, &self.baseline_index_id.to_hex());
        push_length_prefixed(&mut output, &self.target_index_id.to_hex());
        push_length_prefixed(&mut output, &self.baseline_source_proof_hash.to_hex());
        push_length_prefixed(&mut output, &self.target_source_proof_hash.to_hex());
        push_length_prefixed(&mut output, &self.baseline_revision_id);
        push_length_prefixed(&mut output, &self.target_revision_id);
        push_bool(&mut output, self.baseline_is_dirty_working);
        push_bool(&mut output, self.target_is_dirty_working);
        push_length_prefixed(&mut output, &recipe_key);
        output
    }
}

/// Entity counts broken down by [`ChangePresence`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PresenceCounts {
    pub created: usize,
    pub deleted: usize,
    pub modified: usize,
    pub unchanged: usize,
}

impl PresenceCounts {
    /// Increments the counter corresponding to `presence`.
    pub fn record(&mut self, presence: ChangePresence) {
        match presence {
            ChangePresence::Created => self.created += 1,
            ChangePresence::Deleted => self.deleted += 1,
            ChangePresence::Modified => self.modified += 1,
            ChangePresence::Unchanged => self.unchanged += 1,
        }
    }
}

/// Non-additive per-category counts across changed entities.
///
/// One entity carrying multiple independent categories increments each
/// corresponding counter by `1`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CategoryCounts {
    pub transform: usize,
    pub geometry: usize,
    #[serde(rename = "type")]
    pub type_change: usize,
    pub schema_and_kind: usize,
    pub properties: usize,
    pub hierarchy: usize,
    pub appearance: usize,
    pub visibility_and_state: usize,
    pub relationships: usize,
    pub composition: usize,
    pub instancing: usize,
    pub behavior: usize,
    pub other: usize,
    pub temporal_modified: usize,
}

impl CategoryCounts {
    /// Increments the count recorded for `category` by one.
    pub fn increment(&mut self, category: ChangeCategory) {
        match category {
            ChangeCategory::Transform => self.transform += 1,
            ChangeCategory::Geometry => self.geometry += 1,
            ChangeCategory::Type => self.type_change += 1,
            ChangeCategory::SchemaAndKind => self.schema_and_kind += 1,
            ChangeCategory::Properties => self.properties += 1,
            ChangeCategory::Hierarchy => self.hierarchy += 1,
            ChangeCategory::Appearance => self.appearance += 1,
            ChangeCategory::VisibilityAndState => self.visibility_and_state += 1,
            ChangeCategory::Relationships => self.relationships += 1,
            ChangeCategory::Composition => self.composition += 1,
            ChangeCategory::Instancing => self.instancing += 1,
            ChangeCategory::Behavior => self.behavior += 1,
            ChangeCategory::Other => self.other += 1,
        }
    }

    /// Records every category present in `categories` and increments
    /// `temporal_modified` when `has_temporal` is `true`.
    pub fn record_categories(&mut self, categories: ChangeCategorySet, has_temporal: bool) {
        for category in categories.iter() {
            self.increment(category);
        }
        if has_temporal {
            self.temporal_modified += 1;
        }
    }
}

/// Top-level summary counters across all engineering and technical comparison buckets.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonSummary {
    pub instances: PresenceCounts,
    pub instance_categories: CategoryCounts,
    pub types: PresenceCounts,
    pub type_categories: CategoryCounts,
    pub shared_materials: PresenceCounts,
    pub stage_and_layers: PresenceCounts,
    pub generic_technical: PresenceCounts,
    pub technical_change_count: usize,
    pub representation_only_change_count: usize,
    pub unresolved_identity_count: usize,
    pub diagnostic_count: usize,
    pub geometry_proven_equivalent_count: usize,
    pub geometry_uncertain_count: usize,
    pub impacted_occurrence_count: usize,
    pub direct_impacted_occurrence_count: usize,
    pub indirect_impacted_occurrence_count: usize,
    pub uncertain_impact_count: usize,
    #[serde(default)]
    pub migration_reconciled_count: usize,
    #[serde(default)]
    pub migration_unresolved_count: usize,
    #[serde(default)]
    pub migration_only_change_count: usize,
}

/// Complete deterministic result of comparing two derived semantic indices.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SemanticComparisonResult {
    pub identity: ComparisonIdentity,
    pub summary: ComparisonSummary,
    pub engineering_instances: Vec<EngineeringEntityChange>,
    pub engineering_types: Vec<EngineeringEntityChange>,
    pub shared_materials: Vec<SharedMaterialChange>,
    pub stage_and_layer_changes: Vec<StageLayerChange>,
    pub generic_technical_changes: Vec<GenericTechnicalChange>,
    pub technical_changes: Vec<TechnicalChangeRecord>,
    pub geometry_evaluations: Vec<GeometryEquivalenceRecord>,
    pub impacted_occurrences: Vec<ImpactedOccurrence>,
    pub uncertain_impacts: Vec<UncertainImpactRecord>,
    pub diagnostics: Vec<ComparisonDiagnostic>,
    pub fast_path_unchanged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_migration: Option<ProfileMigrationSummary>,
}

impl SemanticComparisonResult {
    /// Returns `true` when this result matches `expected` exactly.
    #[must_use]
    pub fn matches_identity(&self, expected: &ComparisonIdentity) -> bool {
        &self.identity == expected
    }
}

fn push_u32(output: &mut String, value: u32) {
    use std::fmt::Write;
    let _ = write!(output, "{value}:");
}

fn push_u64(output: &mut String, value: u64) {
    use std::fmt::Write;
    let _ = write!(output, "{value}:");
}

fn push_bool(output: &mut String, value: bool) {
    output.push(if value { '1' } else { '0' });
    output.push(':');
}

fn push_opt_length_prefixed(output: &mut String, value: Option<&str>) {
    match value {
        None => output.push_str("0:"),
        Some(text) => {
            output.push_str("1:");
            push_length_prefixed(output, text);
        }
    }
}
