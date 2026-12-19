//! Per-view stencil resources and ordered cap composition.
use super::{
    pipeline::{CapPipelines, CapUniform, MASK_FORMAT, STENCIL_FORMAT},
    source::{CapCandidates, Occurrence},
    topology::ClosedGeometry,
};
use bevy::asset::AssetId;
use bevy::camera::{MainPassResolutionOverride, Viewport};
use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass};
use bevy::prelude::*;
use bevy::render::Extract;
use bevy::render::camera::ExtractedCamera;
use bevy::render::render_resource::*;
use bevy::render::renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery};
use bevy::render::sync_world::MainEntity;
use bevy::render::texture::{CachedTexture, TextureCache};
use bevy::render::view::{ExtractedView, ViewDepthStencilTexture, ViewTarget};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

// A bounded initial qualification path. Never publish partial candidate coverage
// as an advertised product capability. Cap jobs are ephemeral, not USD objects.
const MAX_CAP_JOBS: usize = 256;

pub(super) fn extract_caps(mut commands: Commands, candidates: Extract<Res<CapCandidates>>) {
    commands.insert_resource((**candidates).clone());
}

pub(super) struct GeometryBuffer {
    source: Arc<ClosedGeometry>,
    buffer: Buffer,
    vertices: u32,
}
struct CapJob {
    buffer: Buffer,
    vertices: u32,
    uniform: BindGroup,
}

