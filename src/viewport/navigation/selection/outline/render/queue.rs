//! Prepare the strict, unbatched mask draw phase and report incomplete coverage.

use std::any::TypeId;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use bevy::ecs::entity::EntityHash;
use bevy::ecs::query::ROQueryItem;
use bevy::ecs::system::SystemParamItem;
use bevy::pbr::{
    DrawMaterial, MeshInputUniform, MeshUniform, PreparedMaterial, RenderMaterialInstances,
    RenderMeshInstances, SpecializedMaterialPipelineCache, get_mesh_instance_world_from_local,
};
use bevy::prelude::*;
use bevy::render::batching::gpu_preprocessing::BatchedInstanceBuffers;
use bevy::render::camera::ExtractedCamera;
use bevy::render::erased_render_asset::ErasedRenderAssets;
use bevy::render::mesh::RenderMesh;
use bevy::render::render_asset::RenderAssets;
use bevy::render::render_phase::{
    CachedRenderPipelinePhaseItem, DrawFunctionId, DrawFunctions, PhaseItem, PhaseItemExtraIndex,
    RenderCommand, RenderCommandResult, SortedPhaseItem, TrackedRenderPass, ViewSortedRenderPhases,
};
use bevy::render::render_resource::{
    CachedRenderPipelineId, ColorTargetState, ColorWrites, CompareFunction, DepthBiasState,
    PipelineCache, TextureFormat,
};
use bevy::render::sync_world::MainEntity;
use bevy::render::view::{ExtractedView, RenderVisibleEntities, RetainedViewEntity};
use indexmap::IndexMap;
use usd_bevy::ExtendedSkinMaterial;

use super::depth::{self, DepthContributor, DepthMode, WorldBounds};
use super::{ExtractedSelectionOutline, GroupMask, MASK_FORMAT, MASK_SHADER, QueuedView};
use crate::viewport::navigation::section_box::SectionClipMaterial;

// Only the geometry-qualified coplanar route can use this rounding allowance.
const COPLANAR_DEPTH_BIAS: i32 = 32;
const MAX_DEPTH_COMPARISONS_PER_VIEW: usize = 2_000_000;

pub(super) struct SelectionMaskItem {
    entity: MainEntity,
    pub(super) groups: GroupMask,
    pub(super) pipeline: CachedRenderPipelineId,
    draw: DrawFunctionId,
    batch_range: Range<u32>,
    extra_index: PhaseItemExtraIndex,
    indexed: bool,
}

impl PhaseItem for SelectionMaskItem {
    // A group pass must never draw another group's automatic batch. Prepared
    // single-item ranges may be reused across multiple explicit group passes.
    const AUTOMATIC_BATCHING: bool = false;

    fn entity(&self) -> Entity {
        Entity::PLACEHOLDER
    }
    fn main_entity(&self) -> MainEntity {
        self.entity
    }
    fn draw_function(&self) -> DrawFunctionId {
        self.draw
    }
    fn batch_range(&self) -> &Range<u32> {
        &self.batch_range
    }
    fn batch_range_mut(&mut self) -> &mut Range<u32> {
        &mut self.batch_range
    }
    fn extra_index(&self) -> PhaseItemExtraIndex {
        self.extra_index.clone()
    }
    fn batch_range_and_extra_index_mut(&mut self) -> (&mut Range<u32>, &mut PhaseItemExtraIndex) {
        (&mut self.batch_range, &mut self.extra_index)
    }
}

impl CachedRenderPipelinePhaseItem for SelectionMaskItem {
    fn cached_pipeline(&self) -> CachedRenderPipelineId {
        self.pipeline
    }
}

impl SortedPhaseItem for SelectionMaskItem {
    type SortKey = (GroupMask, CachedRenderPipelineId);
    fn sort_key(&self) -> Self::SortKey {
        (self.groups, self.pipeline)
    }
    fn recalculate_sort_keys(
        _: &mut IndexMap<(Entity, MainEntity), Self, EntityHash>,
        _: &ExtractedView,
    ) {
    }
    fn indexed(&self) -> bool {
        self.indexed
    }
}

/// The stock phase treats RenderCommandResult::Skip as successful. That is
/// unsuitable for a mask that must contain every required group member.
pub(super) struct StrictMaskDraw;

impl RenderCommand<SelectionMaskItem> for StrictMaskDraw {
    type Param = <DrawMaterial as RenderCommand<SelectionMaskItem>>::Param;
    type ViewQuery = <DrawMaterial as RenderCommand<SelectionMaskItem>>::ViewQuery;
    type ItemQuery = <DrawMaterial as RenderCommand<SelectionMaskItem>>::ItemQuery;

    fn render<'w>(
        item: &SelectionMaskItem,
        view: ROQueryItem<'w, '_, Self::ViewQuery>,
        entity: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        param: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        match <DrawMaterial as RenderCommand<SelectionMaskItem>>::render(
            item, view, entity, param, pass,
        ) {
            RenderCommandResult::Skip => {
                RenderCommandResult::Failure("required outline draw skipped")
            }
            result => result,
        }
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct SceneMeshPipelines<'w> {
    material_pipelines: Res<'w, SpecializedMaterialPipelineCache>,
    material_instances: Res<'w, RenderMaterialInstances>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    mesh_instances: Res<'w, RenderMeshInstances>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    cache: Res<'w, PipelineCache>,
    instance_buffers: Option<Res<'w, BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>>,
}

