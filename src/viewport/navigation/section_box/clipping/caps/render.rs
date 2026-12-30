//! Per-view MSAA 1x/4x stencil resources, tight scissoring, and PBR cap composition.
use super::pipeline::{CapPipelineKey, CapPipelines, CapUniform, MASK_FORMAT, STENCIL_FORMAT};
use super::source::{CapCandidates, MAX_CAP_JOBS, Occurrence};
use super::topology::ClosedGeometry;
use bevy::camera::{MainPassResolutionOverride, Viewport};
use bevy::core_pipeline::prepass::DeferredPrepass;
use bevy::pbr::{MeshPipeline, MeshPipelineKey, MeshViewBindGroup, ViewKeyCache};
use bevy::prelude::*;
use bevy::render::Extract;
use bevy::render::camera::{ExtractedCamera, TemporalJitter};
use bevy::render::render_resource::{
    BindGroup, BindGroupEntries, Buffer, BufferInitDescriptor, BufferUsages, DynamicUniformBuffer,
    LoadOp, Operations, PipelineCache, RenderPassColorAttachment, RenderPassDepthStencilAttachment,
    RenderPassDescriptor, StoreOp, TextureDescriptor, TextureDimension, TextureUsages,
    WgpuFeatures,
};
use bevy::render::renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery};
use bevy::render::sync_world::MainEntity;
use bevy::render::texture::{CachedTexture, TextureCache};
use bevy::render::view::{ExtractedView, ViewDepthStencilTexture, ViewTarget};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(super) fn extract_caps(mut commands: Commands, candidates: Extract<Res<CapCandidates>>) {
    commands.insert_resource((**candidates).clone());
}

