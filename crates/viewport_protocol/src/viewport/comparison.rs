//! Read-only viewport comparison presentation intents, filters, and read models.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use usd_model::comparison::{ChangeCategorySet, TemporalQualifier};

use crate::ProtocolValidationError;

const MAX_COMPARISON_KEY_BYTES: usize = 4096;

/// Viewport presentation mode used when visually comparing two revisions.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonPresentationMode {
    Before,
    #[default]
    Overlay,
    After,
}

/// Legend classification ordered by presence-first deterministic precedence:
/// `Created > Deleted > Modified > IndirectImpact > Uncertain > Unchanged`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonLegendRole {
    Created,
    Deleted,
    Modified,
    IndirectImpact,
    Uncertain,
    Unchanged,
}

/// Filter controlling which comparison differences are highlighted in the viewport.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonPresentationFilter {
    /// Empty selects all change categories.
    #[serde(default)]
    pub categories: ChangeCategorySet,
    /// Empty selects all temporal states.
    #[serde(default)]
    pub temporal_qualifiers: Vec<TemporalQualifier>,
    #[serde(default)]
    pub include_indirect_impacts: bool,
    #[serde(default)]
    pub show_unchanged: bool,
    #[serde(default = "default_show_before_ghosts")]
    pub show_before_ghosts: bool,
}

const fn default_show_before_ghosts() -> bool {
    true
}

impl Default for ComparisonPresentationFilter {
    fn default() -> Self {
        Self {
            categories: ChangeCategorySet::empty(),
            temporal_qualifiers: Vec::new(),
            include_indirect_impacts: false,
            show_unchanged: false,
            show_before_ghosts: default_show_before_ghosts(),
        }
    }
}

/// Client intent describing a read-only revision comparison presentation state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonPresentationIntent {
    pub comparison_identity_key: String,
    pub baseline_revision_id: String,
    pub target_revision_id: String,
    pub mode: ComparisonPresentationMode,
    #[serde(default)]
    pub filter: ComparisonPresentationFilter,
    #[serde(default)]
    pub focused_occurrence_key: Option<String>,
}

impl ComparisonPresentationIntent {
    /// Validates required revision keys, bounds, NUL-safety, and filter uniqueness.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        validate_bounded_text(
            "comparison.comparison_identity_key",
            &self.comparison_identity_key,
        )?;
        validate_bounded_text(
            "comparison.baseline_revision_id",
            &self.baseline_revision_id,
        )?;
        validate_bounded_text("comparison.target_revision_id", &self.target_revision_id)?;
        if let Some(focused_key) = self.focused_occurrence_key.as_deref() {
            validate_bounded_text("comparison.focused_occurrence_key", focused_key)?;
        }
        let mut seen_qualifiers = HashSet::with_capacity(self.filter.temporal_qualifiers.len());
        for qualifier in &self.filter.temporal_qualifiers {
            if !seen_qualifiers.insert(*qualifier) {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "comparison.filter.temporal_qualifiers",
                });
            }
        }
        Ok(())
    }
}

/// Authoritative read model describing active viewport comparison presentation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonPresentationReadModel {
    pub active: Option<ComparisonPresentationIntent>,
    pub supported_modes: Vec<ComparisonPresentationMode>,
    /// Invariant: always `true`; comparison presentation never mutates authored USD.
    pub read_only_guaranteed: bool,
}

fn validate_bounded_text(field: &'static str, value: &str) -> Result<(), ProtocolValidationError> {
    if value.trim().is_empty() {
        return Err(ProtocolValidationError::EmptyField { field });
    }
    if value.len() > MAX_COMPARISON_KEY_BYTES || value.contains('\0') {
        return Err(ProtocolValidationError::InvalidInput { field });
    }
    Ok(())
}
