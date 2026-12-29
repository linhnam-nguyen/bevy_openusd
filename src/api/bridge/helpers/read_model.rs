use crate::animation::UsdStageTime;
use crate::viewport::navigation::camera::CameraMount;
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::stage::{LoaderTuning, StageInfo};
use viewport_protocol::{
    CameraOrientationReadModel, CameraSource, ComparisonPresentationReadModel,
    CurveTuning as ProtocolCurveTuning, EditorStateReadModel, HierarchySource, PROTOCOL_VERSION,
    PresentationReadModel, RenderMode, SelectionReadModel, StageReadModel, ViewerSettingsReadModel,
    ViewportReadModel,
};

#[allow(clippy::too_many_arguments)]
pub(in crate::api::bridge) fn build_read_model(
    stage_info: &StageInfo,
    stage_loaded: bool,
    selection: &SelectionReadModel,
    selection_revision: u64,
    settings: &ViewerSettingsReadModel,
    scene_index: &SceneAnchorIndex,
    current_projection: Option<&CurrentHierarchyProjection>,
    camera_mount: &CameraMount,
    camera_orientation: &CameraOrientationReadModel,
    clock: &UsdStageTime,
    toggles: &DisplayToggles,
    tuning: &LoaderTuning,
    physics_running: bool,
    editor_state: &EditorStateReadModel,
    comparison_presentation: Option<ComparisonPresentationReadModel>,
) -> ViewportReadModel {
    let scene = current_projection
        .filter(|projection| {
            projection.source() == HierarchySource::Prim
                && (projection.revision() > 0 || !scene_index.has_published_nodes())
        })
        .and_then(CurrentHierarchyProjection::prim_roots_read_model)
        .unwrap_or_else(|| scene_index.roots_read_model());
    let hierarchy_source =
        current_projection.map_or(HierarchySource::Prim, CurrentHierarchyProjection::source);
    let hierarchy_revision = current_projection.map_or(0, CurrentHierarchyProjection::revision);
    ViewportReadModel {
        protocol_version: PROTOCOL_VERSION,
        stage: StageReadModel {
            activation_generation: stage_info.activation_generation,
            display_name: stage_info.path.clone(),
            loaded: stage_loaded,
            initial_gpu_projection: stage_info.initial_gpu_projection.clone(),
        },
        scene,
        selection: selection.clone(),
        selection_revision,
        hierarchy_source,
        hierarchy_revision,
        viewer_settings: settings.clone(),
        camera_source: match camera_mount {
            CameraMount::Arcball => CameraSource::Arcball,
            CameraMount::Mounted { prim_path } => CameraSource::Authored {
                prim_path: prim_path.clone(),
            },
        },
        camera_orientation: *camera_orientation,
        timeline: clock.read_model(),
        presentation: presentation_read_model(toggles, tuning),
        physics_running,
        editor_state: editor_state.clone(),
        comparison_presentation,
    }
}

pub(in crate::api::bridge) fn presentation_read_model(
    toggles: &DisplayToggles,
    tuning: &LoaderTuning,
) -> PresentationReadModel {
    PresentationReadModel {
        renderer: toggles.renderer,
        ground_grid: toggles.renderer.grid,
        ground_grid_origin: toggles.ground_grid_origin,
        world_axes: toggles.show_world_axes,
        prim_markers: toggles.show_prim_markers,
        prim_marker_bias: toggles.prim_marker_bias,
        skeleton: toggles.show_skeleton,
        physics: toggles.show_physics,
        colliders: toggles.show_colliders,
        wireframe: toggles.renderer.render_mode == RenderMode::Wireframe,
        light_intensity_scale: toggles.light_intensity_scale,
        curve_tuning: ProtocolCurveTuning {
            default_radius: tuning.curves.default_radius,
            ring_segments: tuning.curves.ring_segments,
            point_scale: tuning.curves.point_scale,
        },
    }
}
