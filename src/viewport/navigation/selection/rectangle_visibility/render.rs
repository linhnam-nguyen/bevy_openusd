//! Render-world occlusion query preparation and bounded asynchronous receipt.
use super::{
    MAX_OCCURRENCES, Part, Request, VISIBILITY_REDUCTION_SHADER, VISIBILITY_SHADER, VisibilityTrial,
};
use bevy::camera::{MainPassResolutionOverride, Viewport};
use bevy::core_pipeline::core_3d::{AlphaMask3d, Opaque3d};
use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass};
use bevy::ecs::system::SystemParam;
use bevy::mesh::VertexBufferLayout;
use bevy::pbr::{
    OpaqueDirectDrawWitness, PreparedMaterial, RenderMaterialInstances, RenderMeshInstances,
    SpecializedMaterialPipelineCache,
};
use bevy::prelude::*;
use bevy::render::camera::ExtractedCamera;
use bevy::render::erased_render_asset::ErasedRenderAssets;
use bevy::render::mesh::RenderMesh;
use bevy::render::render_asset::RenderAssets;
use bevy::render::render_phase::ViewBinnedRenderPhases;
use bevy::render::render_resource::*;
use bevy::render::renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery};
use bevy::render::sync_world::MainEntity;
use bevy::render::view::{ExtractedView, RenderVisibleEntities, ViewDepthStencilTexture};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone, ShaderType)]
struct TransformUniform {
    clip_from_world: Mat4,
    world_from_local: Mat4,
    // A vec4 keeps the uniform layout identical to the WGSL structure.
    occurrence: UVec4,
}

#[derive(Clone, ShaderType)]
struct ScanUniform {
    rect: UVec4,
    counts: UVec4,
}

// Both R32Uint ID attachments together are bounded to 64 MiB (8M pixels).
// This includes 3840 x 2160 but excludes larger targets until qualified.
const MAX_ID_PIXELS: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Pipelines {
    back: CachedRenderPipelineId,
    both: CachedRenderPipelineId,
    layout: BindGroupLayoutDescriptor,
    scan: CachedComputePipelineId,
    reduction: CachedComputePipelineId,
    reduction_layout: BindGroupLayoutDescriptor,
}

impl Pipelines {
    fn new(cache: &PipelineCache, depth: TextureFormat) -> Self {
        let layout = BindGroupLayoutDescriptor::new(
            "rectangle_visibility_transform",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::VERTEX | ShaderStages::FRAGMENT,
                (binding_types::uniform_buffer::<TransformUniform>(false),),
            ),
        );
        let create = |face| {
            cache.queue_render_pipeline(RenderPipelineDescriptor {
                label: Some("rectangle_visibility_depth_equal".into()),
                layout: vec![layout.clone()],
                vertex: VertexState {
                    shader: VISIBILITY_SHADER,
                    entry_point: Some("mesh_vertex".into()),
                    buffers: vec![VertexBufferLayout {
                        array_stride: 12,
                        step_mode: VertexStepMode::Vertex,
                        attributes: vec![VertexAttribute {
                            format: VertexFormat::Float32x3,
                            offset: 0,
                            shader_location: 0,
                        }],
                    }],
                    ..default()
                },
                primitive: PrimitiveState {
                    cull_mode: face,
                    ..default()
                },
                fragment: Some(FragmentState {
                    shader: VISIBILITY_SHADER,
                    entry_point: Some("mesh_fragment".into()),
                    targets: vec![Some(ColorTargetState {
                        format: TextureFormat::R32Uint,
                        blend: None,
                        write_mask: ColorWrites::ALL,
                    })],
                    ..default()
                }),
                depth_stencil: Some(DepthStencilState {
                    format: depth,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(CompareFunction::Equal),
                    stencil: default(),
                    bias: default(),
                }),
                ..default()
            })
        };
        let reduction_layout = BindGroupLayoutDescriptor::new(
            "rectangle_visibility_reduce",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    binding_types::texture_2d(TextureSampleType::Uint),
                    binding_types::texture_2d(TextureSampleType::Uint),
                    binding_types::texture_depth_2d(),
                    binding_types::storage_buffer_read_only_sized(false, None),
                    binding_types::storage_buffer_sized(false, None),
                    binding_types::storage_buffer_sized(false, None),
                    binding_types::uniform_buffer::<ScanUniform>(false),
                ),
            ),
        );
        let compute = |entry: &'static str| {
            cache.queue_compute_pipeline(ComputePipelineDescriptor {
                label: Some(entry.into()),
                layout: vec![reduction_layout.clone()],
                shader: VISIBILITY_REDUCTION_SHADER,
                entry_point: Some(entry.into()),
                ..default()
            })
        };
        let scan = compute("scan_ids");
        let reduction = compute("reduce_visible");
        Self {
            back: create(Some(Face::Back)),
            both: create(None),
            layout,
            scan,
            reduction,
            reduction_layout,
        }
    }
}

