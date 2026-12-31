//! Authoritative renderer presentation systems.
//!
//! Grid synchronization, light policy, wireframe mode, and edge geometry are
//! kept in separate modules so each responsibility stays below the source
//! size gate and can be tested without a monolithic overlay implementation.

use bevy::prelude::*;
use viewport_protocol::{GizmoSizePreset, GroundGridOrigin, QualityPolicy, RendererConfiguration};

use crate::viewport::ViewportFrameSet;
use crate::viewport::navigation::camera::ArcballCamera;
use crate::viewport::navigation::section_box::{
    SectionBoxState, SectionClipDiagnostics, SectionClipProjectionState, draw_section_box,
    register_embedded_shaders, sync_section_box_clipping, sync_section_box_gizmo_target,
    sync_section_box_state,
};
use crate::viewport::navigation::selection::{
    ClickedOverlayPick, CoarseSelectionProxyState, HoverPickStats, HoveredOverlayPick,
    HoveredTarget, SelectedRenderableProjection, SelectionBoundaryFallback,
    SelectionColorOverrideState, draw_coarse_selection_proxy, init_selection_color_material,
    register_selection_projection_observers, sync_coarse_selection_proxy,
    sync_selected_renderable_projection, sync_selection_boundary_fallback,
    sync_selection_color_overrides, sync_skin_selection_color_overrides, update_hover_target,
};
use crate::viewport::rendering::governor::{AdaptiveQualityDirectives, ViewQualityGovernor};
use crate::viewport::rendering::scene::SelectionPresentationPolicy;

mod edge;
mod environment;
mod lighting;
pub(crate) mod material;
pub(crate) mod queues;
mod render_mode;
mod settings;
mod shadows;

pub(crate) use queues::{ViewportCommandInbox, ViewportEventOutbox};
pub(crate) use settings::ViewerSettingsState;

use edge::{EdgeOverlayCache, init_edge_overlay_material, sync_edge_overlays};
pub(super) use environment::{
    sync_background_color, sync_fallback_surface_color, sync_ground_grid_to_scene,
    sync_ground_grid_visibility,
};
pub(crate) use render_mode::{OriginalRenderMaterial, UNIFORM_COLOR, UniformRenderMaterial};
use render_mode::{apply_render_mode, apply_wireframe_toggle, init_uniform_render_material};
use shadows::{
    BaselineShadowCascades, ShadowProjectionState, apply_shadow_toggle,
    capture_original_shadow_settings, sync_adaptive_shadow_map_size,
};

pub(crate) use edge::{EdgeOverlay, EdgeOverlayStats};

/// Neutral presentation-only material override installed by optional product
/// overlays (such as comparison styling) so generic selection, hover, render
/// mode, and clipping systems preserve the active product tint without
/// mutating authored `ProjectedSourceMaterial` or importing product modules.
#[derive(Component, Debug, Clone)]
pub(crate) struct ProductMaterialOverride(pub(crate) Handle<StandardMaterial>);

/// Neutral visual compatibility flags updated by optional product services
/// (e.g. classification color or comparison overlays) so generic presentation
/// and rendering do not import BIM or comparison modules.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PresentationVisualCompatibility {
    pub(crate) block_gpu_instancing: bool,
    pub(crate) block_solari_ray_tracing: bool,
}

/// Neutral ordered presentation overlay phases so optional product overlays
/// (e.g. classification color or historical ghosts/semantic diff) slot into the
/// exact cross-system sequence without reverse imports from generic
/// `viewport::presentation` into product modules.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PresentationOverlaySet {
    /// Environment, light/shadow, and base render-mode systems.
    BaseRenderMode,
    /// Optional product styling overlays applied after base render mode and
    /// before hover/selection/clip/wireframe/edge overlays.
    ProductStyle,
    /// Generic hover, selection color, section-box clipping, wireframe, edge,
    /// and ground-grid visibility overlays.
    SelectionAndOverlays,
    /// Optional post-overlay product systems (e.g. historical ghosts, diff).
    PostOverlay,
}

pub struct OverlaysPlugin;

