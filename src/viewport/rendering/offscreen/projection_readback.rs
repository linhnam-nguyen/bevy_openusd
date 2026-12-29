//! Positive GPU completion of the current Project's initial offscreen projection.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bevy::asset::{AssetId, UntypedAssetId};
use bevy::camera::{Camera, NormalizedRenderTarget, RenderTarget};
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::mesh::{Mesh, Mesh3d};
use bevy::pbr::{
    MeshMaterial3d, PreparedMaterial, RenderMaterialInstances, RenderMeshInstances,
    SpecializedMaterialPipelineCache, StandardMaterial,
};
use bevy::prelude::{
    App, Entity, Image, Last, Local, NonSend, Or, Query, Res, ResMut, Resource, Update, With, World,
};
use bevy::render::camera::ExtractedCamera;
use bevy::render::erased_render_asset::ErasedRenderAssets;
use bevy::render::mesh::RenderMesh;
use bevy::render::mesh::allocator::MeshAllocator;
use bevy::render::render_asset::RenderAssets;
use bevy::render::render_resource::{
    BufferDescriptor, BufferUsages, CachedPipelineState, CommandEncoderDescriptor, Extent3d,
    MapMode, PipelineCache,
    TexelCopyBufferInfo, TexelCopyBufferLayout, TextureFormat,
};
use bevy::render::renderer::{RenderDevice, RenderQueue};
use bevy::render::texture::GpuImage;
use bevy::render::view::{ExtractedView, RenderVisibleEntities, ViewTarget};
use bevy::render::{Extract, ExtractSchedule, Render, RenderApp, RenderSystems};
use usd_bevy::{
    LiveStage, ProgressiveProjectionState, ProjectionReadiness, UsdMeshSubsetPart, UsdPrimRef,
};
use viewport_protocol::InitialGpuProjection;

use super::OffscreenTarget;
use crate::viewport::navigation::camera::ArcballCamera;
use crate::viewport::rendering::residency::activation_preview::{
    WarmPreviewMesh, WarmScenePreview,
};
use crate::viewport::rendering::residency::{SceneResidencyOccurrence, VisualStreamingHealth};
use crate::viewport::stage::{StageHandle, StageInfo};

/// Time allowed for a rendered receipt once the CPU-side initial projection is ready.
const GPU_RECEIPT_TIMEOUT: Duration = Duration::from_secs(30);
const PREPARATION_STALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PreparationProgress {
    session: Option<u64>,
    readiness: ProjectionReadiness,
    planned: u64,
    completed: usize,
    total: usize,
    awaiting_payloads: bool,
}

#[derive(Default)]
struct PreparationWatchdog {
    observation: Option<(u64, Option<PreparationProgress>, Instant)>,
}