struct DrawPart {
    buffer: Buffer,
    count: u32,
    uniform: BindGroup,
    double_sided: bool,
}
struct Prepared {
    request: Arc<Request>,
    view: Entity,
    pipelines: Pipelines,
    viewport: (UVec2, UVec2),
    scissor: (UVec2, UVec2),
    draws: Vec<Vec<DrawPart>>,
    queries: wgpu::QuerySet,
    resolve: Buffer,
    _id_texture: Texture,
    id_view: TextureView,
    _reverse_texture: Texture,
    reverse_view: TextureView,
    reduction_input: Buffer,
    reduction_output: Buffer,
    reduction_bind: BindGroup,
    reduction_size: u64,
    staging: Buffer,
}
#[derive(Resource, Default)]
pub(super) struct PreparedVisibility(Option<Prepared>);
#[derive(Resource, Default)]
pub(super) struct SubmittedVisibility(Option<(Arc<Request>, Buffer)>);

// Select precisely the sample centers lying in the normalized rectangle.
fn scissor(rect: [f64; 4], origin: UVec2, extent: UVec2) -> Option<(UVec2, UVec2)> {
    let lower = |value: f64, size: u32| {
        (value * f64::from(size) - 0.5)
            .ceil()
            .clamp(0.0, f64::from(size)) as u32
    };
    let upper = |value: f64, size: u32| {
        ((value * f64::from(size) - 0.5).floor() + 1.0).clamp(0.0, f64::from(size)) as u32
    };
    let min = UVec2::new(lower(rect[0], extent.x), lower(rect[1], extent.y));
    let max = UVec2::new(upper(rect[2], extent.x), upper(rect[3], extent.y));
    (max.cmpgt(min).all()).then(|| (origin + min, max - min))
}

#[derive(SystemParam)]
pub(super) struct RenderSources<'w> {
    meshes: Res<'w, RenderMeshInstances>,
    materials: Res<'w, RenderMaterialInstances>,
    prepared_meshes: Res<'w, RenderAssets<RenderMesh>>,
    prepared_materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<'w, SpecializedMaterialPipelineCache>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    alpha_mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
}

/// Every replayed part must be a member of the exact qualified opaque
/// population, including every part of a multi-mesh occurrence.
pub(super) fn candidate_parts_covered(request: &Request, population: &HashSet<Entity>) -> bool {
    request.candidates.iter().all(|candidate| {
        candidate
            .parts
            .iter()
            .all(|part| population.contains(&part.entity))
    })
}

