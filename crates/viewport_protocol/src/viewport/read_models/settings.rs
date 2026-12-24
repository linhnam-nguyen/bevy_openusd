use serde::{Deserialize, Serialize};

use super::identity::{ColorRgb8, RenderMode};
use crate::ProtocolValidationError;
use crate::stream::{MAX_FPS, MIN_FPS};

/// Viewer environment fields not already owned by the renderer presentation
/// read model. Renderer mode, shadows, grid visibility, and grid origin remain
/// authoritative in [`RendererConfiguration`] and [`PresentationReadModel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerEnvironmentSettings {
    pub grid_color: ColorRgb8,
    pub background_color: ColorRgb8,
    pub default_surface_color: ColorRgb8,
    #[serde(default)]
    pub camera_relative_lighting: bool,
}

impl Default for ViewerEnvironmentSettings {
    fn default() -> Self {
        Self {
            grid_color: ColorRgb8::new(0x6B, 0x72, 0x80),
            background_color: ColorRgb8::new(0x11, 0x18, 0x27),
            default_surface_color: ColorRgb8::new(0x9C, 0xA3, 0xAF),
            camera_relative_lighting: false,
        }
    }
}

/// Compatibility range for saved Selection presentation preferences. The
/// legacy normal value (2) is retained; larger legacy values select Large.
pub const MIN_GIZMO_SIZE_LEVEL: u8 = 1;
pub const MAX_GIZMO_SIZE_LEVEL: u8 = 10;
pub const DEFAULT_GIZMO_SIZE_LEVEL: u8 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GizmoSizePreset {
    Small,
    #[default]
    Normal,
    Large,
}

impl GizmoSizePreset {
    pub const ALL: [Self; 3] = [Self::Small, Self::Normal, Self::Large];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Normal => "Normal",
            Self::Large => "Large",
        }
    }

    pub const fn from_level(level: u8) -> Self {
        match level {
            1 => Self::Small,
            3..=10 => Self::Large,
            _ => Self::Normal,
        }
    }

    pub const fn level(self) -> u8 {
        match self {
            Self::Small => 1,
            Self::Normal => 2,
            Self::Large => 10,
        }
    }

    pub const fn css_pixels(self) -> f32 {
        match self {
            Self::Small => 60.0,
            Self::Normal => 80.0,
            Self::Large => 110.0,
        }
    }
}

/// Renderer-neutral selection presentation preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionPresentationSettings {
    pub boundary_enabled: bool,
    pub boundary_color: ColorRgb8,
    pub color_change_enabled: bool,
    pub selection_color: ColorRgb8,
    pub hover_color_change_enabled: bool,
    pub hover_color: ColorRgb8,
    /// Compatibility level interpreted through the shared screen-size preset.
    /// Level 2 remains the normal setting.
    #[serde(default = "default_gizmo_size_level")]
    pub gizmo_size_level: u8,
}

impl Default for SelectionPresentationSettings {
    fn default() -> Self {
        Self {
            boundary_enabled: true,
            boundary_color: ColorRgb8::new(0xFA, 0xCC, 0x15),
            color_change_enabled: false,
            selection_color: ColorRgb8::new(0x38, 0xBD, 0xF8),
            hover_color_change_enabled: false,
            hover_color: ColorRgb8::new(0x7D, 0xD3, 0xFC),
            gizmo_size_level: DEFAULT_GIZMO_SIZE_LEVEL,
        }
    }
}

impl SelectionPresentationSettings {
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        if (MIN_GIZMO_SIZE_LEVEL..=MAX_GIZMO_SIZE_LEVEL).contains(&self.gizmo_size_level) {
            Ok(())
        } else {
            Err(ProtocolValidationError::InvalidInput {
                field: "selection.gizmo_size_level",
            })
        }
    }
}

fn default_gizmo_size_level() -> u8 {
    DEFAULT_GIZMO_SIZE_LEVEL
}

/// Vendor-neutral sampling intent. The active provider is authoritative
/// read-only state and is represented separately by [`SamplingProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SamplingPreference {
    pub enabled: bool,
}

/// Renderer-selected sampling provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingProvider {
    #[default]
    None,
    Dlss,
    Fsr,
}

/// Authoritative sampling state. The preference is user intent; the provider
/// is selected by the server and is never supplied by a client command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SamplingReadModel {
    pub preference: SamplingPreference,
    pub provider: SamplingProvider,
}

/// The one aggregate Section Box follows the complete authoritative selection
/// set. Plane transforms and applied clipping are intentionally deferred to
/// B6; the selection read model remains the target-set authority.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SectionBoxReadModel {
    pub enabled: bool,
}

/// Capability flags for settings that require renderer/device integrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ViewerSettingsCapabilities {
    pub ray_traced_supported: bool,
    pub dlss_available: bool,
    pub fsr_available: bool,
}

/// Applied settings exposed to reconnecting clients. This is protocol state,
/// not a claim that every renderer integration has already been implemented.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ViewerSettingsReadModel {
    pub environment: ViewerEnvironmentSettings,
    pub sampling: SamplingReadModel,
    pub selection: SelectionPresentationSettings,
    pub section_box: SectionBoxReadModel,
    /// Presentation admission, not a rendered-frame receipt.
    #[serde(default)]
    pub camera_relative_lighting_admitted: bool,
    pub capabilities: ViewerSettingsCapabilities,
}

/// Minimum, default, and maximum dihedral crease angle (in degrees) for
/// engineering feature-edge extraction.
pub const MIN_FEATURE_EDGE_CREASE_ANGLE_DEG: u8 = 1;
pub const DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG: u8 = 30;
pub const MAX_FEATURE_EDGE_CREASE_ANGLE_DEG: u8 = 179;

/// Per-view frame-budget quality policy. `Fixed` preserves explicit user
/// settings without adaptive downgrades.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPolicy {
    #[default]
    Fixed,
    Adaptive,
}

/// Minimum visual quality floor permitted when [`QualityPolicy::Adaptive`] is
/// active.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityFloor {
    Low,
    #[default]
    Medium,
    High,
}

/// Transport-neutral renderer options shared by commands and future
/// authoritative presentation events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RendererConfiguration {
    pub grid: bool,
    pub shadows: bool,
    pub edges: bool,
    pub render_mode: RenderMode,
    pub preferred_fps: Option<u32>,
    pub feature_edges: bool,
    pub feature_edge_crease_angle_deg: u8,
    pub quality_policy: QualityPolicy,
    pub quality_floor: QualityFloor,
}

impl Default for RendererConfiguration {
    fn default() -> Self {
        Self {
            grid: true,
            shadows: true,
            edges: false,
            render_mode: RenderMode::Shaded,
            preferred_fps: Some(60),
            feature_edges: false,
            feature_edge_crease_angle_deg: DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG,
            quality_policy: QualityPolicy::Fixed,
            quality_floor: QualityFloor::Medium,
        }
    }
}

impl RendererConfiguration {
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        if let Some(fps) = self.preferred_fps
            && !(MIN_FPS..=MAX_FPS).contains(&fps)
        {
            return Err(ProtocolValidationError::InvalidFrameRate { value: fps });
        }
        if !(MIN_FEATURE_EDGE_CREASE_ANGLE_DEG..=MAX_FEATURE_EDGE_CREASE_ANGLE_DEG)
            .contains(&self.feature_edge_crease_angle_deg)
        {
            return Err(ProtocolValidationError::InvalidInput {
                field: "renderer.feature_edge_crease_angle_deg",
            });
        }
        Ok(())
    }
}