pub(super) fn queue_mask_meshes(
    mut phases: ResMut<ViewSortedRenderPhases<SelectionMaskItem>>,
    mut outline: ResMut<ExtractedSelectionOutline>,
    views: Query<(Entity, &ExtractedView, &RenderVisibleEntities, &Msaa), With<ExtractedCamera>>,
    draws: Res<DrawFunctions<SelectionMaskItem>>,
    scene: SceneMeshPipelines,
    mut pipelines: Local<
        HashMap<(CachedRenderPipelineId, bool, DepthMode), Option<CachedRenderPipelineId>>,
    >,
) {
    let mut live_views = HashSet::new();
    let mut queued = HashMap::new();
    let draw = draws.read().get_id::<StrictMaskDraw>();
    for (view_entity, view, visible, msaa) in &views {
        let retained = view.retained_view_entity;
        let Some(expected) = outline.expected_visible.get(&retained.main_entity) else {
            continue;
        };
        let Some(request) = outline.request.as_ref() else {
            continue;
        };
        let mut coverage = QueuedView {
            failed: outline.invalid,
            render_entity: Some(view_entity),
            ..default()
        };
        phases.prepare_for_new_frame(retained);
        live_views.insert(retained);
        let Some(phase) = phases.get_mut(&retained) else {
            continue;
        };
        let (Some(visible), Some(draw)) = (visible.get::<Mesh3d>(), draw) else {
            coverage.failed = request.all();
            queued.insert(retained, coverage);
            continue;
        };
        if !matches!(msaa.samples(), 1 | 4) {
            coverage.failed = request.all();
            queued.insert(retained, coverage);
            continue;
        }
        let visible_count = visible.entities_gpu_culling.len() + visible.entities_cpu_culling.len();
        let visible_members = visible
            .iter_visible()
            .filter(|(_, entity)| outline.members.contains_key(*entity))
            .count();
        // An over-budget view is unavailable as a whole; do not make group
        // admission depend on HashMap traversal order.
        if visible_count
            .saturating_mul(visible_members)
            .saturating_mul(3)
            > MAX_DEPTH_COMPARISONS_PER_VIEW
        {
            coverage.failed = request.all();
            queued.insert(retained, coverage);
            continue;
        }
        let contributors: Vec<_> = if visible_members == 0 {
            Vec::new()
        } else {
            visible
                .iter_visible()
                .map(|(_, &entity)| DepthContributor {
                    entity,
                    groups: outline.members.get(&entity).copied().unwrap_or(0),
                    bounds: contributor_bounds(&scene, &outline, entity),
                })
                .collect()
        };
        for (&entity, &groups) in &outline.members {
            let visible_in_render = visible.entities_gpu_culling.contains_key(&entity)
                || visible
                    .entities_cpu_culling
                    .binary_search_by_key(&entity, |(_, main)| *main)
                    .is_ok();
            if !visible_in_render && !expected.contains(&entity) {
                continue; // intentional visibility exclusion, not failed preparation
            }
            coverage.require(groups);
            if !visible_in_render {
                coverage.failed |= groups;
                continue;
            }
            let (mode, unavailable) = depth::qualify(
                view,
                &contributors,
                entity,
                groups,
                outline.bias_views.contains(&retained.main_entity),
            );
            coverage.failed |= unavailable;
            let groups = groups & !unavailable;
            if groups == 0 {
                continue;
            }
            if mode == DepthMode::Coplanar {
                coverage.biased |= groups;
            }
            match prepare_mask_item(
                &scene,
                &mut pipelines,
                retained,
                entity,
                groups,
                draw,
                msaa.samples(),
                mode,
            ) {
                Ok(item) => phase.add_transient(item),
                Err(reason) => {
                    trace!(
                        ?entity,
                        groups,
                        ?reason,
                        "required group mask item unavailable"
                    );
                    coverage.failed |= groups;
                }
            }
        }
        queued.insert(retained, coverage);
    }
    phases.retain(|view, _| live_views.contains(view));
    outline.queued = queued;
}

