//! Directional shadow-view visibility, independent of camera compaction.

use super::{
    BindGroup, BindGroupEntries, Buffer, BufferDescriptor, BufferUsages, ComputePassDescriptor,
    CullView, DownlevelFlags, ExtractedDraw, ExtractedView, GpuChunk, GpuChunks, GpuDraw, HashMap,
    HashSet, InstanceChunk, InstancingBindResources, InstancingPipeline, MainEntity, MeshAllocator,
    PipelineCache, QueuedShadows, ROQueryItem, Read, RenderAssets, RenderCommand,
    RenderCommandResult, RenderContext, RenderDevice, RenderMesh, RenderMeshBufferInfo,
    RetainedViewEntity, SRes, Shadow, SystemParamItem, TrackedRenderPass, UsdGpuInstancing,
    ViewFrustum, ViewLightEntities, ViewQuery, WORKGROUP, next_buffer_allocation_id,
    render_instanced_indirect,
};
use crate::route::volume::conservative_plane;
use bevy::camera::primitives::Frustum;
use bevy::prelude::{Entity, Query, Res, ResMut, Resource, Vec4};
use bevy::render::render_resource::BufferBinding;
use std::num::NonZeroU64;
use std::sync::Arc;

// None identifies the shared conservative fallback, never a camera view.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ShadowChunkKey {
    view: Option<RetainedViewEntity>,
    chunk: u64,
}

struct ShadowChunk {
    allocation_id: u64,
    source_allocation: u64,
    visible: Buffer,
    count: Option<Buffer>,
    view_uniform: Option<Buffer>,
    cull: Option<BindGroup>,
    fallback_count: u32,
    source: Arc<InstanceChunk>,
    seen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShadowBindingIdentity {
    source: u64,
    visible: u64,
    uniform: u64,
}

struct ShadowDraw {
    binding_identity: ShadowBindingIdentity,
    chunk: ShadowChunkKey,
    args: Buffer,
    bind_group: BindGroup,
    seen: u64,
}

#[derive(Resource, Default)]
pub(super) struct ShadowBuffers {
    chunks: HashMap<ShadowChunkKey, ShadowChunk>,
    draws: HashMap<(RetainedViewEntity, MainEntity), ShadowDraw>,
    frame: u64,
}

fn allocate(device: &RenderDevice, label: &'static str, size: u64, usage: BufferUsages) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: size.max(4),
        usage,
        mapped_at_creation: false,
    })
}

pub(super) fn directional_cull_view(frustum: &Frustum) -> CullView {
    let mut planes = [[0.0, 0.0, 0.0, 1.0]; 6];
    for (index, half_space) in frustum.half_spaces.iter().enumerate() {
        // Bevy intentionally extrudes the near plane toward the light so
        // off-camera occluders upstream of the cascade remain eligible.
        if index != ViewFrustum::NEAR_PLANE_IDX {
            planes[index] = conservative_plane(half_space.normal_d()).to_array();
        }
    }
    CullView {
        planes,
        camera: [0.0; 4],
        min_pixels: 0.0,
        conservative: 1,
        pad: [0; 2],
    }
}

pub(super) fn chunk_may_cast(draw: &ExtractedDraw, view: &CullView) -> bool {
    let Some(bounds) = draw.chunk_bounds.as_ref() else {
        return true;
    };
    let planes = view.planes.map(Vec4::from_array);
    crate::route::volume::classify_box(
        &planes,
        draw.world,
        bounds.center.into(),
        bounds.half_extents.into(),
    ) != crate::route::volume::VolumeRelation::Outside
}

fn enabled_indices(enabled: &[u32]) -> Vec<u32> {
    enabled
        .iter()
        .enumerate()
        .filter_map(|(index, active)| (*active != 0).then_some(index as u32))
        .collect()
}

