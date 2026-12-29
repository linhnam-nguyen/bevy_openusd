use serde::{Deserialize, Serialize};

use super::super::comparison::ComparisonPresentationReadModel;
use super::super::editor::EditorStateReadModel;
use super::super::hierarchy::HierarchySource;
use super::camera::CameraOrientationReadModel;
use super::identity::{CameraSource, GroundGridOrigin};
use super::scene::{CurveTuning, SceneReadModel, StageReadModel};
use super::selection::SelectionReadModel;
use super::settings::{RendererConfiguration, ViewerSettingsReadModel};
use crate::PROTOCOL_VERSION;

/// Evaluator availability for the current stage's timeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimelinePlaybackReadiness {
    /// Legacy snapshots omit evaluator state.
    #[default]
    Unreported,
    Preparing,
    NoPlayableAnimation,
    /// A generation-local, read-only cache evaluator owns the visible pose.
    CachedReady,
    CanonicalReady,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineReadModel {
    pub seconds: f64,
    pub playing: bool,
    pub start_time_code: f64,
    pub end_time_code: f64,
    pub time_codes_per_second: f64,
    #[serde(default)]
    pub playback_readiness: TimelinePlaybackReadiness,
}

impl TimelineReadModel {
    /// Whether the current timeline can accept play and seek commands.
    pub fn can_play(&self, stage_loaded: bool) -> bool {
        let duration = (self.end_time_code - self.start_time_code) / self.time_codes_per_second;
        self.time_codes_per_second > 0.0
            && duration.is_finite()
            && duration > 0.0
            && (self.playback_readiness == TimelinePlaybackReadiness::CachedReady
                || (stage_loaded
                    && matches!(
                        self.playback_readiness,
                        TimelinePlaybackReadiness::CanonicalReady
                            | TimelinePlaybackReadiness::Unreported
                    )))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresentationReadModel {
    #[serde(default)]
    pub renderer: RendererConfiguration,
    pub ground_grid: bool,
    #[serde(default)]
    pub ground_grid_origin: GroundGridOrigin,
    pub world_axes: bool,
    pub prim_markers: bool,
    pub prim_marker_bias: f32,
    pub skeleton: bool,
    pub physics: bool,
    pub colliders: bool,
    pub wireframe: bool,
    pub light_intensity_scale: f32,
    pub curve_tuning: CurveTuning,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewportReadModel {
    pub protocol_version: u16,
    pub stage: StageReadModel,
    pub scene: SceneReadModel,
    pub selection: SelectionReadModel,
    #[serde(default)]
    pub selection_revision: u64,
    #[serde(default)]
    pub hierarchy_source: HierarchySource,
    #[serde(default)]
    pub hierarchy_revision: u64,
    #[serde(default)]
    pub viewer_settings: ViewerSettingsReadModel,
    pub camera_source: CameraSource,
    pub camera_orientation: CameraOrientationReadModel,
    pub timeline: TimelineReadModel,
    pub presentation: PresentationReadModel,
    pub physics_running: bool,
    #[serde(default)]
    pub editor_state: EditorStateReadModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_presentation: Option<ComparisonPresentationReadModel>,
}

impl ViewportReadModel {
    /// Creates the honest pre-stage snapshot used while the render server is
    /// connected but the USD stage has not completed loading yet.
    pub fn unloaded(display_name: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            stage: StageReadModel {
                activation_generation: 0,
                display_name: display_name.into(),
                loaded: false,
                initial_gpu_projection: None,
            },
            scene: SceneReadModel::default(),
            selection: SelectionReadModel::default(),
            selection_revision: 0,
            hierarchy_source: HierarchySource::Prim,
            hierarchy_revision: 0,
            viewer_settings: ViewerSettingsReadModel::default(),
            camera_source: CameraSource::Arcball,
            camera_orientation: CameraOrientationReadModel::default(),
            timeline: TimelineReadModel {
                seconds: 0.0,
                playing: false,
                start_time_code: 0.0,
                end_time_code: 0.0,
                time_codes_per_second: 24.0,
                playback_readiness: TimelinePlaybackReadiness::Preparing,
            },
            presentation: PresentationReadModel {
                renderer: RendererConfiguration::default(),
                ground_grid: false,
                ground_grid_origin: GroundGridOrigin::LoadedScene,
                world_axes: false,
                prim_markers: false,
                prim_marker_bias: 1.0,
                skeleton: false,
                physics: false,
                colliders: false,
                wireframe: false,
                light_intensity_scale: 1.0,
                curve_tuning: CurveTuning {
                    default_radius: 0.02,
                    ring_segments: 6,
                    point_scale: 1.0,
                },
            },
            physics_running: false,
            editor_state: EditorStateReadModel::default(),
            comparison_presentation: None,
        }
    }
}
