//! Draws complete per-group coverage using the existing scene vertex/material pipelines.

use std::any::TypeId;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use bevy::asset::{load_internal_asset, uuid_handle};
use bevy::camera::visibility::{InheritedVisibility, NoCpuCulling, VisibleEntities};
use bevy::camera::{Camera3dDepthLoadOp, MainPassResolutionOverride, RenderTarget};
use bevy::core_pipeline::core_3d::{main_opaque_pass_3d, main_transparent_pass_3d};
use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass};
use bevy::core_pipeline::{Core3d, Core3dSystems};
use bevy::mesh::MeshTag;
use bevy::mesh::skinning::SkinnedMesh;
use bevy::pbr::MeshPipeline;
use bevy::prelude::*;
use bevy::render::render_phase::{
    AddRenderCommand, DrawFunctions, SortedRenderPhasePlugin, sort_phase_system,
};
use bevy::render::render_resource::TextureFormat;
use bevy::render::sync_world::{MainEntity, MainEntityHashMap};
use bevy::render::view::RetainedViewEntity;
use bevy::render::{Extract, ExtractSchedule, Render, RenderApp, RenderDebugFlags, RenderSystems};
use bevy::shader::Shader;
use bevy::window::PrimaryWindow;

use super::coverage::{
    CoverageRequest, CoverageView, GroupMask, MAX_GROUPS, SelectionOutlineCoverage, group_bit,
};
use super::{
    SelectedRenderableProjection, SelectedTargets, SelectionBoundaryFallback, SelectionOutline,
    SelectionOutlineState, color_from_rgb8,
};
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::scene::SceneAnchorIndex;

mod composite;
mod depth;
mod pass;
mod queue;
use pass::{publish_coverage, render_outline};
use queue::{SelectionMaskItem, StrictMaskDraw, queue_mask_meshes};

const MASK_SHADER: Handle<Shader> = uuid_handle!("fb9328bb-4633-4f90-b4c7-8fd28c7567d8");
const MASK_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
const MAX_DEPTH_VERTICES_PER_FRAME: usize = 4_000_000;

/// Core3d system set for selection-outline mask and composite passes.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SelectionOutlineRenderSet;

pub(crate) struct SelectionOutlinePlugin;

impl Plugin for SelectionOutlinePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SelectionOutlineCoverage>();
        if app.get_sub_app(RenderApp).is_none() {
            return;
        }
        load_internal_asset!(
            app,
            MASK_SHADER,
            "../../../../../assets/shaders/selection_outline_mask.wesl",
            Shader::from_wesl
        );
        app.add_plugins((
            SortedRenderPhasePlugin::<SelectionMaskItem, MeshPipeline>::new(
                RenderDebugFlags::default(),
            ),
            composite::SelectionCompositePlugin,
        ));
        let render = app.sub_app_mut(RenderApp);
        render
            .init_resource::<ExtractedSelectionOutline>()
            .init_resource::<DrawFunctions<SelectionMaskItem>>()
            .add_render_command::<SelectionMaskItem, StrictMaskDraw>()
            .add_systems(ExtractSchedule, extract_outline)
            .add_systems(
                Render,
                (
                    queue_mask_meshes.in_set(RenderSystems::QueueMeshes),
                    sort_phase_system::<SelectionMaskItem>.in_set(RenderSystems::PhaseSort),
                    publish_coverage.in_set(RenderSystems::Cleanup),
                ),
            )
            .add_systems(
                Core3d,
                render_outline
                    .in_set(SelectionOutlineRenderSet)
                    .after(main_opaque_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
    }
}

#[derive(Default)]
struct QueuedView {
    render_entity: Option<Entity>,
    failed: GroupMask,
    biased: GroupMask,
    expected: [usize; MAX_GROUPS],
}

impl QueuedView {
    fn require(&mut self, groups: GroupMask) {
        for (slot, count) in self.expected.iter_mut().enumerate() {
            if groups & group_bit(slot) != 0 {
                *count += 1;
            }
        }
    }
}