fn new_chunk(device: &RenderDevice, source: &GpuChunk, compact: bool) -> ShadowChunk {
    if !compact {
        bevy::log::debug!(target: "usd_bevy::route::gpu_instancing", "using shared enabled-row shadow fallback");
    }
    ShadowChunk {
        allocation_id: next_buffer_allocation_id(),
        source_allocation: source.allocation_id,
        visible: allocate(
            device,
            "usd_shadow_visible",
            u64::from(source.len) * 4,
            BufferUsages::STORAGE | BufferUsages::COPY_DST,
        ),
        count: compact.then(|| {
            allocate(
                device,
                "usd_shadow_count",
                4,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
            )
        }),
        view_uniform: compact.then(|| {
            allocate(
                device,
                "usd_shadow_view",
                size_of::<CullView>() as u64,
                BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            )
        }),
        cull: None,
        fallback_count: 0,
        source: source.uploaded.clone(),
        seen: 0,
    }
}

fn prepare_chunk(
    entry: &mut ShadowChunk,
    source: &GpuChunk,
    cull_view: &CullView,
    compact: bool,
    frame: u64,
    pipeline: &InstancingPipeline,
    resources: &InstancingBindResources,
) {
    if entry.seen == frame {
        return;
    }
    if compact {
        let uniform = entry.view_uniform.as_ref().expect("compact view buffer");
        let count = entry.count.as_ref().expect("compact counter");
        resources
            .queue
            .write_buffer(uniform, 0, bytemuck::bytes_of(cull_view));
        // prepare_shadow_draws replaces entries when source allocation IDs
        // differ. Content-only uploads retain the same allocation identity.
        debug_assert_eq!(entry.source_allocation, source.allocation_id);
        if entry.cull.is_none() {
            let layout = resources
                .pipeline_cache
                .get_bind_group_layout(&pipeline.cull_layout);
            entry.cull = Some(resources.device.create_bind_group(
                "usd_shadow_cull",
                &layout,
                &BindGroupEntries::sequential((
                    source.instances.as_entire_binding(),
                    entry.visible.as_entire_binding(),
                    count.as_entire_binding(),
                    source.uniform.as_entire_binding(),
                    BufferBinding {
                        buffer: uniform,
                        offset: 0,
                        size: NonZeroU64::new(size_of::<CullView>() as u64),
                    },
                    source.enabled.as_entire_binding(),
                )),
            ));
        }
    } else if entry.seen == 0 || !Arc::ptr_eq(&entry.source, &source.uploaded) {
        // If a per-light list would exceed its budget (or compute is still
        // compiling), preserve every enabled row using one shared source list.
        let enabled = enabled_indices(&source.uploaded.enabled);
        entry.fallback_count = enabled.len() as u32;
        if !enabled.is_empty() {
            resources
                .queue
                .write_buffer(&entry.visible, 0, bytemuck::cast_slice(&enabled));
        }
    }
    entry.source = source.uploaded.clone();
    entry.seen = frame;
}