/// Candidate IDs occupy the first slots in request order. Other actual
/// opaque contributors are assigned non-selectable IDs in the same frame.
/// Missing, duplicate, or ambiguous contributors invalidate the entire pass.
pub(super) fn replay_groups<'a>(
    request: &'a Request,
    population: &HashSet<Entity>,
) -> Option<Vec<Vec<&'a Part>>> {
    let mut seen_entities = HashSet::new();
    let mut seen_anchors = HashSet::new();
    let mut groups = Vec::new();
    for (selectable, candidate) in request
        .candidates
        .iter()
        .map(|c| (true, c))
        .chain(request.occluders.iter().map(|c| (false, c)))
    {
        if !seen_anchors.insert(&candidate.anchor) {
            return None;
        }
        let mut group = Vec::new();
        for part in &candidate.parts {
            if !population.contains(&part.entity) {
                if selectable {
                    return None;
                }
                continue;
            }
            if !seen_entities.insert(part.entity) {
                return None;
            }
            group.push(part);
        }
        if group.is_empty() {
            if selectable {
                return None;
            }
        } else {
            groups.push(group);
        }
    }
    (seen_entities.len() == population.len() && groups.len() <= MAX_OCCURRENCES).then_some(groups)
}

impl RenderSources<'_> {
    fn qualified_population(
        &self,
        request: &Request,
        view: &ExtractedView,
        visible: &RenderVisibleEntities,
        cache: &PipelineCache,
    ) -> Option<HashSet<Entity>> {
        if visible.classes.iter().any(|(class, entries)| {
            *class != std::any::TypeId::of::<Mesh3d>() && entries.iter_visible().next().is_some()
        }) {
            return None;
        }
        let phase = self.opaque.get(&view.retained_view_entity)?;
        if !self.alpha_mask.get(&view.retained_view_entity)?.is_empty()
            || !phase.multidrawable_meshes.is_empty()
            || !phase.non_mesh_items.is_empty()
        {
            return None;
        }
        let pipelines = self.pipelines.get(&view.retained_view_entity);
        let mut expected = HashMap::new();
        if let Some(visible) = visible.get::<Mesh3d>() {
            // GPU-culling membership alone cannot establish submitted rows.
            if !visible.entities_gpu_culling.is_empty() {
                return None;
            }
            for (_, entity) in visible.iter_visible() {
                let mesh = self.meshes.render_mesh_queue_data(*entity)?;
                let material = self.materials.instances.get(entity)?;
                let mesh_id = mesh.mesh_asset_id();
                let pipeline = *pipelines?.get(entity)?;
                if !request
                    .depth
                    .matches_render_part(entity.id(), mesh_id, material.asset_id)
                    || self.prepared_meshes.get(mesh_id).is_none()
                    || self.prepared_materials.get(material.asset_id).is_none()
                    || cache.get_render_pipeline(pipeline).is_none()
                    || expected
                        .insert(entity.id(), (mesh_id.untyped(), pipeline))
                        .is_some()
                {
                    return None;
                }
            }
        }
        // Exact bidirectional CPU-visible/opaque-bin membership, with the
        // corresponding mesh and pipeline. This still isn't a submission proof;
        // the normal DrawMaterial tail must positively witness every draw.
        let mut population = HashSet::new();
        for ((key, bin), entries) in &phase.batchable_meshes {
            for entity in entries.entities().keys() {
                if expected.get(&entity.id()) != Some(&(bin.asset_id, key.pipeline))
                    || !population.insert(entity.id())
                {
                    return None;
                }
            }
        }
        for ((key, bin), entries) in &phase.unbatchable_meshes {
            for entity in entries.entities.keys() {
                if expected.get(&entity.id()) != Some(&(bin.asset_id, key.pipeline))
                    || !population.insert(entity.id())
                {
                    return None;
                }
            }
        }
        if population.len() != expected.len() || !candidate_parts_covered(request, &population) {
            return None;
        }
        Some(population)
    }
}