impl PreparationWatchdog {
    fn stalled(&mut self, activation: u64, progress: Option<PreparationProgress>, now: Instant) -> bool {
        match self.observation {
            Some((previous, observed, since)) if previous == activation && observed == progress => {
                now.saturating_duration_since(since) >= PREPARATION_STALL_TIMEOUT
            }
            _ => {
                self.observation = Some((activation, progress, now));
                false
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProjectionIdentity {
    activation: u64,
    stage_session: u64,
    stage_revision: u64,
    projection: u64,
    target: u64,
}

#[derive(Default)]
struct CurrentReadback {
    identity: Option<ProjectionIdentity>,
    completion: Option<InitialGpuProjection>,
}

#[derive(Clone, Default, Resource)]
struct ProjectionReadback(Arc<Mutex<CurrentReadback>>);

#[derive(Default, Resource, Clone)]
struct PreviewReadback(ProjectionReadback);

impl ProjectionReadback {
    fn observe(&self, identity: ProjectionIdentity) {
        let Ok(mut current) = self.0.lock() else {
            return;
        };
        if current.identity != Some(identity) {
            current.identity = Some(identity);
            current.completion = None;
        }
    }

    fn status(&self, identity: ProjectionIdentity) -> InitialGpuProjection {
        let Ok(current) = self.0.lock() else {
            return InitialGpuProjection::Failed {
                message: "Initial GPU projection receipt is unavailable.".to_owned(),
            };
        };
        if current.identity == Some(identity) {
            current
                .completion
                .clone()
                .unwrap_or(InitialGpuProjection::Pending)
        } else {
            InitialGpuProjection::Pending
        }
    }

    fn reset(&self) {
        if let Ok(mut current) = self.0.lock() {
            *current = CurrentReadback::default();
        }
    }

    fn complete(&self, identity: ProjectionIdentity) {
        self.finish(identity, InitialGpuProjection::Complete);
    }

    fn finish(&self, identity: ProjectionIdentity, status: InitialGpuProjection) {
        let Ok(mut current) = self.0.lock() else {
            return;
        };
        if current.identity == Some(identity) && current.completion.is_none() {
            current.completion = Some(status);
        }
    }

    fn is_complete(&self, identity: ProjectionIdentity) -> bool {
        self.status(identity) == InitialGpuProjection::Complete
    }
}

#[derive(Default, Resource)]
struct ExtractedProjection {
    identity: Option<ProjectionIdentity>,
    output: Option<AssetId<Image>>,
    camera: Option<Entity>,
    preview: bool,
    assets: HashMap<Entity, ProjectionAsset>,
}

struct ProjectionAsset {
    mesh: AssetId<Mesh>,
    material: Option<UntypedAssetId>,
}

#[derive(Default)]
struct ReceiptWaitLog {
    identity: Option<ProjectionIdentity>,
    reasons: HashSet<&'static str>,
}

impl ReceiptWaitLog {
    fn first(&mut self, identity: ProjectionIdentity, reason: &'static str) -> bool {
        if self.identity != Some(identity) {
            self.identity = Some(identity);
            self.reasons.clear();
        }
        self.reasons.insert(reason)
    }

    fn waiting(&mut self, identity: ProjectionIdentity, reason: &'static str) {
        if self.first(identity, reason) {
            bevy::log::info!(generation = identity.activation, ?identity, reason,
                "[project-loading] gpu_receipt_waiting");
        }
    }
}

#[derive(Default, Resource)]
struct ProjectionCaptureRequest {
    identity: Option<ProjectionIdentity>,
    preview_camera: Option<Entity>,
}

#[derive(Default, Resource)]
struct InitialReadinessLog {
    activation: Option<u64>,
    first_frame: bool,
    projection: bool,
    residency: bool,
}

impl InitialReadinessLog {
    fn select(&mut self, activation: u64) {
        if self.activation != Some(activation) {
            *self = Self {
                activation: Some(activation),
                ..Default::default()
            };
        }
    }

    fn first_frame(&mut self, activation: u64, source: &'static str) {
        self.select(activation);
        if !self.first_frame {
            self.first_frame = true;
            bevy::log::info!(generation = activation, source, "[project-loading] FirstFrameReady");
        }
    }
}

pub(crate) fn install(app: &mut App) {
    let receipt = ProjectionReadback::default();
    let preview_receipt = PreviewReadback::default();
    let native = app.world().contains_resource::<crate::app::hosts::native::NativePresentation>();
    let Some(render) = app.get_sub_app_mut(RenderApp) else {
        return;
    };
    if native {
        render.insert_resource(crate::app::hosts::native::NativePresentation);
    }
    render
        .insert_resource(receipt.clone())
        .insert_resource(preview_receipt.clone())
        .init_resource::<ExtractedProjection>()
        .add_systems(ExtractSchedule, extract_projection)
        .add_systems(
            Render,
            submit_projection_readback.in_set(RenderSystems::Cleanup),
        );
    app.insert_resource(receipt)
        .insert_resource(preview_receipt)
        .init_resource::<ProjectionCaptureRequest>()
        .init_resource::<InitialReadinessLog>()
        .add_systems(
            Update,
            observe_projection
                .before(crate::viewport::ViewportFrameSet::PublishStageLoadState)
                .after(usd_bevy::LiveStageSet::Project),
        )
        .add_systems(Last, observe_projection);
}

fn preview_identity(preview: &WarmScenePreview, target: &OffscreenTarget) -> ProjectionIdentity {
    ProjectionIdentity {
        activation: preview.activation,
        stage_session: 0,
        stage_revision: 0,
        projection: preview.camera.to_bits(),
        target: target.generation,
    }
}

pub(crate) fn completed_preview(world: &World, activation: u64) -> bool {
    world
        .get_resource::<WarmScenePreview>()
        .zip(world.get_resource::<OffscreenTarget>())
        .zip(world.get_resource::<PreviewReadback>())
        .is_some_and(|((preview, target), receipt)| {
            preview.activation == activation
                && receipt.0.is_complete(preview_identity(preview, target))
        })
}

pub(crate) fn log_completed_preview(world: &mut World, activation: u64) {
    if completed_preview(world, activation)
        && let Some(mut log) = world.get_resource_mut::<InitialReadinessLog>()
    {
        log.first_frame(activation, "cache_preview");
    }
}

fn observe_projection(
    stage: Option<NonSend<LiveStage>>,
    stage_handle: Option<Res<StageHandle>>,
    projection: Option<Res<ProgressiveProjectionState>>,
    target: Option<Res<OffscreenTarget>>,
    health: Option<Res<VisualStreamingHealth>>,
    receipt: Res<ProjectionReadback>,
    preview: Option<Res<WarmScenePreview>>,
    preview_receipt: Res<PreviewReadback>,
    stage_info: Option<ResMut<StageInfo>>,
    mut capture: ResMut<ProjectionCaptureRequest>,
    mut started: Local<Option<(ProjectionIdentity, Instant)>>,
    mut preparation: Local<PreparationWatchdog>,
    mut readiness_log: ResMut<InitialReadinessLog>,
) {
    // Every observation owns the next capture request, including early exits.
    *capture = ProjectionCaptureRequest::default();
    if let (Some(preview), Some(target)) = (preview.as_deref(), target.as_deref()) {
        let identity = preview_identity(preview, target);
        preview_receipt.0.observe(identity);
        if preview_receipt.0.is_complete(identity) {
            readiness_log.first_frame(identity.activation, "cache_preview");
        }
        capture.identity = (preview_receipt.0.status(identity) == InitialGpuProjection::Pending)
            .then_some(identity);
        capture.preview_camera = Some(preview.camera);
        return;
    }
    preview_receipt.0.reset();
    let Some(mut stage_info) = stage_info else {
        receipt.reset();
        *started = None;
        *preparation = PreparationWatchdog::default();
        return;
    };
    if stage_info.activation_generation == 0 {
        stage_info.initial_gpu_projection = None;
        receipt.reset();
        *started = None;
        *preparation = PreparationWatchdog::default();
        return;
    }
    // Stage installation owns the initial result. Later projection revisions,
    // residency changes and target resizes are not new Project activations.
    // Only a pending activation may replace its in-flight receipt identity.
    if !matches!(
        stage_info.initial_gpu_projection.as_ref(),
        Some(InitialGpuProjection::Pending)
    ) {
        *started = None;
        *preparation = PreparationWatchdog::default();
        return;
    }
    let (Some(stage), Some(projection), Some(target)) = (stage, projection, target) else {
        receipt.reset();
        *started = None;
        if preparation.stalled(stage_info.activation_generation, None, Instant::now()) {
            stage_info.initial_gpu_projection = Some(InitialGpuProjection::Failed {
                message: "Initial projection prerequisites did not become available.".to_owned(),
            });
        }
        return;
    };
    let current_projection = projection.session_id() == Some(stage.session_id());
    let (stage_session, stage_revision) = stage.stage_identity();
    let identity = ProjectionIdentity {
        activation: stage_info.activation_generation,
        stage_session,
        stage_revision,
        projection: projection.generation(),
        target: target.generation,
    };
    receipt.observe(identity);
    let error = stage_handle
        .as_deref()
        .and_then(|stage| stage.error.as_deref())
        .or_else(|| {
            current_projection
                .then(|| projection.last_error())
                .flatten()
        });
    let can_capture = error.is_none()
        && current_projection
        && projection.readiness() == ProjectionReadiness::Ready
        && projection.native_instance_dependencies_ready()
        && !health
            .as_deref()
            .is_some_and(|health| health.awaiting_payloads);
    readiness_log.select(identity.activation);
    if !readiness_log.projection
        && error.is_none()
        && current_projection
        && projection.readiness() == ProjectionReadiness::Ready
        && projection.native_instance_dependencies_ready()
    {
        readiness_log.projection = true;
        bevy::log::info!(generation = identity.activation, "[project-loading] ProjectionReady");
    }
    let status = if let Some(error) = error {
        InitialGpuProjection::Failed {
            message: error.to_owned(),
        }
    } else if current_projection && projection.readiness() == ProjectionReadiness::Failed {
        InitialGpuProjection::Failed {
            message: "Initial CPU projection failed.".to_owned(),
        }
    } else if can_capture {
        *preparation = PreparationWatchdog::default();
        let started = match *started {
            Some((admitted, at)) if admitted == identity => at,
            _ => {
                let now = Instant::now();
                *started = Some((identity, now));
                now
            }
        };
        let status = receipt.status(identity);
        if status == InitialGpuProjection::Pending && started.elapsed() >= GPU_RECEIPT_TIMEOUT {
            receipt.finish(
                identity,
                InitialGpuProjection::Failed {
                    message: "The renderer did not complete the initial GPU projection.".to_owned(),
                },
            );
            receipt.status(identity)
        } else {
            status
        }
    } else {
        *started = None;
        let progress = PreparationProgress {
            session: projection.session_id(),
            readiness: projection.readiness(),
            planned: projection.planning_work_items(),
            completed: projection.completed(),
            total: projection.total(),
            awaiting_payloads: health.as_deref().is_some_and(|health| health.awaiting_payloads),
        };
        if preparation.stalled(stage_info.activation_generation, Some(progress), Instant::now()) {
            InitialGpuProjection::Failed {
                message: "Initial projection preparation stopped progressing before GPU capture.".to_owned(),
            }
        } else {
            InitialGpuProjection::Pending
        }
    };
    capture.identity = (can_capture && status == InitialGpuProjection::Pending).then_some(identity);
    if can_capture && status == InitialGpuProjection::Complete {
        readiness_log.first_frame(identity.activation, "canonical");
        if !readiness_log.residency && health.as_deref().is_none_or(|health| !health.incomplete) {
            readiness_log.residency = true;
            bevy::log::info!(generation = identity.activation, "[project-loading] ResidencySettled");
        }
    }
    // Pending is already installed. Latch only the first terminal result.
    if status != InitialGpuProjection::Pending {
        stage_info.initial_gpu_projection = Some(status);
    }
}

fn extract_projection(
    capture: Extract<Res<ProjectionCaptureRequest>>,
    target: Extract<Option<Res<OffscreenTarget>>>,
    cameras: Extract<Query<(Entity, &Camera, &RenderTarget), With<ArcballCamera>>>,
    geometry: Extract<
        Query<
            (
                Entity,
                &Mesh3d,
                Option<&MeshMaterial3d<StandardMaterial>>,
                Option<&WarmPreviewMesh>,
            ),
            Or<(
                With<UsdPrimRef>,
                With<UsdMeshSubsetPart>,
                With<SceneResidencyOccurrence>,
                With<WarmPreviewMesh>,
            )>,
        >,
    >,
    mut input: ResMut<ExtractedProjection>,
) {
    input.identity = None;
    let (Some(identity), Some(target)) = (capture.identity, target.as_deref()) else {
        return;
    };
    input.identity = Some(identity);
    input.output = Some(target.image_handle.id());
    input.preview = capture.preview_camera.is_some();
    input.camera = capture.preview_camera.or_else(|| {
        cameras.iter().find_map(|(entity, camera, render_target)| {
            (camera.is_active && render_target.as_image() == Some(&target.image_handle))
                .then_some(entity)
        })
    });
    input.assets.clear();
    for (entity, mesh, material, preview) in &geometry {
        if input.preview == preview.is_some() {
            input.assets.insert(entity, ProjectionAsset {
                mesh: mesh.id(),
                material: material.map(|material| material.id().untyped()),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn submit_projection_readback(
    native: Option<Res<crate::app::hosts::native::NativePresentation>>,
    input: Res<ExtractedProjection>,
    receipt: Res<ProjectionReadback>,
    preview_receipt: Res<PreviewReadback>,
    views: Query<(
        &ExtractedCamera,
        &ViewTarget,
        &ExtractedView,
        &RenderVisibleEntities,
    )>,
    images: Res<RenderAssets<GpuImage>>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocations: Res<MeshAllocator>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    mesh_instances: Res<RenderMeshInstances>,
    material_instances: Res<RenderMaterialInstances>,
    pipelines: (Res<PipelineCache>, Res<SpecializedMaterialPipelineCache>),
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    mut submitted: Local<Option<ProjectionIdentity>>,
    mut waits: Local<ReceiptWaitLog>,
) {
    let Some(identity) = input.identity else { return; };
    let (Some(output), Some(owner_camera)) = (input.output, input.camera) else {
        waits.waiting(identity, "missing_output_or_active_camera");
        return;
    };
    let receipt = if input.preview {
        &preview_receipt.0
    } else {
        &receipt
    };
    if receipt.is_complete(identity) {
        return;
    }
    if *submitted == Some(identity) {
        waits.waiting(identity, "map_callback_pending");
        return;
    }
    // A first-frame receipt concerns the selected camera, not every mesh in
    // the composed namespace (hidden, culled and non-resident assets included).
    let mut matched_view = false;
    let mut output_written = false;
    let mut preview_has_geometry = false;
    for (camera, view_target, view, visible) in &views {
        if !matches!(&camera.target, Some(NormalizedRenderTarget::Image(image)) if image.handle.id() == output)
            || view.retained_view_entity.main_entity.id() != owner_camera
        {
            continue;
        }
        matched_view = true;
        output_written |= view_target.needs_present();
        let Some(visible) = visible.get::<Mesh3d>() else {
            continue;
        };
        let view_pipelines = pipelines.1.get(&view.retained_view_entity);
        let entities = visible
            .entities_cpu_culling
            .iter()
            .map(|(_, entity)| entity)
            .chain(visible.entities_gpu_culling.keys());
        for entity in entities {
            // The render world's visible set is scoped to the current view.
            // Ignore overlays and other non-projection entities, but do not
            // mistake a not-yet-extracted standard material for a custom draw.
            let Some(asset) = input.assets.get(&entity.id()) else {
                continue;
            };
            let Some(expected_material) = asset.material else {
                continue;
            };
            let Some(material) = material_instances.instances.get(entity) else {
                waits.waiting(identity, "visible_material_instance_pending");
                return;
            };
            if material.asset_id != expected_material || materials.get(expected_material).is_none() {
                waits.waiting(identity, "visible_material_pending");
                return;
            }
            let Some(mesh) = mesh_instances.render_mesh_queue_data(*entity) else {
                waits.waiting(identity, "visible_mesh_instance_pending");
                return;
            };
            let mesh_id = mesh.mesh_asset_id();
            if mesh_id != asset.mesh {
                waits.waiting(identity, "visible_mesh_identity_pending");
                return;
            }
            let Some(render_mesh) = meshes.get(mesh_id) else {
                waits.waiting(identity, "visible_mesh_pending");
                return;
            };
            if allocations.mesh_vertex_slice(&mesh_id).is_none()
                || (render_mesh.indexed() && allocations.mesh_index_slice(&mesh_id).is_none())
            {
                waits.waiting(identity, "visible_mesh_allocation_pending");
                return;
            }
            let Some(pipeline) = view_pipelines.and_then(|view| view.get(entity)).copied() else {
                waits.waiting(identity, "visible_pipeline_specialization_missing");
                return;
            };
            match pipelines.0.get_render_pipeline_state(pipeline) {
                CachedPipelineState::Ok(_) => {}
                CachedPipelineState::Queued | CachedPipelineState::Creating(_) => {
                    waits.waiting(identity, "visible_pipeline_compiling");
                    return;
                }
                CachedPipelineState::Err(error) => {
                    if waits.first(identity, "visible_pipeline_failed") {
                        bevy::log::warn!(generation = identity.activation, ?identity, ?pipeline, ?error,
                            reason = "visible_pipeline_failed", "[project-loading] gpu_receipt_waiting");
                    }
                    return;
                }
            }
            preview_has_geometry = true;
        }
    }
    if !matched_view {
        waits.waiting(identity, "matching_render_view_pending");
        return;
    }
    if !output_written {
        waits.waiting(identity, "view_output_not_presented");
        return;
    }
    if input.preview && !preview_has_geometry {
        waits.waiting(identity, "preview_visible_geometry_pending");
        return;
    }
    let Some(image) = images.get(output) else {
        waits.waiting(identity, "offscreen_image_pending");
        return;
    };
    if image.texture_descriptor.format != TextureFormat::Rgba8UnormSrgb {
        waits.waiting(identity, "unexpected_offscreen_format");
        return;
    }

    // Native uses the same positive render-graph eligibility checks above,
    // then registers completion on the actual Bevy queue without mapping pixels.
    if native.is_some() {
        *submitted = Some(identity);
        let receipt = receipt.clone();
        queue.on_submitted_work_done(move || receipt.complete(identity));
        return;
    }

    // The render graph has written to this exact offscreen attachment. A one-texel
    // copy on the same queue gives this activation a small, independent GPU fence.
    // The texel value is immaterial and carries no claim about client presentation.
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some("initial projection readback"),
        size: 4,
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        image.texture.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: None,
                rows_per_image: None,
            },
        },
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    *submitted = Some(identity);
    bevy::log::info!(generation = identity.activation, ?identity,
        "[project-loading] gpu_receipt_submitted");

    let receipt = receipt.clone();
    let mapped = buffer.clone();
    buffer
        .slice(..)
        .map_async(MapMode::Read, move |result| match result {
            Ok(()) => {
                mapped.unmap();
                bevy::log::info!(generation = identity.activation, ?identity,
                    "[project-loading] gpu_receipt_mapped");
                receipt.complete(identity);
            }
            Err(error) => receipt.finish(
                identity,
                InitialGpuProjection::Failed {
                    message: format!("Initial GPU projection readback failed: {error}"),
                },
            ),
        });
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/rendering/offscreen/projection_readback_tests.rs"]
mod tests;