pub(super) fn prepare_shadow_draws(
    queued: Res<QueuedShadows>,
    views: Query<(Entity, &ExtractedView, &Frustum)>,
    draws: Query<(&ExtractedDraw, &GpuDraw)>,
    chunks: Res<GpuChunks>,
    pipeline: Option<Res<InstancingPipeline>>,
    settings: Option<Res<UsdGpuInstancing>>,
    resources: InstancingBindResources,
    mut shadow: ResMut<ShadowBuffers>,
) {
    let (Some(pipeline), Some(settings)) = (pipeline, settings) else {
        shadow.chunks.clear();
        shadow.draws.clear();
        return;
    };
    if !resources
        .adapter
        .get_downlevel_capabilities()
        .flags
        .contains(DownlevelFlags::INDIRECT_EXECUTION)
    {
        shadow.chunks.clear();
        shadow.draws.clear();
        return;
    }
    shadow.frame = shadow.frame.wrapping_add(1).max(1);
    let frame = shadow.frame;
    let compute_ready = resources
        .pipeline_cache
        .get_compute_pipeline(pipeline.cull)
        .is_some();
    // Bound the *additional* compact lists independently of the source buffers.
    // The fallback list is included in ordinary chunk admission.
    let mut remaining = settings.instance_buffer_budget / 4;
    let layout = resources
        .pipeline_cache
        .get_bind_group_layout(&pipeline.draw_layout);
    let ShadowBuffers {
        chunks: lists,
        draws: shadow_draws,
        ..
    } = &mut *shadow;
    // Stable compact admission: keep resident lists first, then order new
    // candidates by render-view entity and stable chunk ID.
    let mut candidates: HashMap<ShadowChunkKey, (u64, u64)> = HashMap::default();
    for (view_entity, view, _) in &views {
        let Some(queued_draws) = queued.0.get(&view.retained_view_entity) else {
            continue;
        };
        for &(entity, _) in queued_draws {
            let Ok((draw, gpu)) = draws.get(entity) else {
                continue;
            };
            if gpu.chunk != draw.chunk.id {
                continue;
            }
            let Some(source) = chunks.chunks.get(&gpu.chunk) else {
                continue;
            };
            if gpu.source_allocation != source.allocation_id {
                continue;
            }
            let key = ShadowChunkKey {
                view: Some(view.retained_view_entity),
                chunk: gpu.chunk,
            };
            candidates.insert(
                key,
                (
                    view_entity.to_bits(),
                    u64::from(source.len) * 4 + 4 + size_of::<CullView>() as u64,
                ),
            );
        }
    }
    let mut candidates: Vec<_> = candidates.into_iter().collect();
    candidates
        .sort_unstable_by_key(|(key, (view, _))| (!lists.contains_key(key), *view, key.chunk));
    let mut admitted: HashSet<ShadowChunkKey> = HashSet::default();
    for (key, (_, bytes)) in candidates {
        if compute_ready && bytes <= remaining {
            remaining -= bytes;
            admitted.insert(key);
        }
    }
    for (_, view, frustum) in &views {
        let view_id = view.retained_view_entity;
        let Some(queued_draws) = queued.0.get(&view_id) else {
            continue;
        };
        let cull_view = directional_cull_view(frustum);
        for &(entity, main) in queued_draws {
            let Ok((draw, gpu)) = draws.get(entity) else {
                continue;
            };
            if gpu.chunk != draw.chunk.id {
                continue;
            }
            let Some(source) = chunks.chunks.get(&gpu.chunk) else {
                continue;
            };
            let (Some(mesh), Some(vertices), Some(indices)) = (
                resources.meshes.get(draw.mesh),
                resources.allocator.mesh_vertex_slice(&draw.mesh),
                resources.allocator.mesh_index_slice(&draw.mesh),
            ) else {
                continue;
            };
            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
                continue;
            };
            if gpu.source_allocation != source.allocation_id {
                continue;
            }
            let compact = admitted.contains(&ShadowChunkKey {
                view: Some(view_id),
                chunk: gpu.chunk,
            });
            let key = ShadowChunkKey {
                view: compact.then_some(view_id),
                chunk: gpu.chunk,
            };
            if lists
                .get(&key)
                .is_some_and(|list| list.source_allocation != source.allocation_id)
            {
                lists.remove(&key);
            }
            let list = lists
                .entry(key)
                .or_insert_with(|| new_chunk(&resources.device, source, compact));
            prepare_chunk(
                list, source, &cull_view, compact, frame, &pipeline, &resources,
            );
            let draw_key = (view_id, main);
            let identity = ShadowBindingIdentity {
                source: source.allocation_id,
                visible: list.allocation_id,
                uniform: gpu.allocation_id,
            };
            let create_binding = || {
                resources.device.create_bind_group(
                    "usd_shadow_draw",
                    &layout,
                    &BindGroupEntries::sequential((
                        source.instances.as_entire_binding(),
                        list.visible.as_entire_binding(),
                        gpu.uniform.as_entire_binding(),
                    )),
                )
            };
            // Always reset the indirect count, including zero and fallback.
            let Some(indirect) = super::spatial_chunks::checked_indirect_args(
                count,
                list.fallback_count,
                indices.range.start,
                vertices.range.start,
                0,
                resources.device.features(),
            ) else {
                continue;
            };
            let prepared = shadow_draws.entry(draw_key).or_insert_with(|| ShadowDraw {
                binding_identity: identity,
                chunk: key,
                args: allocate(
                    &resources.device,
                    "usd_shadow_args",
                    size_of::<super::spatial_chunks::IndexedDrawArgs>() as u64,
                    BufferUsages::INDIRECT | BufferUsages::COPY_DST,
                ),
                bind_group: create_binding(),
                seen: frame,
            });
            if prepared.binding_identity != identity {
                prepared.bind_group = create_binding();
                prepared.binding_identity = identity;
            }
            prepared.chunk = key;
            prepared.seen = frame;
            resources
                .queue
                .write_buffer(&prepared.args, 0, bytemuck::bytes_of(&indirect));
        }
    }
    shadow_draws.retain(|_, draw| draw.seen == frame);
    lists.retain(|_, chunk| chunk.seen == frame);
}

