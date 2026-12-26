//! Pure semantic and technical comparison for [`usd_model`] snapshots and derived indices.
//!
//! This crate deliberately has no dependency on Bevy, OpenUSD, Turso, or Git.
//! It compares stable snapshot and derived-index values and leaves runtime
//! projection, storage, and history loading to their owning layers.

mod classification;
mod config;
mod engine;
mod geometry_equivalence;
mod impact;
mod metadata;
pub mod recreation;
mod schema_classifier;
mod typed_engine;

pub use config::{DiffConfig, TypedDiffConfig};
pub use engine::{DiffSummary, EntityDiff, StageDiff, compare, compare_with_config};
pub use metadata::{MetadataChange, metadata_changes};
pub use recreation::{RecreationCandidate, RecreationReason};
pub use typed_engine::{ComparisonError, compare_derived_indices, comparison_identity};