pub(super) fn prepare(
    trial: Res<VisibilityTrial>,
    mut prepared: ResMut<PreparedVisibility>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    cache: Res<PipelineCache>,
    views: Query<
        (
            Entity,
            &ExtractedView,
            &ExtractedCamera,
            &ViewDepthStencilTexture,
            Option<&MainPassResolutionOverride>,
            &RenderVisibleEntities,
        ),
        (Without<DepthPrepass>, Without<DeferredPrepass>),
    >,
    mut pipelines: Local<HashMap<TextureFormat, Pipelines>>,
    sources: RenderSources,
    witness: Res<OpaqueDirectDrawWitness>,
) {
    prepared.0 = None;
    witness.disarm();
    let Some(request) = trial.qualified_request() else {
        return;
    };
    let fail = |reason: &str| trial.finish(request.sequence, Err(reason.into()));
    let mut matching = views.iter().filter(|(_, view, ..)| {
        view.retained_view_entity.main_entity == MainEntity::from(request.camera)
    });
    let Some((entity, view, camera, depth, resolution, visible)) = matching.next() else {
        fail("Actual opaque scene depth is unavailable");
        return;
    };
    if matching.next().is_some()
        || view.world_from_view.to_matrix() != request.world_from_view
        || view.clip_from_view != request.clip_from_view
    {
        fail("Render view differs from rectangle input view");
        return;
    }
    let Some(population) = sources.qualified_population(&request, view, visible, &cache) else {
        fail("Actual opaque population or candidate submission membership is uncertain");
        return;
    };
    let texture = depth.texture();
    let size = texture.size();
    if texture.sample_count() != 1
        || size.depth_or_array_layers != 1
        || size.width == 0
        || size.height == 0
        || texture.format() != TextureFormat::Depth32Float
        || !texture.usage().contains(TextureUsages::TEXTURE_BINDING)
    {
        fail("Visible-only qualification requires sampleable single-sample Depth32Float");
        return;
    }
    if u64::from(size.width) * u64::from(size.height) > MAX_ID_PIXELS {
        fail("Visibility ID attachment exceeds bounded pixel capacity");
        return;
    }
    let target_size = UVec2::new(size.width, size.height);
    let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
    let viewport = viewport
        .as_ref()
        .map_or((UVec2::ZERO, target_size), |viewport| {
            (viewport.physical_position, viewport.physical_size)
        });
    if viewport.1.min_element() == 0
        || viewport
            .0
            .saturating_add(viewport.1)
            .cmpgt(target_size)
            .any()
    {
        fail("Invalid physical visibility viewport");
        return;
    }
    let Some(scissor) = scissor(request.rectangle, viewport.0, viewport.1) else {
        fail("Rectangle has no qualified physical scissor");
        return;
    };
    if request.candidates.is_empty() {
        trial.finish(request.sequence, Ok(Vec::new()));
        return;
    }
    let pipeline = pipelines
        .entry(texture.format())
        .or_insert_with(|| Pipelines::new(&cache, texture.format()))
        .clone();
    if cache.get_render_pipeline(pipeline.back).is_none()
        || cache.get_render_pipeline(pipeline.both).is_none()
        || cache.get_compute_pipeline(pipeline.scan).is_none()
        || cache.get_compute_pipeline(pipeline.reduction).is_none()
    {
        return;
    }
    let clip_from_world = view
        .clip_from_world
        .unwrap_or_else(|| view.clip_from_view * view.world_from_view.to_matrix().inverse());
    if !clip_from_world.is_finite() {
        fail("Invalid render transform");
        return;
    }
    let Some(groups) = replay_groups(&request, &population) else {
        fail("ID replay does not cover the complete actual opaque population");
        return;
    };
    let mut draws = Vec::with_capacity(groups.len());
    for (slot, group) in groups.into_iter().enumerate() {
        let mut parts = Vec::with_capacity(group.len());
        for part in group {
            let bytes: Vec<_> = part
                .vertices
                .iter()
                .flat_map(|point| point.iter().flat_map(|value| value.to_le_bytes()))
                .collect();
            let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
                label: Some("rectangle_visibility_source"),
                contents: &bytes,
                usage: BufferUsages::VERTEX,
            });
            let mut uniform = UniformBuffer::from(TransformUniform {
                clip_from_world,
                world_from_local: part.world_from_local,
                occurrence: UVec4::new(slot as u32 + 1, 0, 0, 0),
            });
            uniform.write_buffer(&device, &queue);
            let Some(binding) = uniform.binding() else {
                fail("Visibility transform unavailable");
                return;
            };
            let uniform = device.create_bind_group(
                "rectangle_visibility_transform",
                &cache.get_bind_group_layout(&pipeline.layout),
                &BindGroupEntries::sequential((binding,)),
            );
            parts.push(DrawPart {
                buffer,
                count: part.vertices.len() as u32,
                uniform,
                double_sided: part.double_sided,
            });
        }
        draws.push(parts);
    }
    let Some(reduction_words) = receipt_word_count(request.candidates.len()) else {
        fail("Visibility occurrence ID capacity exceeded");
        return;
    };
    let count = draws.len() as u32;
    let queries = device
        .wgpu_device()
        .create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("rectangle_visibility_queries"),
            ty: wgpu::QueryType::Occlusion,
            count,
        });
    let byte_size = u64::from(count) * 8;
    let resolve = device.create_buffer(&BufferDescriptor {
        label: Some("rectangle_visibility_resolve"),
        size: byte_size,
        usage: BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    // Query-resolve buffers are copied into a separate storage buffer so the
    // backend need not support combining QUERY_RESOLVE and STORAGE usage.
    let reduction_input = device.create_buffer(&BufferDescriptor {
        label: Some("rectangle_visibility_reduction_input"),
        size: byte_size,
        usage: BufferUsages::COPY_DST | BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let create_id_texture = |label: &'static str| {
        device.create_texture(&TextureDescriptor {
            label: Some(label),
            size: Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::R32Uint,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    };
    let id_texture = create_id_texture("rectangle_visibility_ids");
    let reverse_texture = create_id_texture("rectangle_visibility_ids_reverse");
    let id_view = id_texture.create_view(&TextureViewDescriptor::default());
    let reverse_view = reverse_texture.create_view(&TextureViewDescriptor::default());
    let scene_depth_view = texture.create_view(&TextureViewDescriptor {
        aspect: TextureAspect::DepthOnly,
        ..default()
    });
    let pixel_counts = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("rectangle_visibility_pixel_counts"),
        contents: &vec![0u8; count as usize * 4],
        usage: BufferUsages::STORAGE,
    });
    let mut scan_params = UniformBuffer::from(ScanUniform {
        rect: UVec4::new(scissor.0.x, scissor.0.y, scissor.1.x, scissor.1.y),
        counts: UVec4::new(count, request.candidates.len() as u32, 0, 0),
    });
    scan_params.write_buffer(&device, &queue);
    let Some(scan_binding) = scan_params.binding() else {
        fail("Visibility scan parameters unavailable");
        return;
    };
    let reduction_size = reduction_words as u64 * 4;
    let reduction_output = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("rectangle_visibility_reduction_output"),
        contents: &vec![0u8; reduction_size as usize],
        usage: BufferUsages::STORAGE | BufferUsages::COPY_SRC,
    });
    let reduction_bind = device.create_bind_group(
        "rectangle_visibility_reduce",
        &cache.get_bind_group_layout(&pipeline.reduction_layout),
        &BindGroupEntries::sequential((
            &id_view,
            &reverse_view,
            &scene_depth_view,
            reduction_input.as_entire_binding(),
            pixel_counts.as_entire_binding(),
            reduction_output.as_entire_binding(),
            scan_binding,
        )),
    );
    let staging = device.create_buffer(&BufferDescriptor {
        label: Some("rectangle_visibility_staging"),
        size: reduction_size,
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    if !witness.arm(entity, request.sequence, population) {
        fail("Opaque submission witness unavailable");
        return;
    }
    prepared.0 = Some(Prepared {
        request,
        view: entity,
        pipelines: pipeline,
        viewport,
        scissor,
        draws,
        queries,
        resolve,
        _id_texture: id_texture,
        id_view,
        _reverse_texture: reverse_texture,
        reverse_view,
        reduction_input,
        reduction_output,
        reduction_bind,
        reduction_size,
        staging,
    });
}

pub(super) fn draw(
    view: ViewQuery<(Entity, &ViewDepthStencilTexture)>,
    cache: Res<PipelineCache>,
    trial: Res<VisibilityTrial>,
    mut prepared: ResMut<PreparedVisibility>,
    mut submitted: ResMut<SubmittedVisibility>,
    witness: Res<OpaqueDirectDrawWitness>,
    mut context: RenderContext,
) {
    let (entity, depth) = view.into_inner();
    if prepared
        .0
        .as_ref()
        .is_none_or(|prepared| prepared.view != entity)
        || submitted.0.is_some()
    {
        return;
    }
    let Some(prepared) = prepared.0.take() else {
        return;
    };
    // The real opaque pass has run. Queue membership is not sufficient:
    // every qualified contributor must have encoded a direct single-instance
    // DrawMaterial draw successfully. Uncertain/batched/skipped draws reject.
    if !witness.take_complete(entity, prepared.request.sequence) {
        trial.finish(
            prepared.request.sequence,
            Err("Opaque direct submission is incomplete or uncertain".into()),
        );
        return;
    }
    let (Some(back), Some(both), Some(scan), Some(reduction)) = (
        cache.get_render_pipeline(prepared.pipelines.back),
        cache.get_render_pipeline(prepared.pipelines.both),
        cache.get_compute_pipeline(prepared.pipelines.scan),
        cache.get_compute_pipeline(prepared.pipelines.reduction),
    ) else {
        return;
    };
    if !trial.mark_submitted(prepared.request.sequence) {
        return;
    }
    let encoder = context.command_encoder();
    let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
        label: Some("rectangle_visibility_opaque_depth"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &prepared.id_view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
            view: &depth.attachment.texture.default_view,
            depth_ops: None,
            stencil_ops: None,
        }),
        occlusion_query_set: Some(&prepared.queries),
        ..default()
    });
    let (origin, extent) = prepared.viewport;
    pass.set_viewport(
        origin.x as f32,
        origin.y as f32,
        extent.x as f32,
        extent.y as f32,
        0.0,
        1.0,
    );
    let (origin, extent) = prepared.scissor;
    pass.set_scissor_rect(origin.x, origin.y, extent.x, extent.y);
    for (index, parts) in prepared.draws.iter().enumerate() {
        pass.begin_occlusion_query(index as u32);
        for part in parts {
            pass.set_pipeline(if part.double_sided { both } else { back });
            pass.set_bind_group(0, &part.uniform, &[]);
            // Raw wgpu pass is required for occlusion queries. Use the actual
            // wgpu buffer slice, not the tracked-pass wrapper.
            pass.set_vertex_buffer(0, (*part.buffer).slice(..));
            pass.draw(0..part.count, 0..1);
        }
        pass.end_occlusion_query();
    }
    drop(pass);
    // Depth is read-only. Replaying all occurrence groups in the reverse
    // order makes a distinct-ID equal-depth overlap observable: the first
    // and last writers differ. Identical-ID overlaps remain harmless.
    let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
        label: Some("rectangle_visibility_opaque_depth_reverse"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &prepared.reverse_view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
            view: &depth.attachment.texture.default_view,
            depth_ops: None,
            stencil_ops: None,
        }),
        ..default()
    });
    let (origin, extent) = prepared.viewport;
    pass.set_viewport(
        origin.x as f32,
        origin.y as f32,
        extent.x as f32,
        extent.y as f32,
        0.0,
        1.0,
    );
    let (origin, extent) = prepared.scissor;
    pass.set_scissor_rect(origin.x, origin.y, extent.x, extent.y);
    for parts in prepared.draws.iter().rev() {
        for part in parts {
            pass.set_pipeline(if part.double_sided { both } else { back });
            pass.set_bind_group(0, &part.uniform, &[]);
            pass.set_vertex_buffer(0, (*part.buffer).slice(..));
            pass.draw(0..part.count, 0..1);
        }
    }
    drop(pass);
    let count = prepared.draws.len() as u32;
    encoder.resolve_query_set(&prepared.queries, 0..count, &prepared.resolve, 0);
    encoder.copy_buffer_to_buffer(
        &prepared.resolve,
        0,
        &prepared.reduction_input,
        0,
        u64::from(count) * 8,
    );
    {
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor::default());
        pass.set_pipeline(scan);
        pass.set_bind_group(0, &prepared.reduction_bind, &[]);
        pass.dispatch_workgroups(
            prepared.scissor.1.x.div_ceil(8),
            prepared.scissor.1.y.div_ceil(8),
            1,
        );
    }
    {
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor::default());
        pass.set_pipeline(reduction);
        pass.set_bind_group(0, &prepared.reduction_bind, &[]);
        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(
        &prepared.reduction_output,
        0,
        &prepared.staging,
        0,
        prepared.reduction_size,
    );
    submitted.0 = Some((prepared.request, prepared.staging));
}