impl Plugin for OverlaysPlugin {
    fn build(&self, app: &mut App) {
        register_embedded_shaders(app);
        register_selection_projection_observers(app);
        crate::viewport::navigation::section_box::clipping::register_surface_observers(app);
        app.init_resource::<DisplayToggles>()
            .init_resource::<PresentationVisualCompatibility>()
            .init_resource::<SceneExtent>()
            .init_resource::<SceneFramingGeometry>()
            .init_resource::<EdgeOverlayCache>()
            .init_resource::<EdgeOverlayStats>()
            .init_resource::<SelectionColorOverrideState>()
            .init_resource::<SelectionPresentationPolicy>()
            .init_resource::<CoarseSelectionProxyState>()
            .init_resource::<HoveredTarget>()
            .init_resource::<HoveredOverlayPick>()
            .init_resource::<ClickedOverlayPick>()
            .init_resource::<crate::viewport::navigation::interaction::InteractionState>()
            .init_resource::<crate::viewport::navigation::import_reposition::ImportRepositionState>()
            .init_resource::<crate::viewport::navigation::section_box::clipping::InspectionTransparency>()
            .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
            .init_resource::<crate::viewport::navigation::section_box::crop::ViewportCrop>()
            .add_plugins(crate::viewport::navigation::section_box::clipping::caps::SectionCapsPlugin)
            .add_plugins(crate::viewport::navigation::selection::rectangle_visibility::RectangleVisibilityPlugin)
            .add_systems(
                Update,
                sync_gizmo_size
                    .after(crate::viewport::ViewportFrameSet::ApplyCommands)
                    .after(crate::viewport::navigation::camera::ArcballCameraSet::PrepareInput)
                    .before(crate::viewport::navigation::interaction::prepare_interaction),
            )
            .add_systems(
                Update,
                crate::viewport::navigation::interaction::prepare_interaction
                    .after(crate::viewport::ViewportFrameSet::ApplyCommands)
                    .after(crate::viewport::navigation::camera::ArcballCameraSet::PrepareInput)
                    .before(crate::viewport::navigation::camera::ArcballCameraSet::ApplyInput),
            )
            .init_resource::<crate::viewport::navigation::selection::PointClick>()
            .init_resource::<HoverPickStats>()
            .init_resource::<SectionBoxState>()
            .init_resource::<SelectedRenderableProjection>()
            .init_resource::<bevy::pbr::CameraRelativeLighting>()
            .add_plugins(crate::viewport::rendering::occlusion::QualifiedOcclusionPlugin)
            .configure_sets(PostUpdate, crate::viewport::rendering::occlusion::LightingAdmissionSet
                .before(bevy::transform::TransformSystems::Propagate))
            .add_systems(PostUpdate, (
                lighting::sync_camera_relative_lighting,
                sync_shadow_cascade_distance,
            ).chain().in_set(crate::viewport::rendering::occlusion::LightingAdmissionSet))
            .init_resource::<SectionClipProjectionState>()
            .init_resource::<SelectionBoundaryFallback>()
            .init_resource::<SectionClipDiagnostics>()
            .init_resource::<render_mode::RenderModeProjectionState>()
            .init_resource::<ShadowProjectionState>()
            .add_systems(
                Startup,
                (
                    init_edge_overlay_material,
                    init_uniform_render_material,
                    init_selection_color_material,
                )
                    .chain(),
            )
            .add_systems(
                Update,
                (
                    sync_point_instancing_policy,
                    sync_selected_renderable_projection,
                    sync_coarse_selection_proxy,
                    compute_extent,
                    sync_section_box_state,
                    sync_section_box_gizmo_target,
                    crate::viewport::navigation::import_reposition::sync_import_reposition_gizmo,
                    draw_section_box,
                    crate::viewport::navigation::import_reposition::draw_import_reposition_markers,
                    draw_coarse_selection_proxy,
                )
                    .chain()
                    .after(ViewportFrameSet::ApplyCommands)
                    .after(crate::viewport::navigation::camera::ArcballCameraSet::ApplyInput)
                    .before(sync_ground_grid_to_scene)
                    .before(bevy_glacial::prelude::build_grid_meshes),
            )
            .configure_sets(
                Update,
                (
                    PresentationOverlaySet::BaseRenderMode,
                    PresentationOverlaySet::ProductStyle,
                    PresentationOverlaySet::SelectionAndOverlays,
                    PresentationOverlaySet::PostOverlay,
                )
                    .chain()
                    .after(ViewportFrameSet::ApplyCommands)
                    .after(crate::viewport::navigation::camera::ArcballCameraSet::ApplyInput)
                    .after(sync_selected_renderable_projection)
                    .after(sync_section_box_state)
                    .before(bevy_glacial::prelude::build_grid_meshes),
            )
            .add_systems(
                Update,
                (
                    sync_ground_grid_to_scene,
                    shadows::sync_reprojected_shadow_settings,
                    sync_background_color,
                    sync_fallback_surface_color,

                    capture_original_light_levels,
                    capture_original_shadow_settings,
                    apply_shadow_toggle,
                    apply_light_intensity_scale,
                    apply_render_mode,
                    sync_selection_boundary_fallback,
                )
                    .chain()
                    .in_set(PresentationOverlaySet::BaseRenderMode),
            )
            .add_systems(
                Update,
                (
                    sync_selection_color_overrides,
                    sync_skin_selection_color_overrides,
                    apply_wireframe_toggle,
                    sync_edge_overlays,
                    sync_ground_grid_visibility,
                )
                    .chain()
                    .in_set(PresentationOverlaySet::SelectionAndOverlays),
            )
            // Commit the current world-space proof, render layers and surface
            // route before any view consumes visibility. The exclusive owner
            // flushes its deferred commands before returning.
            .add_systems(
                PostUpdate,
                sync_section_box_clipping
                    .after(bevy::asset::AssetEventSystems)
                    .after(bevy::transform::TransformSystems::Propagate)
                    .after(bevy::camera::visibility::VisibilitySystems::CalculateBounds)
                    .before(bevy::camera::visibility::VisibilitySystems::CheckVisibility)
                    .before(bevy::pbr::MaterialSpecializationCheckSystems),
            )
            // Collect solid section caps immediately after clipping classification
            // so picking, published crop status, and render extraction observe one frame.
            .configure_sets(
                PostUpdate,
                crate::viewport::navigation::section_box::clipping::caps::CapCollectionSet
                    .after(sync_section_box_clipping)
                    .before(update_hover_target),
            )
            // Picking and published crop status must observe the committed
            // classification, not the preceding frame's render layers.
            .add_systems(
                PostUpdate,
                (
                    update_hover_target,
                    crate::viewport::navigation::selection::select_point_click,
                    crate::viewport::navigation::interaction::publish_interaction,
                )
                    .chain()
                    .after(sync_section_box_clipping)
                    .after(bevy::camera::visibility::VisibilitySystems::MarkNewlyHiddenEntitiesInvisible),
            );
    }