#[derive(Component)]
pub(super) struct CapView {
    stencil: CachedTexture,
    mask: CachedTexture,
    pipelines: CapPipelines,
    mask_binding: BindGroup,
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

pub(super) fn prepare_caps(
    mut commands: Commands,
    candidates: Res<CapCandidates>,
    mut gpu: CapGpu,
    views: Query<
        (
            Entity,
            &ExtractedView,
            &ExtractedCamera,
            &ViewTarget,
            &ViewDepthStencilTexture,
            Option<&MainPassResolutionOverride>,
            Option<&CapView>,
        ),
        (Without<DeferredPrepass>, Without<DepthPrepass>),
    >,
    previous: Query<Entity, With<CapView>>,
    mut buffers: Local<HashMap<AssetId<Mesh>, GeometryBuffer>>,
    mut pipelines: Local<HashMap<(TextureFormat, TextureFormat), CapPipelines>>,
) {
    let mut retained = HashSet::new();
    let mut used = HashSet::new();
    if candidates.occurrences.is_empty() {
        buffers.clear();
    }
    for (entity, view, camera, target, depth, resolution, _) in &views {
        if candidates.camera.map(MainEntity::from) != Some(view.retained_view_entity.main_entity)
            || candidates.occurrences.is_empty()
        {
            continue;
        }
        let texture = depth.texture();
        let size = texture.size();
        let output = target
            .sampled_main_texture()
            .unwrap_or_else(|| target.main_texture());
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if texture.sample_count() != 1
            || output.sample_count() != 1
            || output.size() != size
            || size.width == 0
            || size.height == 0
            || size.width > limit
            || size.height > limit
            || size.depth_or_array_layers != 1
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
        let clip_from_world = view
            .clip_from_world
            .unwrap_or_else(|| view.clip_from_view * view.world_from_view.to_matrix().inverse());
        let world_from_clip = clip_from_world.inverse();
        if !clip_from_world.is_finite() || !world_from_clip.is_finite() {
            continue;
        }
        let pipelines = pipelines
            .entry((target.main_texture_format(), texture.format()))
            .or_insert_with(|| {
                CapPipelines::new(&gpu.cache, target.main_texture_format(), texture.format())
            })
            .clone();
        let mut jobs = Vec::new();
        let viewport_uniform = Vec4::new(
            origin.x as f32,
            origin.y as f32,
            extent.x as f32,
            extent.y as f32,
        );
        for occurrence in &candidates.occurrences {
            if !depth_range_qualified(occurrence, clip_from_world) {
                continue;
            }
            used.insert(occurrence.mesh_id);
            let recreate = buffers
                .get(&occurrence.mesh_id)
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
                    occurrence.mesh_id,
                    GeometryBuffer {
                        source: occurrence.geometry.clone(),
                        buffer,
                        vertices: occurrence.geometry.vertices.len() as u32,
                    },
                );
            }
            let Some(buffer) = buffers.get(&occurrence.mesh_id) else {
                continue;
            };
            let mut planes = [Vec4::ZERO; 12];
            if occurrence.planes.len() > planes.len() {
                continue;
            }
            planes[..occurrence.planes.len()].copy_from_slice(&occurrence.planes);
            for &plane in &occurrence.planes {
                if !straddles(occurrence, plane) {
                    continue;
                }
                let mut uniform = UniformBuffer::from(CapUniform {
                    clip_from_world,
                    world_from_clip,
                    world_from_local: occurrence.world_from_local,
                    viewport: viewport_uniform,
                    plane,
                    planes,
                    color: occurrence.color,
                    plane_count: occurrence.planes.len() as u32,
                });
                uniform.write_buffer(&gpu.device, &gpu.queue);
                let Some(binding) = uniform.binding() else {
                    continue;
                };
                let uniform = gpu.device.create_bind_group(
                    "section_cap_uniform",
                    &gpu.cache.get_bind_group_layout(&pipelines.uniform),
                    &BindGroupEntries::sequential((binding,)),
                );
                jobs.push(CapJob {
                    buffer: buffer.buffer.clone(),
                    vertices: buffer.vertices,
                    uniform,
                });
                if jobs.len() > MAX_CAP_JOBS {
                    break;
                }
            }
            if jobs.len() > MAX_CAP_JOBS {
                break;
            }
        }
        // If a frame exceeds the trial budget, leave its surfaces uncapped.
        if jobs.is_empty() || jobs.len() > MAX_CAP_JOBS {
            continue;
        }
        let stencil = gpu.textures.get(
            &gpu.device,
            TextureDescriptor {
                label: Some("section_cap_stencil"),
                size,
                mip_level_count: 1,
                sample_count: 1,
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
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: MASK_FORMAT,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let mask_binding = gpu.device.create_bind_group(
            "section_cap_mask",
            &gpu.cache.get_bind_group_layout(&pipelines.mask_binding),
            &BindGroupEntries::sequential((&mask.default_view,)),
        );
        commands.entity(entity).insert(CapView {
            stencil,
            mask,
            pipelines,
            mask_binding,
            viewport,
            jobs,
        });
        retained.insert(entity);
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
fn depth_range_qualified(occurrence: &Occurrence, matrix: Mat4) -> bool {
    // Counting needs every depth crossing behind the plane. Reject an original
    // mesh crossing either frustum depth boundary; do not infer missing winding.
    corners(occurrence).all(|point| {
        let clip = matrix * point.extend(1.0);
        clip.is_finite() && clip.w > 0.0 && clip.z > 0.0 && clip.z < clip.w
    })
}
fn straddles(occurrence: &Occurrence, plane: Vec4) -> bool {
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for point in corners(occurrence) {
        let d = plane.dot(point.extend(1.0));
        lo = lo.min(d);
        hi = hi.max(d);
    }
    lo < -1e-5 && hi > 1e-5
}

pub(super) fn render_caps(
    view: ViewQuery<(&ViewTarget, &ViewDepthStencilTexture, &CapView)>,
    cache: Res<PipelineCache>,
    mut context: RenderContext,
) {
    let (target, depth, resources) = view.into_inner();
    let (Some(seed), Some(count), Some(mask), Some(composite)) = (
        cache.get_render_pipeline(resources.pipelines.seed),
        cache.get_render_pipeline(resources.pipelines.count),
        cache.get_render_pipeline(resources.pipelines.mask),
        cache.get_render_pipeline(resources.pipelines.composite),
    ) else {
        return;
    };
    for job in &resources.jobs {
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
        pass.set_render_pipeline(seed);
        pass.set_bind_group(0, &job.uniform, &[]);
        pass.draw(0..3, 0..1);
        pass.set_render_pipeline(count);
        pass.set_bind_group(0, &job.uniform, &[]);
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
        pass.set_render_pipeline(mask);
        pass.set_bind_group(0, &job.uniform, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        // Only the cap mask is transferred to the real depth-only scene target;
        // keep ordinary depth, then depth-test and write the cap itself.
        let mut pass = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("section_cap_composite"),
            color_attachments: &[Some(target.get_color_attachment())],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &depth.attachment.texture.default_view,
                depth_ops: Some(Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..default()
        });
        if let Some(viewport) = &resources.viewport {
            pass.set_camera_viewport(viewport);
        }
        pass.set_render_pipeline(composite);
        pass.set_bind_group(0, &job.uniform, &[]);
        pass.set_bind_group(1, &resources.mask_binding, &[]);
        pass.draw(0..3, 0..1);
    }
}