pub(super) struct GeometryBuffer {
    source: Arc<ClosedGeometry>,
    buffer: Buffer,
    vertices: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScissorRect {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

struct CapJob {
    buffer: Buffer,
    vertices: u32,
    uniform_offset: u32,
    scissor: ScissorRect,
}

#[derive(Component)]
pub(super) struct CapView {
    stencil: CachedTexture,
    mask: CachedTexture,
    pipelines: CapPipelines,
    stencil_uniform: BindGroup,
    composite_binding: BindGroup,
    viewport: Option<Viewport>,
    jobs: Vec<CapJob>,
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct CapGpu<'w> {
    device: Res<'w, RenderDevice>,
    queue: Res<'w, RenderQueue>,
    cache: Res<'w, PipelineCache>,
    textures: ResMut<'w, TextureCache>,
}

struct PendingCapView {
    entity: Entity,
    stencil: CachedTexture,
    mask: CachedTexture,
    pipelines: CapPipelines,
    viewport: Option<Viewport>,
    jobs: Vec<CapJob>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_caps(
    mut commands: Commands,
    candidates: Res<CapCandidates>,
    mesh_pipeline: Option<Res<MeshPipeline>>,
    view_key_cache: Option<Res<ViewKeyCache>>,
    mut gpu: CapGpu,
    views: Query<
        (
            Entity,
            &ExtractedView,
            &ExtractedCamera,
            &ViewTarget,
            &ViewDepthStencilTexture,
            Option<&MainPassResolutionOverride>,
            Option<&TemporalJitter>,
        ),
        Without<DeferredPrepass>,
    >,
    previous: Query<Entity, With<CapView>>,
    mut buffers: Local<HashMap<u64, GeometryBuffer>>,
    mut pipelines: Local<HashMap<CapPipelineKey, CapPipelines>>,
    mut uniforms: Local<DynamicUniformBuffer<CapUniform>>,
) {
    let mut retained = HashSet::new();
    let mut used = HashSet::new();
    uniforms.clear();

    if candidates.occurrences.is_empty() {
        buffers.clear();
    }

    let (Some(mesh_pipeline), Some(view_key_cache)) =
        (mesh_pipeline.as_deref(), view_key_cache.as_deref())
    else {
        for entity in &previous {
            commands.entity(entity).remove::<CapView>();
        }
        return;
    };

    let supports_unclipped_depth = gpu
        .device
        .features()
        .contains(WgpuFeatures::DEPTH_CLIP_CONTROL);
    let mut pending_views = Vec::new();

    for (entity, view, camera, target, depth, resolution, temporal_jitter) in &views {
        if candidates.camera.map(MainEntity::from) != Some(view.retained_view_entity.main_entity)
            || candidates.occurrences.is_empty()
        {
            continue;
        }
        let texture = depth.texture();
        let sample_count = texture.sample_count();
        let size = texture.size();
        let output = target
            .sampled_main_texture()
            .unwrap_or_else(|| target.main_texture());
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if !matches!(sample_count, 1 | 4)
            || output.sample_count() != sample_count
            || output.size() != size
            || size.width == 0
            || size.height == 0
            || size.width > limit
            || size.height > limit
            || size.depth_or_array_layers != 1
        {
            continue;
        }
        let Some(&view_key) = view_key_cache.get(&view.retained_view_entity) else {
            continue;
        };
        if view_key.msaa_samples() != sample_count
            || view_key.contains(MeshPipelineKey::DEFERRED_PREPASS)
        {
            continue;
        }
        let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
        let target_size = UVec2::new(size.width, size.height);
        let (origin, extent) = viewport.as_ref().map_or((UVec2::ZERO, target_size), |v| {
            (v.physical_position, v.physical_size)
        });
        if extent.min_element() == 0 || origin.saturating_add(extent).cmpgt(target_size).any() {
            continue;
        }
        let mut clip_from_view = view.clip_from_view;
        if let Some(temporal_jitter) = temporal_jitter {
            temporal_jitter.jitter_projection(&mut clip_from_view, extent.as_vec2());
        }
        let clip_from_world = if temporal_jitter.is_some() {
            clip_from_view * view.world_from_view.to_matrix().inverse()
        } else {
            view.clip_from_world
                .unwrap_or_else(|| clip_from_view * view.world_from_view.to_matrix().inverse())
        };
        let world_from_clip = clip_from_world.inverse();
        if !clip_from_world.is_finite() || !world_from_clip.is_finite() {
            continue;
        }
        let is_orthographic = view.clip_from_view.w_axis.w == 1.0;

        let pipeline_key = CapPipelineKey {
            color_format: target.main_texture_format(),
            depth_format: texture.format(),
            sample_count,
            view_key,
            unclipped_depth: supports_unclipped_depth,
        };
        let cap_pipelines = pipelines
            .entry(pipeline_key)
            .or_insert_with(|| CapPipelines::new(&gpu.cache, mesh_pipeline, pipeline_key))
            .clone();

        let viewport_uniform = Vec4::new(
            origin.x as f32,
            origin.y as f32,
            extent.x as f32,
            extent.y as f32,
        );

        let mut jobs = Vec::new();
        for occurrence in &candidates.occurrences {
            if occurrence.cap_planes.is_empty() {
                continue;
            }
            if !depth_range_qualified(
                occurrence,
                clip_from_world,
                is_orthographic,
                supports_unclipped_depth,
            ) {
                continue;
            }
            let Some(scissor) = compute_scissor_rect(occurrence, clip_from_world, origin, extent)
            else {
                continue;
            };
            used.insert(occurrence.geometry_id);
            let recreate = buffers
                .get(&occurrence.geometry_id)
                .is_none_or(|old| !Arc::ptr_eq(&old.source, &occurrence.geometry));
            if recreate {
                let mut bytes = Vec::with_capacity(occurrence.geometry.vertices.len() * 12);
                for position in &occurrence.geometry.vertices {
                    for value in position {
                        bytes.extend_from_slice(&value.to_le_bytes());
                    }
                }
                let buffer = gpu.device.create_buffer_with_data(&BufferInitDescriptor {
                    label: Some("section_cap_source_triangles"),
                    contents: &bytes,
                    usage: BufferUsages::VERTEX,
                });
                buffers.insert(
                    occurrence.geometry_id,
                    GeometryBuffer {
                        source: occurrence.geometry.clone(),
                        buffer,
                        vertices: occurrence.geometry.vertices.len() as u32,
                    },
                );
            }
            let Some(buffer) = buffers.get(&occurrence.geometry_id) else {
                continue;
            };
            let mut planes = [Vec4::ZERO; 12];
            if occurrence.planes.len() > planes.len() {
                continue;
            }
            planes[..occurrence.planes.len()].copy_from_slice(&occurrence.planes);
            for &plane in &occurrence.cap_planes {
                if jobs.len() >= MAX_CAP_JOBS {
                    break;
                }
                let uniform_offset = uniforms.push(&CapUniform {
                    clip_from_world,
                    world_from_clip,
                    world_from_local: occurrence.world_from_local,
                    viewport: viewport_uniform,
                    plane,
                    planes,
                    base_color: occurrence.material.base_color,
                    emissive: occurrence.material.emissive,
                    reflectance_roughness: occurrence
                        .material
                        .reflectance
                        .extend(occurrence.material.perceptual_roughness),
                    metallic: occurrence.material.metallic,
                    plane_count: occurrence.planes.len() as u32,
                    material_flags: occurrence.material.flags,
                    _padding: 0,
                });
                jobs.push(CapJob {
                    buffer: buffer.buffer.clone(),
                    vertices: buffer.vertices,
                    uniform_offset,
                    scissor,
                });
            }
            if jobs.len() >= MAX_CAP_JOBS {
                break;
            }
        }
        if jobs.is_empty() {
            continue;
        }

        let stencil = gpu.textures.get(
            &gpu.device,
            TextureDescriptor {
                label: Some("section_cap_stencil"),
                size,
                mip_level_count: 1,
                sample_count,
                dimension: TextureDimension::D2,
                format: STENCIL_FORMAT,
                usage: TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        );
        let mask = gpu.textures.get(
            &gpu.device,
            TextureDescriptor {
                label: Some("section_cap_mask"),
                size,
                mip_level_count: 1,
                sample_count,
                dimension: TextureDimension::D2,
                format: MASK_FORMAT,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        pending_views.push(PendingCapView {
            entity,
            stencil,
            mask,
            pipelines: cap_pipelines,
            viewport,
            jobs,
        });
    }

    if !pending_views.is_empty() {
        uniforms.write_buffer(&gpu.device, &gpu.queue);
        if let Some(uniform_binding) = uniforms.binding() {
            for pending in pending_views {
                let stencil_uniform = gpu.device.create_bind_group(
                    "section_cap_uniform",
                    &gpu.cache
                        .get_bind_group_layout(&pending.pipelines.stencil_uniform),
                    &BindGroupEntries::sequential((uniform_binding.clone(),)),
                );
                let composite_binding = gpu.device.create_bind_group(
                    "section_cap_composite",
                    &gpu.cache
                        .get_bind_group_layout(&pending.pipelines.composite_binding),
                    &BindGroupEntries::sequential((
                        uniform_binding.clone(),
                        &pending.mask.default_view,
                    )),
                );
                retained.insert(pending.entity);
                commands.entity(pending.entity).insert(CapView {
                    stencil: pending.stencil,
                    mask: pending.mask,
                    pipelines: pending.pipelines,
                    stencil_uniform,
                    composite_binding,
                    viewport: pending.viewport,
                    jobs: pending.jobs,
                });
            }
        }
    }

    for entity in &previous {
        if !retained.contains(&entity) {
            commands.entity(entity).remove::<CapView>();
        }
    }
    buffers.retain(|id, _| used.contains(id));
}

fn corners(occurrence: &Occurrence) -> impl Iterator<Item = Vec3> + '_ {
    (0..8).map(move |i| {
        occurrence.world_from_local.transform_point3(Vec3::new(
            if i & 1 == 0 {
                occurrence.geometry.min.x
            } else {
                occurrence.geometry.max.x
            },
            if i & 2 == 0 {
                occurrence.geometry.min.y
            } else {
                occurrence.geometry.max.y
            },
            if i & 4 == 0 {
                occurrence.geometry.min.z
            } else {
                occurrence.geometry.max.z
            },
        ))
    })
}

/// Behind-plane reverse-Z stencil counting evaluates strictly behind the visible
/// cut plane (`depth_tri < depth_plane < 1.0`), so near-plane crossings do not
/// lose behind-plane winding. Guard only finite orthographic far-plane clipping
/// when hardware depth clamping (`DEPTH_CLIP_CONTROL`) is unavailable.
pub(super) fn depth_range_qualified(
    occurrence: &Occurrence,
    clip_from_world: Mat4,
    is_orthographic: bool,
    unclipped_depth: bool,
) -> bool {
    if unclipped_depth || !is_orthographic {
        return corners(occurrence).all(|point| point.is_finite());
    }
    corners(occurrence).all(|point| {
        let clip = clip_from_world * point.extend(1.0);
        clip.is_finite() && clip.z > 0.0
    })
}

/// Computes a viewport-clamped 2-pixel-padded scissor rect from the projected
/// world AABB, falling back to the full viewport when any corner crosses the
/// near plane and returning `None` when the occurrence projects entirely outside.
pub(super) fn compute_scissor_rect(
    occurrence: &Occurrence,
    clip_from_world: Mat4,
    origin: UVec2,
    extent: UVec2,
) -> Option<ScissorRect> {
    let full = ScissorRect {
        x: origin.x,
        y: origin.y,
        width: extent.x,
        height: extent.y,
    };
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for point in corners(occurrence) {
        let clip = clip_from_world * point.extend(1.0);
        if !clip.is_finite() || clip.w <= 1.0e-6 || clip.z >= clip.w {
            return Some(full);
        }
        let ndc_x = clip.x / clip.w;
        let ndc_y = clip.y / clip.w;
        let sx = origin.x as f32 + (ndc_x * 0.5 + 0.5) * extent.x as f32;
        let sy = origin.y as f32 + (0.5 - ndc_y * 0.5) * extent.y as f32;
        min_x = min_x.min(sx);
        min_y = min_y.min(sy);
        max_x = max_x.max(sx);
        max_y = max_y.max(sy);
    }
    let vp_min_x = origin.x as f32;
    let vp_min_y = origin.y as f32;
    let vp_max_x = (origin.x + extent.x) as f32;
    let vp_max_y = (origin.y + extent.y) as f32;

    let x0 = (min_x.floor() - 2.0).max(vp_min_x);
    let y0 = (min_y.floor() - 2.0).max(vp_min_y);
    let x1 = (max_x.ceil() + 2.0).min(vp_max_x);
    let y1 = (max_y.ceil() + 2.0).min(vp_max_y);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let x = x0 as u32;
    let y = y0 as u32;
    let width = (x1 as u32).saturating_sub(x);
    let height = (y1 as u32).saturating_sub(y);
    (width > 0 && height > 0).then_some(ScissorRect {
        x,
        y,
        width,
        height,
    })
}

pub(super) fn render_caps(
    view: ViewQuery<(
        &ViewTarget,
        &ViewDepthStencilTexture,
        &MeshViewBindGroup,
        &CapView,
    )>,
    cache: Res<PipelineCache>,
    mut context: RenderContext,
) {
    let (target, depth, mesh_view, resources) = view.into_inner();
    let (Some(seed), Some(count), Some(mask), Some(composite)) = (
        cache.get_render_pipeline(resources.pipelines.seed),
        cache.get_render_pipeline(resources.pipelines.count),
        cache.get_render_pipeline(resources.pipelines.mask),
        cache.get_render_pipeline(resources.pipelines.composite),
    ) else {
        return;
    };
    let job_count = resources.jobs.len();
    for (job_index, job) in resources.jobs.iter().enumerate() {
        // Independent candidate+plane stencil clear. Seed the cap depth, then
        // count original front/back faces behind it using reverse-Z Less.
        let mut pass = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("section_cap_winding"),
            color_attachments: &[],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &resources.stencil.default_view,
                depth_ops: Some(Operations {
                    load: LoadOp::Clear(0.0),
                    store: StoreOp::Store,
                }),
                stencil_ops: Some(Operations {
                    load: LoadOp::Clear(0),
                    store: StoreOp::Store,
                }),
            }),
            ..default()
        });
        if let Some(viewport) = &resources.viewport {
            pass.set_camera_viewport(viewport);
        }
        pass.set_scissor_rect(
            job.scissor.x,
            job.scissor.y,
            job.scissor.width,
            job.scissor.height,
        );
        pass.set_render_pipeline(seed);
        pass.set_bind_group(0, &resources.stencil_uniform, &[job.uniform_offset]);
        pass.draw(0..3, 0..1);
        pass.set_render_pipeline(count);
        pass.set_bind_group(0, &resources.stencil_uniform, &[job.uniform_offset]);
        pass.set_vertex_buffer(0, job.buffer.slice(..));
        pass.draw(0..job.vertices, 0..1);
        drop(pass);

        let mut pass = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("section_cap_nonzero_mask"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &resources.mask.default_view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(default()),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &resources.stencil.default_view,
                depth_ops: None,
                stencil_ops: Some(Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                }),
            }),
            ..default()
        });
        if let Some(viewport) = &resources.viewport {
            pass.set_camera_viewport(viewport);
        }
        pass.set_scissor_rect(
            job.scissor.x,
            job.scissor.y,
            job.scissor.width,
            job.scissor.height,
        );
        pass.set_render_pipeline(mask);
        pass.set_bind_group(0, &resources.stencil_uniform, &[job.uniform_offset]);
        pass.draw(0..3, 0..1);
        drop(pass);

        // Composite per-sample PBR shaded cap faces directly against Bevy's real
        // scene color and reverse-Z depth targets. Resolve 4x MSAA only once on
        // the final job so intermediate scissored jobs do not trigger full-screen resolves.
        let mut color_attachment = target.get_color_attachment();
        if job_index + 1 < job_count {
            color_attachment.resolve_target = None;
        }
        let mut pass = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("section_cap_composite"),
            color_attachments: &[Some(color_attachment)],
            depth_stencil_attachment: Some(depth.get_attachment(StoreOp::Store)),
            ..default()
        });
        if let Some(viewport) = &resources.viewport {
            pass.set_camera_viewport(viewport);
        }
        pass.set_scissor_rect(
            job.scissor.x,
            job.scissor.y,
            job.scissor.width,
            job.scissor.height,
        );
        pass.set_render_pipeline(composite);
        pass.set_bind_group(0, &mesh_view.main, &mesh_view.main_offsets);
        pass.set_bind_group(1, &mesh_view.binding_array, &[]);
        pass.set_bind_group(2, &resources.composite_binding, &[job.uniform_offset]);
        pass.draw(0..3, 0..1);
    }
}