/// One reserved error word followed by a one-based occurrence ID bitset.
/// ID zero denotes background. Query slot i maps only to occurrence i + 1.
fn receipt_word_count(count: usize) -> Option<usize> {
    (count > 0 && count <= MAX_OCCURRENCES).then(|| 1 + (count + 1).div_ceil(32))
}

/// Validate the entire receipt before exposing any candidate ID. Reject a
/// malformed size, overflow flag, background bit or bits outside the mapping.
pub(super) fn decode_visible_ids(bytes: &[u8], count: usize) -> Result<Vec<usize>, String> {
    let expected = receipt_word_count(count).ok_or("Visibility receipt count invalid")?;
    if bytes.len() != expected * 4 {
        return Err("Visibility reduction receipt has invalid size".into());
    }
    let words = bytes
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes(word.try_into().expect("four-byte word")))
        .collect::<Vec<_>>();
    if words[0] != 0 || words[1] & 1 != 0 {
        return Err(
            "Visibility replay ambiguity, coverage mismatch, overflow or invalid background bit"
                .into(),
        );
    }
    let mut ids = Vec::new();
    for (word_index, &word) in words[1..].iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            let id = word_index * 32 + bit;
            if id == 0 || id > count {
                return Err("Visibility reduction ID outside frame mapping".into());
            }
            ids.push(id - 1);
            bits &= bits - 1;
        }
    }
    Ok(ids)
}

// Cleanup follows the real Render submission; mapping is asynchronous and no
// main-thread device polling or render-to-CPU blocking wait is introduced.
pub(super) fn map_results(mut submitted: ResMut<SubmittedVisibility>, trial: Res<VisibilityTrial>) {
    let Some((request, staging)) = submitted.0.take() else {
        return;
    };
    let mailbox = trial.clone();
    let mapped = staging.clone();
    staging.slice(..).map_async(MapMode::Read, move |result| {
        let outcome = if result.is_err() {
            Err("GPU occlusion readback failed".into())
        } else {
            match mapped.slice(..).get_mapped_range() {
                Ok(bytes) => decode_visible_ids(&bytes, request.candidates.len()).map(|ids| {
                    ids.into_iter()
                        .map(|index| request.candidates[index].anchor.clone())
                        .collect()
                }),
                _ => Err("GPU visibility reduction receipt unavailable".into()),
            }
        };
        if result.is_ok() {
            mapped.unmap();
        }
        mailbox.finish(request.sequence, outcome);
    });
}