    fn finish(&self, app: &mut App) {
        crate::viewport::rendering::gpu_limits::install_render_guards(app);
    }
}

pub(crate) fn sync_point_instancing_policy(
    world: &mut World,
    mut last: Local<Option<(u64, u64, bool)>>,
    mut light_queries: Local<
        Option<(
            QueryState<(&'static PointLight, Option<&'static InheritedVisibility>)>,
            QueryState<(&'static SpotLight, Option<&'static InheritedVisibility>)>,
        )>,
    >,
) {
    if !world.contains_resource::<usd_bevy::route::gpu_instancing::UsdGpuInstancing>() {
        return;
    }
    let (point_lights, spot_lights) = light_queries.get_or_insert_with(|| {
        (
            world.query::<(&PointLight, Option<&InheritedVisibility>)>(),
            world.query::<(&SpotLight, Option<&InheritedVisibility>)>(),
        )
    });
    let unsupported_shadow_light = point_lights.iter(world).any(|(light, visible)| {
        light.shadow_maps_enabled && visible.is_none_or(|visible| visible.get())
    }) || spot_lights.iter(world).any(|(light, visible)| {
        light.shadow_maps_enabled && visible.is_none_or(|visible| visible.get())
    });
    let renderer = &world.resource::<DisplayToggles>().renderer;
    let compatible = renderer.render_mode == viewport_protocol::RenderMode::Shaded
        && !renderer.edges
        && !renderer.feature_edges
        && world
            .get_resource::<PresentationVisualCompatibility>()
            .is_none_or(|compat| !compat.block_gpu_instancing)
        && !world
            .resource::<ViewerSettingsState>()
            .section_box_enabled()
        && world
            .get_resource::<crate::viewport::navigation::section_box::crop::ViewportCrop>()
            .is_none_or(|crop| !crop.enabled())
        && world.get_resource::<crate::viewport::navigation::section_box::clipping::InspectionTransparency>()
            .zip(world.get_resource::<crate::viewport::stage::StageInfo>())
            .is_none_or(|(inspection, stage)| inspection.opacity(stage.activation_generation, renderer.render_mode).is_none())
        && !unsupported_shadow_light;
    let selection = world.resource::<crate::viewport::navigation::selection::SelectedTargets>();
    let index = world.resource::<crate::viewport::rendering::scene::SceneAnchorIndex>();
    let revision = (selection.revision(), index.revision(), compatible);
    if *last == Some(revision) {
        return;
    }
    *last = Some(revision);
    let mut points = std::collections::BTreeMap::<_, Vec<_>>::new();
    for anchor in &selection.0.targets {
        if let Some(key) = index.point_presentation_key(anchor) {
            points
                .entry(anchor.prim_path.clone())
                .or_default()
                .push(key);
        }
    }
    for group in points.values_mut() {
        group.sort_unstable();
    }
    usd_bevy::live::sync_point_instancing_presentation(world, compatible, points);
}

