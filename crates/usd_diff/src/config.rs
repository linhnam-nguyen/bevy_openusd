//! Configuration for pure snapshot and derived-index comparison.

use usd_model::GeometryEquivalenceConfig;

/// Comparison options that do not change semantic classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiffConfig {
    /// Whether to materialize property-level metadata changes when the
    /// metadata hash differs.
    pub collect_metadata_changes: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            collect_metadata_changes: true,
        }
    }
}

/// Deterministic comparison options for the typed derived-index change engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TypedDiffConfig {
    /// Tolerance and equivalence strategy used for geometry comparisons.
    pub geometry: GeometryEquivalenceConfig,
    /// Whether to retain field value payloads and metadata deltas on change records.
    pub collect_field_details: bool,
    /// Whether to emit suppressed technical records for pure sibling declaration reorders.
    pub include_representation_order_changes: bool,
}

impl Default for TypedDiffConfig {
    fn default() -> Self {
        Self {
            geometry: GeometryEquivalenceConfig::default(),
            collect_field_details: true,
            include_representation_order_changes: true,
        }
    }
}