pub(super) fn cull_shadow_instances(
    view: ViewQuery<&ViewLightEntities>,
    light_views: Query<&ExtractedView>,
    shadow: Res<ShadowBuffers>,
    pipeline: Option<Res<InstancingPipeline>>,
    pipeline_cache: Res<PipelineCache>,
    mut ctx: RenderContext,
) {
    let Some(cull) = pipeline
        .as_ref()
        .and_then(|pipeline| pipeline_cache.get_compute_pipeline(pipeline.cull))
    else {
        return;
    };
    let light_ids: HashSet<_> = view
        .into_inner()
        .lights
        .iter()
        .filter_map(|entity| light_views.get(*entity).ok())
        .map(|view| view.retained_view_entity)
        .collect();
    let active = |key: &ShadowChunkKey| key.view.is_some_and(|id| light_ids.contains(&id));
    if !shadow.chunks.keys().any(active) {
        return;
    }
    let encoder = ctx.command_encoder();
    for (key, chunk) in &shadow.chunks {
        if active(key)
            && let Some(count) = &chunk.count
        {
            encoder.clear_buffer(count, 0, None);
        }
    }
    {
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
            label: Some("usd_shadow_cull"),
            timestamp_writes: None,
        });
        pass.set_pipeline(cull);
        for (key, chunk) in &shadow.chunks {
            if active(key)
                && let Some(bind_group) = &chunk.cull
            {
                pass.set_bind_group(0, bind_group, &[0]);
                pass.dispatch_workgroups(
                    (chunk.source.instances.len() as u32).div_ceil(WORKGROUP),
                    1,
                    1,
                );
            }
        }
    }
    for draw in shadow.draws.values() {
        if active(&draw.chunk)
            && let Some(count) = shadow
                .chunks
                .get(&draw.chunk)
                .and_then(|chunk| chunk.count.as_ref())
        {
            encoder.copy_buffer_to_buffer(count, 0, &draw.args, 4, 4);
        }
    }
}

pub(super) struct DrawShadowIndirect;
impl RenderCommand<Shadow> for DrawShadowIndirect {
    type Param = (
        SRes<RenderAssets<RenderMesh>>,
        SRes<MeshAllocator>,
        SRes<ShadowBuffers>,
    );
    type ViewQuery = Read<ExtractedView>;
    type ItemQuery = (Read<ExtractedDraw>, Read<MainEntity>);

    fn render<'w>(
        _: &Shadow,
        view: ROQueryItem<'w, '_, Self::ViewQuery>,
        item: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        (meshes, allocator, shadow): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some((draw, main)) = item else {
            return RenderCommandResult::Skip;
        };
        let Some(prepared) = shadow
            .into_inner()
            .draws
            .get(&(view.retained_view_entity, *main))
        else {
            return RenderCommandResult::Skip;
        };
        if prepared.chunk.chunk != draw.chunk.id {
            return RenderCommandResult::Skip;
        }
        render_instanced_indirect(
            draw,
            &prepared.bind_group,
            &prepared.args,
            meshes.into_inner(),
            allocator.into_inner(),
            pass,
        )
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/route/shadow_visibility_tests.rs"]
mod tests;
