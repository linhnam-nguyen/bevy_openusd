//! Typed read-model and control enums for rigid imported-model repositioning.

use serde::{Deserialize, Serialize};

use crate::{ProtocolValidationError, SceneAnchor};

/// Active pivot mode for imported-model repositioning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportRepositionPivotMode {
    #[default]
    Origin,
    Custom,
}

/// Active pointer sub-mode while imported-model repositioning is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportRepositionSubMode {
    #[default]
    Manipulate,
    PickPivot,
    SnapToVertex,
}

/// Authoritative transient read model for an active imported-model Move session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportRepositionReadModel {
    pub target: SceneAnchor,
    pub tool_token: u64,
    pub delta_project: [f64; 3],
    pub rotation_z_deg: f64,
    pub linear_unit: String,
    pub meters_per_unit: f64,
    pub stage_up_axis: String,
    pub coordinate_convention: String,
    pub pivot_mode: ImportRepositionPivotMode,
    pub pivot_world: [f64; 3],
    pub sub_mode: ImportRepositionSubMode,
    pub snap_increments: bool,
    /// Linear snap step expressed in stage `linear_unit` (matching `delta_project`).
    pub snap_linear_step: f64,
    /// Angular snap step in degrees around vertical-up Z.
    pub snap_angle_step_deg: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover_snap_world: Option<[f64; 3]>,
    pub has_verified_original_placement: bool,
    pub has_pending_changes: bool,
    pub differs_from_original: bool,
}

impl ImportRepositionReadModel {
    /// Validate invariants on wire deserialization and projection.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        self.target.validate()?;
        if self.tool_token == 0 {
            return Err(ProtocolValidationError::InvalidInput {
                field: "import_reposition.tool_token",
            });
        }
        if !self.delta_project.iter().all(|v| v.is_finite())
            || !self.rotation_z_deg.is_finite()
            || !self.pivot_world.iter().all(|v| v.is_finite())
            || !self.meters_per_unit.is_finite()
            || self.meters_per_unit <= 0.0
            || !self.snap_linear_step.is_finite()
            || self.snap_linear_step <= 0.0
            || !self.snap_angle_step_deg.is_finite()
            || self.snap_angle_step_deg <= 0.0
            || self
                .hover_snap_world
                .is_some_and(|point| !point.iter().all(|v| v.is_finite()))
        {
            return Err(ProtocolValidationError::InvalidInput {
                field: "import_reposition.numeric",
            });
        }
        if self.linear_unit.trim().is_empty()
            || self.stage_up_axis.trim().is_empty()
            || self.coordinate_convention.trim().is_empty()
        {
            return Err(ProtocolValidationError::EmptyField {
                field: "import_reposition.units",
            });
        }
        Ok(())
    }
}