/// Configure the same logical size before admission and drawing. The
/// renderer buffer size is not a substitute for the displayed CSS extent.
fn sync_gizmo_size(
    settings: Res<ViewerSettingsState>,
    input: Option<Res<crate::viewport::navigation::input::ViewportNavigationInput>>,
    headless: Query<(), With<crate::viewport::rendering::offscreen::HeadlessInputWindow>>,
    mut gizmo_options: ResMut<bevy_glacial::prelude::GizmoOptions>,
) {
    let preset = GizmoSizePreset::from_level(settings.selection().gizmo_size_level);
    let height = input
        .as_deref()
        .and_then(|input| input.presented_css_height(!headless.is_empty()))
        .unwrap_or(0.0);
    let next = bevy_glacial::gizmo::ScreenGizmoSize {
        target_css_pixels: preset.css_pixels(),
        content_css_height: height,
    };
    if gizmo_options.screen_size != Some(next) {
        gizmo_options.screen_size = Some(next);
    }
    if !gizmo_options.depth_aware {
        gizmo_options.depth_aware = true;
    }
}

pub use usd_bevy::route::light::{
    OriginalIlluminance, OriginalLightIntensity, OriginalShadowEnabled,
};

fn capture_original_light_levels(
    mut cmds: Commands,
    dir: Query<
        (Entity, &DirectionalLight),
        (
            Added<DirectionalLight>,
            Without<OriginalIlluminance>,
            Without<lighting::CameraRelativeKeyLight>,
        ),
    >,
    pt: Query<(Entity, &PointLight), (Added<PointLight>, Without<OriginalLightIntensity>)>,
    sp: Query<(Entity, &SpotLight), (Added<SpotLight>, Without<OriginalLightIntensity>)>,
) {
    for (entity, light) in &dir {
        cmds.entity(entity)
            .insert(OriginalIlluminance(light.illuminance));
    }
    for (entity, light) in &pt {
        cmds.entity(entity)
            .insert(OriginalLightIntensity(light.intensity));
    }
    for (entity, light) in &sp {
        cmds.entity(entity)
            .insert(OriginalLightIntensity(light.intensity));
    }
}

fn apply_light_intensity_scale(
    toggles: Res<DisplayToggles>,
    mut dir: Query<(&mut DirectionalLight, &OriginalIlluminance)>,
    mut pt: Query<(&mut PointLight, &OriginalLightIntensity)>,
    mut sp: Query<(&mut SpotLight, &OriginalLightIntensity)>,
) {
    let scale = toggles.light_intensity_scale;
    for (mut light, authored) in &mut dir {
        let desired = authored.0 * scale;
        if light.illuminance != desired {
            light.illuminance = desired;
        }
    }
    for (mut light, authored) in &mut pt {
        let desired = authored.0 * scale;
        if light.intensity != desired {
            light.intensity = desired;
        }
    }
    for (mut light, authored) in &mut sp {
        let desired = authored.0 * scale;
        if light.intensity != desired {
            light.intensity = desired;
        }
    }
}

#[derive(Resource, Debug, Clone)]
pub struct DisplayToggles {
    pub renderer: RendererConfiguration,
    pub ground_grid_origin: GroundGridOrigin,
    pub show_world_axes: bool,
    pub show_prim_markers: bool,
    pub prim_marker_bias: f32,
    pub show_skeleton: bool,
    pub show_physics: bool,
    pub show_colliders: bool,
    pub light_intensity_scale: f32,
}

impl Default for DisplayToggles {
    fn default() -> Self {
        Self {
            renderer: RendererConfiguration::default(),
            ground_grid_origin: GroundGridOrigin::LoadedScene,
            show_world_axes: false,
            show_prim_markers: false,
            prim_marker_bias: 1.0,
            show_skeleton: false,
            show_physics: false,
            show_colliders: false,
            light_intensity_scale: 1.0,
        }
    }
}