fn contributor_bounds(
    scene: &SceneMeshPipelines,
    outline: &ExtractedSelectionOutline,
    entity: MainEntity,
) -> Option<WorldBounds> {
    let (asset, local) = outline.depth_bounds.get(&entity)?;
    let instance = scene.mesh_instances.render_mesh_queue_data(entity)?;
    if instance.mesh_asset_id() != *asset || scene.meshes.get(*asset)?.has_morph_targets() {
        return None;
    }
    // Do not assume arbitrary vertex shaders preserve position extents.
    let material = scene.material_instances.instances.get(&entity)?;
    let material_type = material.asset_id.type_id();
    if material_type != TypeId::of::<StandardMaterial>()
        && material_type != TypeId::of::<SectionClipMaterial>()
    {
        return None;
    }
    // The Bevy accessor returns identity for missing data; reject that case.
    match &*scene.mesh_instances {
        RenderMeshInstances::CpuBuilding(instances) => {
            instances.get(&entity)?;
        }
        RenderMeshInstances::GpuBuilding(_) => {
            scene
                .instance_buffers
                .as_deref()?
                .current_input_buffer
                .get(instance.current_uniform_index.0)?;
        }
    }
    let transform = get_mesh_instance_world_from_local(
        entity,
        instance.current_uniform_index,
        &scene.mesh_instances,
        scene.instance_buffers.as_deref(),
    );
    local.world(transform)
}

#[derive(Debug)]
enum MaskUnavailable {
    MaterialInstance,
    MaterialPending,
    MaterialUnsupported,
    SourcePipeline,
    PipelinePending,
    SampleMismatch,
    MeshInstance,
    MeshPending,
    PipelineUnsupported,
}

fn prepare_mask_item(
    scene: &SceneMeshPipelines,
    pipelines: &mut HashMap<
        (CachedRenderPipelineId, bool, DepthMode),
        Option<CachedRenderPipelineId>,
    >,
    view: RetainedViewEntity,
    entity: MainEntity,
    groups: GroupMask,
    draw: DrawFunctionId,
    samples: u32,
    mode: DepthMode,
) -> Result<SelectionMaskItem, MaskUnavailable> {
    let instance = scene
        .material_instances
        .instances
        .get(&entity)
        .ok_or(MaskUnavailable::MaterialInstance)?;
    let material = scene
        .materials
        .get(instance.asset_id)
        .ok_or(MaskUnavailable::MaterialPending)?;
    let material_type = instance.asset_id.type_id();
    let clipped = material_type == TypeId::of::<SectionClipMaterial>();
    if !(clipped
        || material_type == TypeId::of::<StandardMaterial>()
        || material_type == TypeId::of::<ExtendedSkinMaterial>())
        || !super::super::fallback::writes_scene_depth(material.properties.alpha_mode)
        || material.properties.reads_view_transmission_texture
    {
        return Err(MaskUnavailable::MaterialUnsupported);
    }
    let base = *scene
        .material_pipelines
        .get(&view)
        .and_then(|pipelines| pipelines.get(&entity))
        .ok_or(MaskUnavailable::SourcePipeline)?;
    scene
        .cache
        .get_render_pipeline(base)
        .ok_or(MaskUnavailable::PipelinePending)?;
    let descriptor = scene.cache.get_render_pipeline_descriptor(base);
    if descriptor.multisample.count != samples {
        return Err(MaskUnavailable::SampleMismatch);
    }
    let mesh_instance = scene
        .mesh_instances
        .render_mesh_queue_data(entity)
        .ok_or(MaskUnavailable::MeshInstance)?;
    let mesh = scene
        .meshes
        .get(mesh_instance.mesh_asset_id())
        .ok_or(MaskUnavailable::MeshPending)?;
    let pipeline = (*pipelines
        .entry((base, clipped, mode))
        .or_insert_with(|| mask_pipeline(&scene.cache, base, clipped, mode)))
    .ok_or(MaskUnavailable::PipelineUnsupported)?;
    Ok(SelectionMaskItem {
        entity,
        groups,
        pipeline,
        draw,
        // Batching/preparation must fill this range. Empty means unavailable.
        batch_range: 0..0,
        extra_index: PhaseItemExtraIndex::None,
        indexed: mesh.indexed(),
    })
}

fn mask_pipeline(
    cache: &PipelineCache,
    base: CachedRenderPipelineId,
    clipped: bool,
    mode: DepthMode,
) -> Option<CachedRenderPipelineId> {
    let mut descriptor = cache.get_render_pipeline_descriptor(base).clone();
    if !descriptor.primitive.topology.is_triangles() {
        return None;
    }
    descriptor.label = Some("selection_outline_mask".into());
    let fragment = descriptor.fragment.as_mut()?;
    fragment.shader = MASK_SHADER;
    fragment.entry_point = Some("fragment".into());
    if clipped {
        fragment.shader_defs.push("SECTION_CLIP".into());
    }
    fragment.targets = vec![Some(ColorTargetState {
        format: MASK_FORMAT,
        blend: None,
        write_mask: ColorWrites::ALL,
    })];
    let depth = descriptor.depth_stencil.as_mut()?;
    if depth.format != TextureFormat::Depth32Float {
        return None;
    }
    depth.depth_write_enabled = Some(false);
    (depth.depth_compare, depth.bias) = match mode {
        DepthMode::Exact => (Some(CompareFunction::Equal), DepthBiasState::default()),
        DepthMode::Coplanar => (
            Some(CompareFunction::GreaterEqual),
            DepthBiasState {
                constant: COPLANAR_DEPTH_BIAS,
                ..default()
            },
        ),
    };
    Some(cache.queue_render_pipeline(descriptor))
}
