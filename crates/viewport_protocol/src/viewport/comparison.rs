//! Read-only viewport comparison presentation intents, filters, and read models.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use usd_model::comparison::{ChangeCategorySet, TemporalQualifier};

use super::read_models::{ColorRgb8, SceneAnchor};
use crate::ProtocolValidationError;

const MAX_COMPARISON_KEY_BYTES: usize = 4096;
const MAX_AVAILABILITY_REASONS: usize = 64;
const MAX_AVAILABILITY_REASON_BYTES: usize = 512;
const MAX_HISTORICAL_DISPLAY_NAME_BYTES: usize = 512;
const MAX_HISTORICAL_REASON_BYTES: usize = 512;
const MAX_HISTORICAL_PROPERTIES: usize = 256;
const MAX_HISTORICAL_PROPERTY_NAME_BYTES: usize = 512;
const MAX_HISTORICAL_PROPERTY_VALUE_BYTES: usize = 4096;
const MAX_HISTORICAL_PROPERTY_META_BYTES: usize = 256;

/// Revision side referenced by a comparison occurrence or historical selection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonSide {
    Before,
    After,
}

/// Viewport presentation mode used when visually comparing two revisions.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonPresentationMode {
    Before,
    #[default]
    Overlay,
    After,
}

/// Coverage status of historical baseline geometry for an active comparison.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoricalGeometryAvailabilityStatus {
    #[default]
    Complete,
    Partial,
    Unavailable,
}

/// Summarizes historical baseline geometry availability and render-route support.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonAvailabilitySummary {
    pub status: HistoricalGeometryAvailabilityStatus,
    pub resolved_before_occurrences: u32,
    pub missing_before_occurrences: u32,
    #[serde(default)]
    pub missing_reasons: Vec<String>,
    #[serde(default)]
    pub packed_route_active: bool,
    #[serde(default)]
    pub solari_supported: bool,
}

impl ComparisonAvailabilitySummary {
    /// Validates bounded diagnostic reasons and NUL-safety.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        if self.missing_reasons.len() > MAX_AVAILABILITY_REASONS {
            return Err(ProtocolValidationError::InvalidInput {
                field: "comparison.availability.missing_reasons",
            });
        }
        for reason in &self.missing_reasons {
            validate_bounded_text_with_limit(
                "comparison.availability.missing_reasons",
                reason,
                MAX_AVAILABILITY_REASON_BYTES,
            )?;
        }
        Ok(())
    }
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

/// Color and optional ghost opacity specification for one comparison legend role.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComparisonLegendColorSpec {
    pub role: ComparisonLegendRole,
    pub color: ColorRgb8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ghost_opacity_percent: Option<u8>,
}

impl ComparisonLegendRole {
    /// Returns the deterministic presence-first RGB color for this legend role.
    pub const fn default_color(self) -> ColorRgb8 {
        match self {
            Self::Created => ColorRgb8::new(52, 211, 153),
            Self::Deleted => ColorRgb8::new(244, 63, 94),
            Self::Modified => ColorRgb8::new(245, 158, 11),
            Self::IndirectImpact => ColorRgb8::new(56, 189, 248),
            Self::Uncertain => ColorRgb8::new(168, 85, 247),
            Self::Unchanged => ColorRgb8::new(148, 163, 184),
        }
    }

    /// Returns all legend roles in presence-first precedence order with default styling.
    pub fn default_legend() -> Vec<ComparisonLegendColorSpec> {
        [
            (Self::Created, None),
            (Self::Deleted, Some(38)),
            (Self::Modified, Some(38)),
            (Self::IndirectImpact, None),
            (Self::Uncertain, None),
            (Self::Unchanged, None),
        ]
        .into_iter()
        .map(|(role, ghost_opacity_percent)| ComparisonLegendColorSpec {
            role,
            color: role.default_color(),
            ghost_opacity_percent,
        })
        .collect()
    }
}

/// Read-only BIM property reported for a selected historical comparison occurrence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HistoricalBimProperty {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl HistoricalBimProperty {
    /// Validates non-empty property name and bounded, NUL-free property metadata.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        validate_bounded_text_with_limit(
            "comparison.historical_selection.property.name",
            &self.name,
            MAX_HISTORICAL_PROPERTY_NAME_BYTES,
        )?;
        validate_optional_empty_bounded_text(
            "comparison.historical_selection.property.value",
            &self.value,
            MAX_HISTORICAL_PROPERTY_VALUE_BYTES,
        )?;
        if let Some(group) = self.group.as_deref() {
            validate_optional_empty_bounded_text(
                "comparison.historical_selection.property.group",
                group,
                MAX_HISTORICAL_PROPERTY_META_BYTES,
            )?;
        }
        if let Some(unit) = self.unit.as_deref() {
            validate_optional_empty_bounded_text(
                "comparison.historical_selection.property.unit",
                unit,
                MAX_HISTORICAL_PROPERTY_META_BYTES,
            )?;
        }
        Ok(())
    }
}