use crate::viewport::rendering::scene::extent::compute_extent;
pub use crate::viewport::rendering::scene::extent::{SceneExtent, SceneFramingGeometry};

#[allow(clippy::too_many_arguments)]
fn sync_shadow_cascade_distance(
    extent: Option<Res<SceneExtent>>,
    toggles: Option<Res<DisplayToggles>>,
    governor: Option<Res<ViewQualityGovernor>>,
    cameras: Query<&ArcballCamera>,
    mut shadow_projection: Option<ResMut<ShadowProjectionState>>,
    mut fallback_projection: Local<ShadowProjectionState>,
    mut shadow_map: Option<ResMut<bevy::light::DirectionalLightShadowMap>>,
    mut spot_lights: Query<&mut SpotLight>,
    mut lights: Query<
        (
            Entity,
            &mut bevy::light::CascadeShadowConfig,
            Option<&BaselineShadowCascades>,
        ),
        With<DirectionalLight>,
    >,
    mut commands: Commands,
) {
    let shadows_enabled = toggles
        .as_deref()
        .is_none_or(|toggles| toggles.renderer.shadows);
    let adaptive_policy = toggles
        .as_deref()
        .is_some_and(|toggles| toggles.renderer.quality_policy == QualityPolicy::Adaptive);
    let directives = if shadows_enabled && adaptive_policy {
        governor.as_deref().map_or_else(
            AdaptiveQualityDirectives::baseline,
            ViewQualityGovernor::directives,
        )
    } else {
        AdaptiveQualityDirectives::baseline()
    };

    let projection = shadow_projection
        .as_deref_mut()
        .unwrap_or(&mut fallback_projection);
    if let Some(shadow_map) = shadow_map.as_deref_mut() {
        sync_adaptive_shadow_map_size(
            projection,
            shadow_map,
            &mut spot_lights,
            directives.shadow_map_size_scale,
        );
    }

    let distance_scale_changed =
        (projection.applied_distance_scale - directives.shadow_distance_scale).abs() > f32::EPSILON;
    projection.applied_distance_scale = directives.shadow_distance_scale;

    let scene_far = cameras.single().ok().and_then(|camera| {
        let extent = extent.as_deref()?;
        let (min, max) = extent.framing_bounds()?;
        if min.cmpgt(max).any() {
            return None;
        }
        let focus_to_center = (min * 0.5 + max * 0.5).distance(camera.focus);
        let radius = (max - min).length() * 0.5;
        let far = (camera.distance + focus_to_center + radius) * 1.1;
        far.is_finite().then(|| far.clamp(150.0, 10_000.0))
    });

    for (entity, mut config, baseline) in &mut lights {
        let baseline = if let Some(baseline) = baseline.copied() {
            baseline
        } else {
            let captured = BaselineShadowCascades::from_config(&config);
            commands.entity(entity).insert(captured);
            captured
        };

        let Some(current_max) = config
            .bounds
            .last()
            .copied()
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        let base_distance = scene_far.unwrap_or(baseline.maximum_distance);
        let target_cascades = baseline
            .num_cascades
            .min(directives.shadow_cascade_cap.max(1))
            .max(1);
        let target_max =
            (base_distance * directives.shadow_distance_scale).max(baseline.minimum_distance + 1.0);
        let target_first = if target_cascades == 1 {
            target_max
        } else {
            let upper = (target_max - 0.5).max(baseline.minimum_distance + 0.5);
            baseline
                .first_cascade_far_bound
                .min(upper)
                .max(baseline.minimum_distance + 0.5)
        };

        let cascades_changed = config.bounds.len() != target_cascades;
        let distance_exceeded = (current_max - target_max).abs() > current_max.max(1.0) * 0.05;
        if (cascades_changed || distance_scale_changed || distance_exceeded)
            && baseline.minimum_distance >= 0.0
            && baseline.minimum_distance < target_max
            && (0.0..1.0).contains(&baseline.overlap_proportion)
            && (target_cascades == 1
                || (baseline.minimum_distance < target_first && target_first < target_max))
        {
            *config = bevy::light::CascadeShadowConfigBuilder {
                num_cascades: target_cascades,
                first_cascade_far_bound: target_first,
                minimum_distance: baseline.minimum_distance,
                overlap_proportion: baseline.overlap_proportion,
                maximum_distance: target_max,
            }
            .into();
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/tests.rs"]
mod tests;