#[derive(Resource, Default)]
struct ExtractedSelectionOutline {
    frame: u64,
    request: Option<CoverageRequest>,
    mailbox: Option<SelectionOutlineCoverage>,
    accepted: GroupMask,
    invalid: GroupMask,
    members: MainEntityHashMap<GroupMask>,
    depth_bounds: MainEntityHashMap<(AssetId<Mesh>, depth::LocalBounds)>,
    bias_views: HashSet<MainEntity>,
    expected_visible: MainEntityHashMap<HashSet<MainEntity>>,
    camera_scale: MainEntityHashMap<f32>,
    color: LinearRgba,
    queued: HashMap<RetainedViewEntity, QueuedView>,
    completed: Mutex<MainEntityHashMap<GroupMask>>,
}

fn extract_outline(
    mut outline: ResMut<ExtractedSelectionOutline>,
    settings: Extract<Res<ViewerSettingsState>>,
    selection: Extract<Res<SelectedTargets>>,
    scene: Extract<Res<SceneAnchorIndex>>,
    state: Extract<Res<SelectionOutlineState>>,
    fallback: Extract<Option<Res<SelectionBoundaryFallback>>>,
    mailbox: Extract<Res<SelectionOutlineCoverage>>,
    projection: Extract<Res<SelectedRenderableProjection>>,
    entities: Extract<
        Query<
            (
                Option<&SelectionOutline>,
                Option<&MeshTag>,
                Has<NoCpuCulling>,
                Option<&InheritedVisibility>,
            ),
            With<Mesh3d>,
        >,
    >,
    mesh_assets: Extract<Res<Assets<Mesh>>>,
    depth_meshes: Extract<Query<(Entity, &Mesh3d), Without<SkinnedMesh>>>,
    gpu_depth_meshes: Extract<
        Query<(Entity, &InheritedVisibility), (With<Mesh3d>, With<NoCpuCulling>)>,
    >,
    mut asset_bounds: Local<HashMap<AssetId<Mesh>, depth::LocalBounds>>,
    cameras: Extract<
        Query<
            (
                Entity,
                &Camera,
                &RenderTarget,
                Option<&Msaa>,
                Option<&MainPassResolutionOverride>,
                &VisibleEntities,
                &Camera3d,
                Has<DepthPrepass>,
                Has<DeferredPrepass>,
            ),
            With<Camera3d>,
        >,
    >,
    primary_window: Extract<Query<Entity, With<PrimaryWindow>>>,
) {
    outline.frame = outline.frame.wrapping_add(1);
    outline.request = None;
    outline.mailbox = Some(SelectionOutlineCoverage::clone(&mailbox));
    outline.accepted = 0;
    outline.invalid = 0;
    outline.members.clear();
    outline.depth_bounds.clear();
    outline.bias_views.clear();
    outline.expected_visible.clear();
    outline.camera_scale.clear();
    outline.queued.clear();
    outline.completed = Mutex::new(MainEntityHashMap::default());
    // Drop cached extents on any tracked asset change, including frames where
    // no selection needs bounds. Current render instance transforms are never cached.
    if mesh_assets.is_changed() {
        asset_bounds.clear();
    }
    let style = settings.selection();
    let Some(fallback) = fallback.as_deref() else {
        return;
    };
    let Some(request) = fallback.coverage.request.as_ref() else {
        return;
    };
    if !style.boundary_enabled {
        return;
    }
    outline.request = Some(request.clone());
    let scene_revision = (scene.revision(), scene.resident_binding_revision());
    if request.key.selection != selection.revision()
        || request.key.projection != projection.generation()
        || request.key.scene != scene_revision
        || request.key.normal_color != style.color_change_enabled
    {
        return;
    }
    outline.accepted = fallback.coverage.accepted;
    outline.color = color_from_rgb8(style.boundary_color).into();
    // Never consider a partially traversed or partially tagged group complete.
    if !projection.outline_memberships_ready(request.key.selection, scene_revision)
        || state.is_pending()
        || state.observed_key.as_ref().is_none_or(|key| {
            key.selection_revision != request.key.selection
                || key.projection_generation != request.key.projection
                || !key.boundary_enabled
                || key.coarse
        })
    {
        outline.invalid = request.all();
        return;
    }
    let mut gpu_candidates = HashSet::new();
    for &entity in projection.renderables() {
        let bits = projection
            .outline_groups(entity)
            .fold(0, |bits, anchor| bits | request.bit_for(anchor));
        if bits == 0 {
            continue;
        }
        let Ok((owner, tag, gpu_culling, inherited)) = entities.get(entity) else {
            outline.invalid |= bits;
            continue;
        };
        let mut current = state.mesh_groups(&projection, entity).collect::<Vec<_>>();
        current.sort_unstable();
        let valid = owner.zip(tag).is_some_and(|(owner, tag)| {
            owner.id == tag.value
                && state.applied_entities.get(&entity).is_some_and(|applied| {
                    applied.as_ref() == current.as_slice()
                        && state
                            .memberships
                            .get(applied.as_ref())
                            .is_some_and(|membership| membership.id == owner.id)
                })
        });
        if !valid {
            // Includes exhausted membership allocation or lost tag ownership.
            outline.invalid |= bits;
            continue;
        }
        let main = MainEntity::from(entity);
        outline.members.insert(main, bits);
        if gpu_culling && inherited.is_some_and(|visibility| visibility.get()) {
            gpu_candidates.insert(main);
        }
    }
    let mut depth_entities = HashSet::new();
    let primary_window = primary_window.single().ok();
    for (entity, camera, target, msaa, resolution, visible, camera3d, prepass, deferred) in &cameras
    {
        if !camera.is_active
            || !request.key.views.contains(&CoverageView::from_camera(
                entity,
                camera,
                target.normalize(primary_window),
                msaa,
                resolution,
            ))
        {
            continue;
        }
        if request.key.views.len() == 1
            && !prepass
            && !deferred
            && matches!(camera3d.depth_load_op, Camera3dDepthLoadOp::Clear(value) if value == 0.0)
        {
            outline.bias_views.insert(entity.into());
        }
        let mut required = gpu_candidates.clone();
        let visible_meshes = visible.get(TypeId::of::<Mesh3d>());
        for &mesh in visible_meshes {
            let main = MainEntity::from(mesh);
            if outline.members.contains_key(&main) {
                required.insert(main);
            }
        }
        if !required.is_empty() {
            depth_entities.extend(visible_meshes.iter().copied());
        }
        outline.expected_visible.insert(entity.into(), required);
        outline
            .camera_scale
            .insert(entity.into(), camera.target_scaling_factor().unwrap_or(1.0));
    }
    if !outline
        .expected_visible
        .values()
        .any(|required| !required.is_empty())
    {
        return;
    }
    // GPU-only culling does not appear in the main-world camera's CPU list.
    // All inherited-visible instances are potential contributors until queueing.
    depth_entities.extend(
        gpu_depth_meshes
            .iter()
            .filter_map(|(entity, visibility)| visibility.get().then_some(entity)),
    );
    let mut vertex_budget = MAX_DEPTH_VERTICES_PER_FRAME;
    let static_meshes = depth_meshes
        .iter_many(depth_entities)
        .filter_map(Result::ok);
    for (entity, mesh) in static_meshes {
        let asset = mesh.0.id();
        let bounds = match asset_bounds.entry(asset) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let Some(bounds) = mesh_assets
                    .get(asset)
                    .and_then(|mesh| depth::LocalBounds::from_mesh(mesh, &mut vertex_budget))
                else {
                    continue;
                };
                *entry.insert(bounds)
            }
        };
        outline.depth_bounds.insert(entity.into(), (asset, bounds));
    }
}