/// Read-only inspection model for a historical occurrence selected during comparison.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HistoricalSelectionReadModel {
    pub comparison_identity_key: String,
    pub side: ComparisonSide,
    pub source_revision_id: String,
    pub occurrence_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engineering_key: Option<String>,
    pub display_name: String,
    pub prim_path: String,
    pub legend_role: ComparisonLegendRole,
    #[serde(default)]
    pub categories: ChangeCategorySet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_current_anchor: Option<SceneAnchor>,
    pub geometry_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_unavailable_reason: Option<String>,
    #[serde(default = "default_read_only_true")]
    pub read_only: bool,
    #[serde(default)]
    pub properties: Vec<HistoricalBimProperty>,
}

const fn default_read_only_true() -> bool {
    true
}

impl HistoricalSelectionReadModel {
    /// Validates bounded identifiers, read-only invariant, linked anchor, and properties.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        validate_bounded_text(
            "comparison.historical_selection.comparison_identity_key",
            &self.comparison_identity_key,
        )?;
        validate_bounded_text(
            "comparison.historical_selection.source_revision_id",
            &self.source_revision_id,
        )?;
        validate_bounded_text(
            "comparison.historical_selection.occurrence_key",
            &self.occurrence_key,
        )?;
        if let Some(engineering_key) = self.engineering_key.as_deref() {
            validate_bounded_text(
                "comparison.historical_selection.engineering_key",
                engineering_key,
            )?;
        }
        validate_bounded_text_with_limit(
            "comparison.historical_selection.display_name",
            &self.display_name,
            MAX_HISTORICAL_DISPLAY_NAME_BYTES,
        )?;
        validate_bounded_text("comparison.historical_selection.prim_path", &self.prim_path)?;
        if !self.prim_path.starts_with('/') {
            return Err(ProtocolValidationError::InvalidInput {
                field: "comparison.historical_selection.prim_path",
            });
        }
        if let Some(anchor) = &self.linked_current_anchor {
            anchor.validate()?;
        }
        if let Some(reason) = self.geometry_unavailable_reason.as_deref() {
            validate_bounded_text_with_limit(
                "comparison.historical_selection.geometry_unavailable_reason",
                reason,
                MAX_HISTORICAL_REASON_BYTES,
            )?;
        }
        if !self.read_only {
            return Err(ProtocolValidationError::InvalidInput {
                field: "comparison.historical_selection.read_only",
            });
        }
        if self.properties.len() > MAX_HISTORICAL_PROPERTIES {
            return Err(ProtocolValidationError::InvalidInput {
                field: "comparison.historical_selection.properties",
            });
        }
        for property in &self.properties {
            property.validate()?;
        }
        Ok(())
    }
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
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub availability: ComparisonAvailabilitySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_selection: Option<HistoricalSelectionReadModel>,
    #[serde(default)]
    pub legend: Vec<ComparisonLegendColorSpec>,
}

impl ComparisonPresentationReadModel {
    /// Creates an inactive, read-only comparison presentation read model.
    pub fn inactive(generation: u64) -> Self {
        Self {
            active: None,
            supported_modes: vec![
                ComparisonPresentationMode::Before,
                ComparisonPresentationMode::Overlay,
                ComparisonPresentationMode::After,
            ],
            read_only_guaranteed: true,
            generation,
            availability: ComparisonAvailabilitySummary::default(),
            historical_selection: None,
            legend: ComparisonLegendRole::default_legend(),
        }
    }

    /// Validates read-only invariants, active intent, availability, selection, and legend entries.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        if !self.read_only_guaranteed {
            return Err(ProtocolValidationError::InvalidInput {
                field: "comparison.read_only_guaranteed",
            });
        }
        if let Some(active) = &self.active {
            active.validate()?;
        }
        self.availability.validate()?;
        if let Some(selection) = &self.historical_selection {
            selection.validate()?;
        }
        for entry in &self.legend {
            if entry
                .ghost_opacity_percent
                .is_some_and(|opacity| opacity > 100)
            {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "comparison.legend.ghost_opacity_percent",
                });
            }
        }
        Ok(())
    }
}

pub(super) fn validate_historical_occurrence_selection(
    occurrence_key: Option<&str>,
    side: Option<ComparisonSide>,
) -> Result<(), ProtocolValidationError> {
    match (occurrence_key, side) {
        (Some(key), Some(_)) => {
            validate_bounded_text("comparison.historical_selection.occurrence_key", key)
        }
        (None, None) => Ok(()),
        (Some(_), None) | (None, Some(_)) => Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.side",
        }),
    }
}

fn validate_bounded_text(field: &'static str, value: &str) -> Result<(), ProtocolValidationError> {
    validate_bounded_text_with_limit(field, value, MAX_COMPARISON_KEY_BYTES)
}

fn validate_bounded_text_with_limit(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ProtocolValidationError> {
    if value.trim().is_empty() {
        return Err(ProtocolValidationError::EmptyField { field });
    }
    if value.len() > max_bytes || value.contains('\0') {
        return Err(ProtocolValidationError::InvalidInput { field });
    }
    Ok(())
}

fn validate_optional_empty_bounded_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ProtocolValidationError> {
    if value.len() > max_bytes || value.contains('\0') {
        return Err(ProtocolValidationError::InvalidInput { field });
    }
    Ok(())
}
