//! Renderer frame execution counters and incident observability resources.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bevy::core_pipeline::core_3d::{AlphaMask3d, Opaque3d, Transparent3d};
use bevy::pbr::{RenderMeshInstances, Shadow, Transmissive3d};
use bevy::prelude::*;
use bevy::render::mesh::{RenderMesh, RenderMeshBufferInfo};
use bevy::render::render_asset::RenderAssets;
use bevy::render::render_phase::{
    BinnedPhaseItem, BinnedRenderPhase, PhaseItemExtraIndex, SortedPhaseItem, SortedRenderPhase,
    ViewBinnedRenderPhases, ViewSortedRenderPhases,
};
use bevy::render::{Render, RenderApp, RenderSystems};
use serde::{Deserialize, Serialize};

use crate::app::cadence::RendererCadence;
use crate::app::headless::OffscreenTarget;
use crate::app::hosts::native::delivery_metrics::NativeDeliveryMetrics;
use crate::diagnostics::performance::gpu_timestamps::{GpuTimestampBridge, GpuTimestampCollector};
use crate::diagnostics::performance::render_profile::GeometryRenderPreparation;
use crate::transport::FrameReadbackCorrelation;
use crate::viewport::presentation::{DisplayToggles, EdgeOverlayStats};
use crate::viewport::rendering::governor::{
    FrameSampleCondition, GovernorFrameSample, GovernorStepOutcome, ViewQualityGovernor,
};
use crate::viewport::stage::StageInfo;

const MAX_BOUNDED_ENTITY_SCAN: usize = 16_384;
const COUNTER_SCAN_STRIDE_FRAMES: u64 = 30;
const RENDER_SUBMISSION_MAX_FRAME_AGE: u64 = 2;
const GOVERNOR_GPU_SAMPLE_MAX_FRAME_AGE: u64 = 3;

/// Measurement provenance and quality status for renderer workload counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterMeasurementStatus {
    /// Directly measured from Bevy `RenderApp` render phases after batching.
    MeasuredRenderWorld,
    /// Estimated from main-world ECS mesh entities rather than GPU draw submission.
    EstimatedMainWorld,
    /// Main-world entity scan reached its safety bound and truncated entities.
    Capped,
    /// Measurement belongs to an earlier frame or superseded scene epoch.
    Stale,
    /// Measurement is unavailable because `RenderApp` is absent or collection is disabled.
    #[default]
    Unavailable,
}

/// Epoch-tagged draw submission counters measured directly from Bevy
/// `RenderApp` render phases after mesh batching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RenderSubmissionCounters {
    pub submitted_draw_batches: u64,
    pub main_pass_draw_batches: u64,
    pub shadow_draw_batches: u64,
    pub indirect_draw_batches: u64,
    /// Render entities counted across CPU-enumerable bins and sorted phases.
    ///
    /// Bevy's `RenderMultidrawableBatchSet` does not expose per-batch-set
    /// instance counts publicly, so multidrawable indirect bins are excluded
    /// from this count whenever `includes_gpu_indirect_culling == true`.
    pub submitted_render_entities: u64,
    /// Exact submitted triangle count when every queued draw is CPU-known;
    /// `None` whenever indirect GPU-culled or non-mesh draws are present so
    /// post-GPU-cull triangle counts are never fabricated.
    pub submitted_triangles: Option<u64>,
    pub includes_gpu_indirect_culling: bool,
    pub scene_epoch: u64,
    pub render_frame_id: u64,
}

struct SharedRenderSubmissionChannel {
    dirty: AtomicBool,
    next_render_frame_id: AtomicU64,
    latest: Mutex<Option<RenderSubmissionCounters>>,
}

impl SharedRenderSubmissionChannel {
    fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            next_render_frame_id: AtomicU64::new(0),
            latest: Mutex::new(None),
        }
    }

    fn publish(&self, mut counters: RenderSubmissionCounters) {
        let frame_id = self.next_render_frame_id.fetch_add(1, Ordering::Relaxed) + 1;
        counters.render_frame_id = frame_id;
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(counters);
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn take_if_dirty(&self) -> Option<RenderSubmissionCounters> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.latest.lock().ok().and_then(|guard| *guard)
    }

    fn discard_if_dirty(&self) {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut guard) = self.latest.lock() {
            *guard = None;
        }
    }
}

#[derive(Resource, Clone)]
pub(crate) struct RenderSubmissionBridge(Arc<SharedRenderSubmissionChannel>);

impl Default for RenderSubmissionBridge {
    fn default() -> Self {
        Self(Arc::new(SharedRenderSubmissionChannel::new()))
    }
}

/// Installs consumer-gated `RenderApp` phase draw submission counters and
/// per-frame mesh upload preparation timing. Both render-world hooks short-circuit
/// on an atomic load when no telemetry consumer is enabled.
pub(crate) fn install_render_telemetry(app: &mut App) {
    super::render_profile::install(app);
    if app.world().contains_resource::<RenderSubmissionBridge>() {
        return;
    }

    let bridge = RenderSubmissionBridge::default();
    app.insert_resource(bridge.clone());

    let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
        return;
    };
    render_app.insert_resource(bridge).add_systems(
        Render,
        collect_render_submission_counters_system
            .after(RenderSystems::PrepareResourcesBatchPhases)
            .before(RenderSystems::Render),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderPassCategory {
    MainPass,
    ShadowPass,
}

#[derive(Default)]
struct PhaseSubmissionAccumulator {
    submitted_draw_batches: u64,
    main_pass_draw_batches: u64,
    shadow_draw_batches: u64,
    indirect_draw_batches: u64,
    submitted_render_entities: u64,
    triangles: u64,
    triangles_unknown: bool,
    includes_gpu_indirect_culling: bool,
}

impl PhaseSubmissionAccumulator {
    fn add_batches(&mut self, pass: RenderPassCategory, count: u64) {
        self.submitted_draw_batches = self.submitted_draw_batches.saturating_add(count);
        match pass {
            RenderPassCategory::MainPass => {
                self.main_pass_draw_batches = self.main_pass_draw_batches.saturating_add(count);
            }
            RenderPassCategory::ShadowPass => {
                self.shadow_draw_batches = self.shadow_draw_batches.saturating_add(count);
            }
        }
    }

    fn record_entity_triangles(
        &mut self,
        main_entity: bevy::render::sync_world::MainEntity,
        mesh_instances: Option<&RenderMeshInstances>,
        render_meshes: Option<&RenderAssets<RenderMesh>>,
    ) -> bool {
        let Some(queue_data) =
            mesh_instances.and_then(|instances| instances.render_mesh_queue_data(main_entity))
        else {
            self.triangles_unknown = true;
            return false;
        };
        if !self.triangles_unknown {
            if let Some(mesh) =
                render_meshes.and_then(|meshes| meshes.get(queue_data.mesh_asset_id()))
            {
                self.triangles = self
                    .triangles
                    .saturating_add(render_mesh_triangle_count(mesh));
            } else {
                self.triangles_unknown = true;
            }
        }
        true
    }

    fn finish(self, scene_epoch: u64) -> RenderSubmissionCounters {
        let submitted_triangles = (!self.triangles_unknown && !self.includes_gpu_indirect_culling)
            .then_some(self.triangles);
        RenderSubmissionCounters {
            submitted_draw_batches: self.submitted_draw_batches,
            main_pass_draw_batches: self.main_pass_draw_batches,
            shadow_draw_batches: self.shadow_draw_batches,
            indirect_draw_batches: self.indirect_draw_batches,
            submitted_render_entities: self.submitted_render_entities,
            submitted_triangles,
            includes_gpu_indirect_culling: self.includes_gpu_indirect_culling,
            scene_epoch,
            render_frame_id: 0,
        }
    }
}

fn render_mesh_triangle_count(mesh: &RenderMesh) -> u64 {
    let elem_count = match mesh.buffer_info {
        RenderMeshBufferInfo::Indexed { count, .. } => u64::from(count),
        RenderMeshBufferInfo::NonIndexed => u64::from(mesh.vertex_count),
    };
    match mesh.primitive_topology() {
        bevy::mesh::PrimitiveTopology::TriangleList => elem_count / 3,
        bevy::mesh::PrimitiveTopology::TriangleStrip => elem_count.saturating_sub(2),
        _ => 0,
    }
}

fn accumulate_binned_phase<BPI: BinnedPhaseItem>(
    phase: &BinnedRenderPhase<BPI>,
    pass: RenderPassCategory,
    gpu_instancing_active: bool,
    mesh_instances: Option<&RenderMeshInstances>,
    render_meshes: Option<&RenderAssets<RenderMesh>>,
    acc: &mut PhaseSubmissionAccumulator,
) {
    // `RenderMultidrawableBatchSet` does not publicly expose its internal
    // entity/instance count, so multidrawable batches contribute to draw-batch
    // totals while `includes_gpu_indirect_culling` flags excluded entities and
    // unknown post-cull triangles.
    let multidraw_batches = phase.multidrawable_meshes.len() as u64;
    if multidraw_batches > 0 {
        acc.add_batches(pass, multidraw_batches);
        acc.indirect_draw_batches = acc.indirect_draw_batches.saturating_add(multidraw_batches);
        acc.includes_gpu_indirect_culling = true;
        acc.triangles_unknown = true;
    }

    for bin in phase.batchable_meshes.values() {
        let entities = bin.entities();
        if entities.is_empty() {
            continue;
        }
        acc.add_batches(pass, 1);
        acc.submitted_render_entities = acc
            .submitted_render_entities
            .saturating_add(entities.len() as u64);
        if !acc.triangles_unknown {
            for &main_entity in entities.keys() {
                let _ = acc.record_entity_triangles(main_entity, mesh_instances, render_meshes);
            }
        }
    }

    for unbatchable in phase.unbatchable_meshes.values() {
        let count = unbatchable.entities.len() as u64;
        if count == 0 {
            continue;
        }
        acc.add_batches(pass, count);
        acc.submitted_render_entities = acc.submitted_render_entities.saturating_add(count);
        if !acc.triangles_unknown {
            for &main_entity in unbatchable.entities.keys() {
                let _ = acc.record_entity_triangles(main_entity, mesh_instances, render_meshes);
            }
        }
    }

    for non_mesh in phase.non_mesh_items.values() {
        let count = non_mesh.entities.len() as u64;
        if count == 0 {
            continue;
        }
        acc.add_batches(pass, count);
        acc.submitted_render_entities = acc.submitted_render_entities.saturating_add(count);
        acc.triangles_unknown = true;
        if gpu_instancing_active {
            acc.indirect_draw_batches = acc.indirect_draw_batches.saturating_add(count);
            acc.includes_gpu_indirect_culling = true;
        }
    }
}

fn accumulate_sorted_phase<I: SortedPhaseItem>(
    phase: &SortedRenderPhase<I>,
    gpu_instancing_active: bool,
    mesh_instances: Option<&RenderMeshInstances>,
    render_meshes: Option<&RenderAssets<RenderMesh>>,
    acc: &mut PhaseSubmissionAccumulator,
) {
    let items = &phase.items;
    let mut index = 0usize;
    while index < items.len() {
        let Some((_, item)) = items.get_index(index) else {
            break;
        };
        let batch_range = item.batch_range();
        if batch_range.is_empty() {
            index += 1;
            continue;
        }
        let end = index.saturating_add(batch_range.len()).min(items.len());
        acc.add_batches(RenderPassCategory::MainPass, 1);
        let mut batch_is_indirect = matches!(
            item.extra_index(),
            PhaseItemExtraIndex::IndirectParametersIndex { .. }
        );
        for slot in index..end {
            let Some((_, member)) = items.get_index(slot) else {
                break;
            };
            acc.submitted_render_entities = acc.submitted_render_entities.saturating_add(1);
            let known_mesh =
                acc.record_entity_triangles(member.main_entity(), mesh_instances, render_meshes);
            if !known_mesh && gpu_instancing_active {
                batch_is_indirect = true;
            }
        }
        if batch_is_indirect {
            acc.indirect_draw_batches = acc.indirect_draw_batches.saturating_add(1);
            acc.includes_gpu_indirect_culling = true;
            acc.triangles_unknown = true;
        }
        index = end;
    }
}

fn collect_render_submission_counters_system(
    timestamp_bridge: Option<Res<GpuTimestampBridge>>,
    submission_bridge: Res<RenderSubmissionBridge>,
    binned_phases: (
        Option<Res<ViewBinnedRenderPhases<Opaque3d>>>,
        Option<Res<ViewBinnedRenderPhases<AlphaMask3d>>>,
        Option<Res<ViewBinnedRenderPhases<Shadow>>>,
    ),
    sorted_phases: (
        Option<Res<ViewSortedRenderPhases<Transparent3d>>>,
        Option<Res<ViewSortedRenderPhases<Transmissive3d>>>,
    ),
    mesh_data: (
        Option<Res<RenderMeshInstances>>,
        Option<Res<RenderAssets<RenderMesh>>>,
        Option<Res<usd_bevy::route::gpu_instancing::UsdGpuInstancing>>,
    ),
) {
    let Some(timestamp_bridge) = timestamp_bridge else {
        return;
    };
    if !timestamp_bridge.is_collection_enabled() {
        return;
    }

    let (opaque_phases, alpha_mask_phases, shadow_phases) = binned_phases;
    let (transparent_phases, transmissive_phases) = sorted_phases;
    let (mesh_instances, render_meshes, gpu_instancing) = mesh_data;
    let gpu_instancing_active = gpu_instancing
        .as_deref()
        .is_some_and(|cfg| cfg.enabled && cfg.presentation_compatible);

    let mut acc = PhaseSubmissionAccumulator::default();
    if let Some(phases) = opaque_phases.as_deref() {
        for phase in phases.values() {
            accumulate_binned_phase(
                phase,
                RenderPassCategory::MainPass,
                gpu_instancing_active,
                mesh_instances.as_deref(),
                render_meshes.as_deref(),
                &mut acc,
            );
        }
    }
    if let Some(phases) = alpha_mask_phases.as_deref() {
        for phase in phases.values() {
            accumulate_binned_phase(
                phase,
                RenderPassCategory::MainPass,
                gpu_instancing_active,
                mesh_instances.as_deref(),
                render_meshes.as_deref(),
                &mut acc,
            );
        }
    }
    if let Some(phases) = shadow_phases.as_deref() {
        for phase in phases.values() {
            accumulate_binned_phase(
                phase,
                RenderPassCategory::ShadowPass,
                gpu_instancing_active,
                mesh_instances.as_deref(),
                render_meshes.as_deref(),
                &mut acc,
            );
        }
    }
    if let Some(phases) = transparent_phases.as_deref() {
        for phase in phases.values() {
            accumulate_sorted_phase(
                phase,
                gpu_instancing_active,
                mesh_instances.as_deref(),
                render_meshes.as_deref(),
                &mut acc,
            );
        }
    }
    if let Some(phases) = transmissive_phases.as_deref() {
        for phase in phases.values() {
            accumulate_sorted_phase(
                phase,
                gpu_instancing_active,
                mesh_instances.as_deref(),
                render_meshes.as_deref(),
                &mut acc,
            );
        }
    }

    let scene_epoch = timestamp_bridge.current_epoch().scene_epoch;
    submission_bridge.0.publish(acc.finish(scene_epoch));
}

/// Shared monotonic clock origin for correlating open-milestone timestamps
/// (`first_visible_ms`, `canonical_ready_ms`, and `presented_ack_ms`) across
/// host delivery, projection, and renderer counter collection.
#[derive(Resource, Debug, Clone, Copy)]
pub(crate) struct SessionTimingOrigin(Instant);

impl Default for SessionTimingOrigin {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl SessionTimingOrigin {
    #[must_use]
    pub(crate) fn instant(&self) -> Instant {
        self.0
    }

    #[must_use]
    pub(crate) fn elapsed_ms(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.0).as_secs_f64() * 1000.0
    }
}

/// Runtime counters for renderer frame pacing, incident diagnostics, WebRTC, and ECS health.
#[derive(Resource, Debug, Clone)]
pub struct RendererCounters {
    pub frame_count: u64,
    pub measured_frame_count: u64,

    pub frame_start_instant: Option<Instant>,
    pub last_frame_instant: Option<Instant>,
    pub frame_cpu_duration_ms: f64,
    pub frame_wall_interval_ms: Option<f64>,
    pub requested_renderer_fps: Option<u32>,
    pub effective_renderer_target_fps: Option<u32>,
    pub actual_rendered_fps: Option<f64>,
    pub configured_encoder_fps: Option<f64>,
    pub actual_readback_fps: Option<f64>,
    pub actual_encoder_push_fps: Option<f64>,

    // Configuration flags observed
    pub configuration_grid_enabled: bool,
    pub configuration_shadows_enabled: bool,
    pub configuration_edges_enabled: bool,
    pub configuration_material_overrides: bool,

    // Incident A counters (GroundGrid)
    pub grid_compute_extent_calls: u64,
    pub grid_prims_scanned: u64,
    pub grid_sync_calls: u64,
    pub grid_host_writes: u64,
    pub grid_visible_writes: u64,
    pub grid_ground_y_writes: u64,
    pub grid_coverage_radius_writes: u64,
    pub grid_value_changes: u64,
    pub grid_changed_observations: u64,
    pub grid_update_alpha_calls: u64,
    pub grid_lines_rebuilt: u64,
    pub grid_dots_rebuilt: u64,
    pub grid_structural_rebuilds: u64,
    pub grid_vertices_generated: u64,
    pub grid_indices_generated: u64,

    // Incident B counters (Semantic sync & snapshot cloning)
    pub semantic_sync_calls: u64,
    pub semantic_idle_skips: u64,
    pub semantic_snapshot_clones: u64,
    pub semantic_initial_extractions: u64,
    pub semantic_initial_extraction_failures: u64,
    pub semantic_changed_info_updates: u64,
    pub semantic_fallback_extractions: u64,
    pub semantic_subtree_extractions: u64,
    pub semantic_extract_ms: f64,
    pub render_blob_prepare_ms: f64,
    pub total_semantic_postupdate_ms: f64,
    pub runtime_delivery_submit_ms: f64,
    pub runtime_delivery_worker_ms: f64,
    pub runtime_delivery_blob_reads: u64,
    pub runtime_delivery_bytes: u64,
    pub runtime_delivery_queue_high_water: u64,
    pub runtime_delivery_result_backpressure: u64,
    pub runtime_delivery_generation_retries: u64,
    pub recovery_serialize_ms: f64,
    pub recovery_submit_ms: f64,
    pub recovery_worker_write_ms: f64,
    pub recovery_result_backpressure: u64,
    pub semantic_mailbox_pending: u64,
    pub semantic_mailbox_high_water: u64,
    pub semantic_mailbox_recoveries: u64,
    pub recovery_mailbox_pending: u64,
    pub recovery_mailbox_high_water: u64,
    pub recovery_mailbox_coalesced: u64,
    pub semantic_worker_submissions: u64,
    pub semantic_worker_submission_failures: u64,
    pub recovery_checkpoints: u64,
    pub recovery_successes: u64,

    // WebRTC remote stream counters
    pub remote_commands_drained: u64,
    pub remote_inputs_applied: u64,
    pub authoritative_events_published: u64,
    pub first_remote_command_received_frame: Option<u64>,
    pub first_authoritative_event_published_frame: Option<u64>,
    pub captured_frames: u64,
    pub frame_queue_drops: u64,

    // Data Plane Isolation counters
    pub sync_db_auth_waits_in_bevy: u64,
    pub query_saturations: u64,
    pub query_requests: u64,
    pub query_results: u64,
    pub query_failures: u64,
    pub query_high_water: u64,
    pub query_median_latency_ms: Option<f64>,
    pub query_p95_latency_ms: Option<f64>,
    query_latency_samples_ms: Vec<f64>,
    pub auth_validation_bursts: u64,
    pub auth_lookup_count: u64,
    pub auth_snapshot_hits: u64,
    pub auth_validations: u64,
    pub auth_failures: u64,
    pub auth_high_water: u64,

    // Legacy summary draw/geometry counters plus explicit render-world vs main-world provenance
    pub draw_calls: u64,
    pub rendered_entities: u64,
    pub rendered_triangles: u64,
    pub submitted_draw_batches: Option<u64>,
    pub main_pass_draw_batches: Option<u64>,
    pub shadow_draw_batches: Option<u64>,
    pub indirect_draw_batches: Option<u64>,
    pub submitted_render_entities: Option<u64>,
    pub submitted_triangles: Option<u64>,
    pub includes_gpu_indirect_culling: bool,
    pub draw_counter_status: CounterMeasurementStatus,
    pub estimated_visible_mesh_entities: u64,
    pub estimated_visible_triangles: u64,
    pub entity_scan_capped: bool,
    pub entity_scan_frame_age: u64,
    pub entity_scan_status: CounterMeasurementStatus,
    pub edge_segments: u64,
    pub first_visible_ms: Option<f64>,
    pub canonical_ready_ms: Option<f64>,
    pub presented_ack_ms: Option<f64>,
    pub gpu_frame_duration_ms: Option<f64>,
    session_start_instant: Option<Instant>,
    last_recorded_gpu_submission_id: Option<u64>,
    last_governor_gpu_sample: Option<(u64, u64, f64)>,
    last_entity_scan_frame: Option<u64>,
    last_entity_scan_epoch: Option<u64>,
    last_observed_upload_frame_id: Option<u64>,
    last_render_submission: Option<RenderSubmissionCounters>,
    last_render_submission_main_frame: Option<u64>,
    last_observed_target_generation: Option<u64>,
    last_observed_render_mode: Option<viewport_protocol::RenderMode>,
}

impl Default for RendererCounters {
    fn default() -> Self {
        Self {
            frame_count: 0,
            measured_frame_count: 0,

            frame_start_instant: None,
            last_frame_instant: None,
            frame_cpu_duration_ms: 0.0,
            frame_wall_interval_ms: None,
            requested_renderer_fps: None,
            effective_renderer_target_fps: None,
            actual_rendered_fps: None,
            configured_encoder_fps: None,
            actual_readback_fps: None,
            actual_encoder_push_fps: None,

            configuration_grid_enabled: true,
            configuration_shadows_enabled: true,
            configuration_edges_enabled: false,
            configuration_material_overrides: true,

            grid_compute_extent_calls: 0,
            grid_prims_scanned: 0,
            grid_sync_calls: 0,
            grid_host_writes: 0,
            grid_visible_writes: 0,
            grid_ground_y_writes: 0,
            grid_coverage_radius_writes: 0,
            grid_value_changes: 0,
            grid_changed_observations: 0,
            grid_update_alpha_calls: 0,
            grid_lines_rebuilt: 0,
            grid_dots_rebuilt: 0,
            grid_structural_rebuilds: 0,
            grid_vertices_generated: 0,
            grid_indices_generated: 0,

            semantic_sync_calls: 0,
            semantic_idle_skips: 0,
            semantic_snapshot_clones: 0,
            semantic_initial_extractions: 0,
            semantic_initial_extraction_failures: 0,
            semantic_changed_info_updates: 0,
            semantic_fallback_extractions: 0,
            semantic_subtree_extractions: 0,
            semantic_extract_ms: 0.0,
            render_blob_prepare_ms: 0.0,
            total_semantic_postupdate_ms: 0.0,
            runtime_delivery_submit_ms: 0.0,
            runtime_delivery_worker_ms: 0.0,
            runtime_delivery_blob_reads: 0,
            runtime_delivery_bytes: 0,
            runtime_delivery_queue_high_water: 0,
            runtime_delivery_result_backpressure: 0,
            runtime_delivery_generation_retries: 0,
            recovery_serialize_ms: 0.0,
            recovery_submit_ms: 0.0,
            recovery_worker_write_ms: 0.0,
            recovery_result_backpressure: 0,
            semantic_mailbox_pending: 0,
            semantic_mailbox_high_water: 0,
            semantic_mailbox_recoveries: 0,
            recovery_mailbox_pending: 0,
            recovery_mailbox_high_water: 0,
            recovery_mailbox_coalesced: 0,
            semantic_worker_submissions: 0,
            semantic_worker_submission_failures: 0,
            recovery_checkpoints: 0,
            recovery_successes: 0,

            remote_commands_drained: 0,
            remote_inputs_applied: 0,
            authoritative_events_published: 0,
            first_remote_command_received_frame: None,
            first_authoritative_event_published_frame: None,
            captured_frames: 0,
            frame_queue_drops: 0,

            sync_db_auth_waits_in_bevy: 0,
            query_saturations: 0,
            query_requests: 0,
            query_results: 0,
            query_failures: 0,
            query_high_water: 0,
            query_median_latency_ms: None,
            query_p95_latency_ms: None,
            query_latency_samples_ms: Vec::new(),
            auth_validation_bursts: 0,
            auth_lookup_count: 0,
            auth_snapshot_hits: 0,
            auth_validations: 0,
            auth_failures: 0,
            auth_high_water: 0,

            draw_calls: 0,
            rendered_entities: 0,
            rendered_triangles: 0,
            submitted_draw_batches: None,
            main_pass_draw_batches: None,
            shadow_draw_batches: None,
            indirect_draw_batches: None,
            submitted_render_entities: None,
            submitted_triangles: None,
            includes_gpu_indirect_culling: false,
            draw_counter_status: CounterMeasurementStatus::Unavailable,
            estimated_visible_mesh_entities: 0,
            estimated_visible_triangles: 0,
            entity_scan_capped: false,
            entity_scan_frame_age: 0,
            entity_scan_status: CounterMeasurementStatus::Unavailable,
            edge_segments: 0,
            first_visible_ms: None,
            canonical_ready_ms: None,
            presented_ack_ms: None,
            gpu_frame_duration_ms: None,
            session_start_instant: None,
            last_recorded_gpu_submission_id: None,
            last_governor_gpu_sample: None,
            last_entity_scan_frame: None,
            last_entity_scan_epoch: None,
            last_observed_upload_frame_id: None,
            last_render_submission: None,
            last_render_submission_main_frame: None,
            last_observed_target_generation: None,
            last_observed_render_mode: None,
        }
    }
}

impl RendererCounters {
    /// Resets runtime metrics for measurement windows while preserving configuration.
    pub fn reset(&mut self) {
        self.grid_compute_extent_calls = 0;
        self.grid_prims_scanned = 0;
        self.grid_sync_calls = 0;
        self.grid_host_writes = 0;
        self.grid_visible_writes = 0;
        self.grid_ground_y_writes = 0;
        self.grid_coverage_radius_writes = 0;
        self.grid_value_changes = 0;
        self.grid_changed_observations = 0;
        self.grid_update_alpha_calls = 0;
        self.grid_lines_rebuilt = 0;
        self.grid_dots_rebuilt = 0;
        self.grid_structural_rebuilds = 0;
        self.grid_vertices_generated = 0;
        self.grid_indices_generated = 0;

        self.semantic_sync_calls = 0;
        self.semantic_idle_skips = 0;
        self.semantic_snapshot_clones = 0;
        self.semantic_initial_extractions = 0;
        self.semantic_initial_extraction_failures = 0;
        self.semantic_changed_info_updates = 0;
        self.semantic_fallback_extractions = 0;
        self.semantic_subtree_extractions = 0;
        self.semantic_extract_ms = 0.0;
        self.render_blob_prepare_ms = 0.0;
        self.total_semantic_postupdate_ms = 0.0;
        self.runtime_delivery_submit_ms = 0.0;
        self.runtime_delivery_worker_ms = 0.0;
        self.runtime_delivery_blob_reads = 0;
        self.runtime_delivery_bytes = 0;
        self.runtime_delivery_queue_high_water = 0;
        self.runtime_delivery_result_backpressure = 0;
        self.runtime_delivery_generation_retries = 0;
        self.recovery_serialize_ms = 0.0;
        self.recovery_submit_ms = 0.0;
        self.recovery_worker_write_ms = 0.0;
        self.recovery_result_backpressure = 0;
        self.semantic_mailbox_pending = 0;
        self.semantic_mailbox_high_water = 0;
        self.semantic_mailbox_recoveries = 0;
        self.recovery_mailbox_pending = 0;
        self.recovery_mailbox_high_water = 0;
        self.recovery_mailbox_coalesced = 0;
        self.semantic_worker_submissions = 0;
        self.semantic_worker_submission_failures = 0;
        self.recovery_checkpoints = 0;
        self.recovery_successes = 0;

        self.remote_commands_drained = 0;
        self.remote_inputs_applied = 0;
        self.authoritative_events_published = 0;
        self.first_remote_command_received_frame = None;
        self.first_authoritative_event_published_frame = None;
        self.captured_frames = 0;
        self.frame_queue_drops = 0;
        self.actual_rendered_fps = None;
        self.configured_encoder_fps = None;
        self.actual_readback_fps = None;
        self.actual_encoder_push_fps = None;

        self.sync_db_auth_waits_in_bevy = 0;
        self.query_saturations = 0;
        self.query_requests = 0;
        self.query_results = 0;
        self.query_failures = 0;
        self.query_high_water = 0;
        self.query_median_latency_ms = None;
        self.query_p95_latency_ms = None;
        self.query_latency_samples_ms.clear();
        self.auth_validation_bursts = 0;
        self.auth_lookup_count = 0;
        self.auth_snapshot_hits = 0;
        self.auth_validations = 0;
        self.auth_failures = 0;
        self.auth_high_water = 0;

        self.draw_calls = 0;
        self.rendered_entities = 0;
        self.rendered_triangles = 0;
        self.submitted_draw_batches = None;
        self.main_pass_draw_batches = None;
        self.shadow_draw_batches = None;
        self.indirect_draw_batches = None;
        self.submitted_render_entities = None;
        self.submitted_triangles = None;
        self.includes_gpu_indirect_culling = false;
        self.draw_counter_status = CounterMeasurementStatus::Unavailable;
        self.estimated_visible_mesh_entities = 0;
        self.estimated_visible_triangles = 0;
        self.entity_scan_capped = false;
        self.entity_scan_frame_age = 0;
        self.entity_scan_status = CounterMeasurementStatus::Unavailable;
        self.edge_segments = 0;
        self.first_visible_ms = None;
        self.canonical_ready_ms = None;
        self.presented_ack_ms = None;
        self.gpu_frame_duration_ms = None;
        self.session_start_instant = None;
        self.last_recorded_gpu_submission_id = None;
        self.last_governor_gpu_sample = None;
        self.last_entity_scan_frame = None;
        self.last_entity_scan_epoch = None;
        self.last_observed_upload_frame_id = None;
        self.last_render_submission = None;
        self.last_render_submission_main_frame = None;
        self.last_observed_target_generation = None;
        self.last_observed_render_mode = None;
    }

    fn clear_render_submission_fields(&mut self, status: CounterMeasurementStatus) {
        self.submitted_draw_batches = None;
        self.main_pass_draw_batches = None;
        self.shadow_draw_batches = None;
        self.indirect_draw_batches = None;
        self.submitted_render_entities = None;
        self.submitted_triangles = None;
        self.includes_gpu_indirect_culling = false;
        self.draw_counter_status = status;
    }

    pub fn record_query_latency_ms(&mut self, latency_ms: f64) {
        if latency_ms.is_finite() && latency_ms >= 0.0 {
            self.query_latency_samples_ms.push(latency_ms);
        }
    }

    pub fn finalize_query_latency(&mut self) {
        if self.query_latency_samples_ms.is_empty() {
            self.query_median_latency_ms = None;
            self.query_p95_latency_ms = None;
            return;
        }

        self.query_latency_samples_ms
            .sort_by(|left, right| left.total_cmp(right));
        self.query_median_latency_ms = Some(percentile(&self.query_latency_samples_ms, 0.50));
        self.query_p95_latency_ms = Some(percentile(&self.query_latency_samples_ms, 0.95));
    }
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = pct * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    let weight = rank - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

/// Marks frame start instant in the `First` schedule.
pub fn start_frame_timing_system(
    mut counters: ResMut<RendererCounters>,
    mut readback_correlation: Option<ResMut<FrameReadbackCorrelation>>,
) {
    counters.frame_start_instant = Some(Instant::now());
    if let Some(ref mut correlation) = readback_correlation {
        correlation.push_render_trace();
    }
}

/// Collects frame CPU duration, inter-frame wall-clock delta, render-world
/// draw submission counters, bounded main-world estimates, and feeds the view
/// quality governor in the `Last` schedule.
#[allow(clippy::too_many_arguments)]
pub fn collect_renderer_counters_system(
    mut counters: ResMut<RendererCounters>,
    cadence: Option<Res<RendererCadence>>,
    frame_transport: Option<Res<crate::transport::FrameTransportResource>>,
    telemetry: (
        Option<Res<GpuTimestampCollector>>,
        Option<Res<GpuTimestampBridge>>,
        Option<Res<RenderSubmissionBridge>>,
        Option<Res<EdgeOverlayStats>>,
        Option<Res<usd_bevy::ProjectionStats>>,
        Option<Res<NativeDeliveryMetrics>>,
        Option<Res<GeometryRenderPreparation>>,
        Option<Res<SessionTimingOrigin>>,
    ),
    view_state: (
        Option<Res<DisplayToggles>>,
        Option<Res<StageInfo>>,
        Option<Res<OffscreenTarget>>,
        Query<&bevy::window::Window>,
    ),
    mut governor: Option<ResMut<ViewQualityGovernor>>,
    meshes: Option<Res<Assets<Mesh>>>,
    rendered_meshes: Query<
        (&Mesh3d, Option<&InheritedVisibility>),
        Without<crate::viewport::presentation::EdgeOverlay>,
    >,
    edge_overlays: Query<
        Option<&InheritedVisibility>,
        With<crate::viewport::presentation::EdgeOverlay>,
    >,
) {
    let (
        gpu_timestamps,
        timestamp_bridge,
        submission_bridge,
        edge_stats,
        proj_stats,
        native_delivery,
        render_prep,
        session_origin,
    ) = telemetry;
    let (toggles, stage_info, offscreen_target, windows) = view_state;
    let now = Instant::now();
    let origin = session_origin
        .as_deref()
        .copied()
        .unwrap_or_else(|| SessionTimingOrigin(*counters.session_start_instant.get_or_insert(now)));
    counters.frame_count += 1;

    let cpu_duration = if let Some(start) = counters.frame_start_instant {
        now.duration_since(start).as_secs_f64() * 1000.0
    } else {
        0.0
    };
    counters.frame_cpu_duration_ms = cpu_duration;

    if let Some(last) = counters.last_frame_instant {
        let wall_interval = now.duration_since(last).as_secs_f64() * 1000.0;
        counters.frame_wall_interval_ms = Some(wall_interval);
        if wall_interval > 0.0 {
            counters.actual_rendered_fps = Some(1000.0 / wall_interval);
        }
    }
    counters.last_frame_instant = Some(now);

    if let Some(cadence) = cadence {
        counters.requested_renderer_fps = cadence.requested_fps();
        counters.effective_renderer_target_fps = cadence.effective_renderer_target_fps();
        counters.configured_encoder_fps = cadence.effective_encoded_fps().map(f64::from);
    }
    if let Some(frame_transport) = frame_transport {
        let snapshot = frame_transport.0.snapshot();
        counters.actual_readback_fps = snapshot.readback_fps;
        counters.actual_encoder_push_fps = snapshot.encoder_push_fps;
        if counters.presented_ack_ms.is_none() && snapshot.encoder_pushed > 0 {
            counters.presented_ack_ms = Some(origin.elapsed_ms(now));
        }
    }
    if let Some(native_delivery) = native_delivery {
        let snapshot = native_delivery.snapshot();
        if let Some(ack_ms) = snapshot.first_presented_ack_ms {
            counters.presented_ack_ms = Some(ack_ms);
        }
    }
    if let Some(edge_stats) = edge_stats {
        counters.edge_segments = edge_stats.total_segments;
    }
    if let Some(proj_stats) = proj_stats
        && counters.canonical_ready_ms.is_none()
        && proj_stats.initial_projection_ms.is_some()
    {
        counters.canonical_ready_ms = Some(origin.elapsed_ms(now));
    }

    let scene_epoch = stage_info
        .as_deref()
        .map(|info| info.activation_generation)
        .or_else(|| {
            gpu_timestamps
                .as_deref()
                .map(|ts| ts.current_epoch().scene_epoch)
        })
        .or_else(|| governor.as_deref().map(ViewQualityGovernor::epoch))
        .unwrap_or(0);

    // Refresh main-world entity estimates immediately on frame 1, after warmup
    // reset (`last_entity_scan_frame == None`), on scene-epoch change, or every
    // stride interval.
    if counters
        .last_entity_scan_epoch
        .is_some_and(|previous| previous != scene_epoch)
    {
        counters.last_entity_scan_frame = None;
    }
    let should_scan_entities = match counters.last_entity_scan_frame {
        None => true,
        Some(last_scan) => {
            counters.frame_count.saturating_sub(last_scan) >= COUNTER_SCAN_STRIDE_FRAMES
        }
    };
    if should_scan_entities {
        let mut scanned_meshes = 0usize;
        let mut visible_entities = 0u64;
        let mut triangles = 0u64;
        for (mesh_3d, visibility) in rendered_meshes.iter().take(MAX_BOUNDED_ENTITY_SCAN) {
            scanned_meshes += 1;
            if visibility.is_some_and(|vis| !vis.get()) {
                continue;
            }
            visible_entities = visible_entities.saturating_add(1);
            if let Some(mesh_assets) = meshes.as_deref()
                && let Some(mesh) = mesh_assets.get(&mesh_3d.0)
            {
                let count = mesh_triangle_count(mesh);
                triangles = triangles.saturating_add(count);
            }
        }
        let mut scanned_edges = 0usize;
        let mut visible_edge_overlays = 0u64;
        for visibility in edge_overlays.iter().take(MAX_BOUNDED_ENTITY_SCAN) {
            scanned_edges += 1;
            if visibility.is_none_or(|vis| vis.get()) {
                visible_edge_overlays = visible_edge_overlays.saturating_add(1);
            }
        }
        let capped =
            scanned_meshes >= MAX_BOUNDED_ENTITY_SCAN || scanned_edges >= MAX_BOUNDED_ENTITY_SCAN;
        counters.estimated_visible_mesh_entities = visible_entities;
        counters.estimated_visible_triangles = triangles;
        counters.entity_scan_capped = capped;
        counters.entity_scan_frame_age = 0;
        counters.entity_scan_status = if capped {
            CounterMeasurementStatus::Capped
        } else {
            CounterMeasurementStatus::EstimatedMainWorld
        };
        counters.last_entity_scan_frame = Some(counters.frame_count);
        counters.last_entity_scan_epoch = Some(scene_epoch);
        counters.rendered_entities = visible_entities;
        counters.rendered_triangles = triangles;
        counters.draw_calls = visible_entities.saturating_add(visible_edge_overlays);
        if counters.first_visible_ms.is_none() && visible_entities > 0 {
            counters.first_visible_ms = Some(origin.elapsed_ms(now));
        }
    } else {
        counters.entity_scan_frame_age = counters
            .last_entity_scan_frame
            .map_or(0, |last| counters.frame_count.saturating_sub(last));
        counters.entity_scan_status = if counters.entity_scan_capped {
            CounterMeasurementStatus::Capped
        } else if counters.entity_scan_frame_age > 0 {
            CounterMeasurementStatus::Stale
        } else {
            CounterMeasurementStatus::EstimatedMainWorld
        };
    }

    // Consume real RenderApp phase draw submission counters only when telemetry
    // collection is enabled.
    let render_telemetry_enabled = timestamp_bridge
        .as_deref()
        .is_some_and(GpuTimestampBridge::is_collection_enabled);
    if render_telemetry_enabled {
        if let Some(fresh) = submission_bridge
            .as_deref()
            .and_then(|bridge| bridge.0.take_if_dirty())
        {
            counters.last_render_submission = Some(fresh);
            counters.last_render_submission_main_frame = Some(counters.frame_count);
        }
        match counters.last_render_submission {
            Some(submission) if submission.scene_epoch == scene_epoch => {
                let age = counters
                    .last_render_submission_main_frame
                    .map_or(u64::MAX, |frame| counters.frame_count.saturating_sub(frame));
                let status = if age <= RENDER_SUBMISSION_MAX_FRAME_AGE {
                    CounterMeasurementStatus::MeasuredRenderWorld
                } else {
                    CounterMeasurementStatus::Stale
                };
                counters.submitted_draw_batches = Some(submission.submitted_draw_batches);
                counters.main_pass_draw_batches = Some(submission.main_pass_draw_batches);
                counters.shadow_draw_batches = Some(submission.shadow_draw_batches);
                counters.indirect_draw_batches = Some(submission.indirect_draw_batches);
                counters.submitted_render_entities = Some(submission.submitted_render_entities);
                counters.submitted_triangles = submission.submitted_triangles;
                counters.includes_gpu_indirect_culling = submission.includes_gpu_indirect_culling;
                counters.draw_counter_status = status;
                if status == CounterMeasurementStatus::MeasuredRenderWorld {
                    counters.draw_calls = submission.submitted_draw_batches;
                    counters.rendered_entities = submission.submitted_render_entities;
                    if let Some(tris) = submission.submitted_triangles {
                        counters.rendered_triangles = tris;
                    }
                }
            }
            Some(_) => {
                counters.clear_render_submission_fields(CounterMeasurementStatus::Stale);
            }
            None => {
                counters.clear_render_submission_fields(CounterMeasurementStatus::Unavailable);
            }
        }
    } else {
        if let Some(bridge) = submission_bridge.as_deref() {
            bridge.0.discard_if_dirty();
        }
        counters.last_render_submission = None;
        counters.last_render_submission_main_frame = None;
        counters.clear_render_submission_fields(CounterMeasurementStatus::Unavailable);
    }

    let gpu_timing_available = gpu_timestamps
        .as_deref()
        .is_some_and(GpuTimestampCollector::is_actively_collecting);
    if let Some(gpu_timestamps) = gpu_timestamps.as_deref() {
        counters.gpu_frame_duration_ms = advance_gpu_duration_sample(
            &mut counters.last_recorded_gpu_submission_id,
            gpu_timestamps.latest_gpu_sample(),
        );
    } else {
        counters.gpu_frame_duration_ms = None;
    }

    let frame_count = counters.frame_count;
    let fresh_gpu_duration_ms = counters.gpu_frame_duration_ms;
    let governor_gpu_duration_ms = resolve_governor_gpu_duration_ms(
        &mut counters.last_governor_gpu_sample,
        gpu_timing_available,
        scene_epoch,
        frame_count,
        fresh_gpu_duration_ms,
    );

    let per_frame_upload_ms = advance_per_frame_upload_ms(
        &mut counters.last_observed_upload_frame_id,
        render_prep.as_deref(),
    );

    if let Some(ref mut governor) = governor {
        let mut render_mode_changed = false;
        if let Some(toggles) = toggles.as_deref() {
            governor.sync_configuration(
                toggles.renderer.quality_policy,
                toggles.renderer.quality_floor,
            );
            let current_mode = toggles.renderer.render_mode;
            render_mode_changed = counters
                .last_observed_render_mode
                .is_some_and(|previous| previous != current_mode);
            counters.last_observed_render_mode = Some(current_mode);
        }
        governor.reset_for_epoch(scene_epoch);
        if render_mode_changed {
            governor.reset_window();
        }

        let target_fps = counters.effective_renderer_target_fps.unwrap_or(60).max(1);
        let target_frame_ms = 1000.0 / f64::from(target_fps);
        let current_target_gen = offscreen_target.as_deref().map(|target| target.generation);
        let target_resized = current_target_gen.is_some()
            && counters.last_observed_target_generation.is_some()
            && current_target_gen != counters.last_observed_target_generation;
        counters.last_observed_target_generation = current_target_gen;

        let surface_vsync = if offscreen_target.is_none()
            && windows.iter().any(|window| {
                matches!(
                    window.present_mode,
                    bevy::window::PresentMode::Fifo | bevy::window::PresentMode::AutoVsync
                )
            }) {
            SurfaceVsyncMode::Active
        } else {
            SurfaceVsyncMode::Inactive
        };
        let vsync_clamped = is_vsync_clamped_sample(
            surface_vsync,
            governor_gpu_duration_ms,
            counters.frame_wall_interval_ms,
            counters.frame_cpu_duration_ms,
            target_frame_ms,
        );
        let condition = if counters.frame_count <= 2 {
            FrameSampleCondition::Warmup
        } else if target_resized {
            FrameSampleCondition::ResizeTransition
        } else if vsync_clamped {
            FrameSampleCondition::VsyncClamped
        } else {
            FrameSampleCondition::SteadyState
        };

        let draw_counters_complete =
            counters.draw_counter_status == CounterMeasurementStatus::MeasuredRenderWorld;
        let sample = GovernorFrameSample {
            epoch: scene_epoch,
            target_frame_ms,
            cpu_duration_ms: counters.frame_cpu_duration_ms,
            gpu_duration_ms: governor_gpu_duration_ms,
            gpu_timing_available,
            upload_duration_ms: per_frame_upload_ms,
            submitted_draw_batches: draw_counters_complete
                .then_some(counters.submitted_draw_batches)
                .flatten(),
            submitted_triangles: draw_counters_complete
                .then_some(counters.submitted_triangles)
                .flatten(),
            draw_counters_complete,
            includes_gpu_indirect_culling: counters.includes_gpu_indirect_culling,
            condition,
        };
        match governor.observe(sample, now) {
            GovernorStepOutcome::Downgraded(level) | GovernorStepOutcome::Upgraded(level) => {
                let directives = governor.directives();
                bevy::log::debug!(
                    "view quality governor transitioned to {level:?} (bottleneck={:?}, ignored={}, resolution_sampling={:?})",
                    governor.bottleneck(),
                    governor.ignored_samples(),
                    directives.resolution_sampling
                );
            }
            GovernorStepOutcome::Ignored
            | GovernorStepOutcome::FixedUnchanged
            | GovernorStepOutcome::Steady => {}
        }
    }
}

fn advance_gpu_duration_sample(
    last_recorded_submission_id: &mut Option<u64>,
    latest_sample: Option<(u64, f64)>,
) -> Option<f64> {
    match latest_sample {
        Some((submission_id, duration_ms)) => {
            if *last_recorded_submission_id == Some(submission_id) {
                None
            } else {
                *last_recorded_submission_id = Some(submission_id);
                Some(duration_ms)
            }
        }
        None => {
            *last_recorded_submission_id = None;
            None
        }
    }
}

/// Provides a short bounded same-epoch freshness window for the governor's
/// async GPU readbacks while keeping `RendererCounters::gpu_frame_duration_ms`
/// strictly deduplicated for percentile statistics.
fn resolve_governor_gpu_duration_ms(
    last_governor_gpu_sample: &mut Option<(u64, u64, f64)>,
    gpu_timing_available: bool,
    scene_epoch: u64,
    frame_count: u64,
    fresh_gpu_duration_ms: Option<f64>,
) -> Option<f64> {
    if !gpu_timing_available {
        *last_governor_gpu_sample = None;
        return None;
    }
    if let Some(gpu_ms) = fresh_gpu_duration_ms {
        *last_governor_gpu_sample = Some((scene_epoch, frame_count, gpu_ms));
        return Some(gpu_ms);
    }
    match *last_governor_gpu_sample {
        Some((sample_epoch, sample_frame, gpu_ms))
            if sample_epoch == scene_epoch
                && frame_count.saturating_sub(sample_frame)
                    <= GOVERNOR_GPU_SAMPLE_MAX_FRAME_AGE =>
        {
            Some(gpu_ms)
        }
        _ => {
            *last_governor_gpu_sample = None;
            None
        }
    }
}

/// Emits ONLY the latest per-frame upload preparation duration for a new
/// render frame; never feeds cumulative lifetime totals into the governor.
fn advance_per_frame_upload_ms(
    last_observed_upload_frame_id: &mut Option<u64>,
    render_prep: Option<&GeometryRenderPreparation>,
) -> Option<f64> {
    let prep = render_prep?;
    if prep.last_frame_id == 0 || *last_observed_upload_frame_id == Some(prep.last_frame_id) {
        return None;
    }
    *last_observed_upload_frame_id = Some(prep.last_frame_id);
    Some(prep.last_frame_prepare_upload_ms)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceVsyncMode {
    Active,
    Inactive,
}

fn is_vsync_clamped_sample(
    surface_vsync: SurfaceVsyncMode,
    gpu_duration_ms: Option<f64>,
    wall_interval_ms: Option<f64>,
    cpu_duration_ms: f64,
    target_frame_ms: f64,
) -> bool {
    surface_vsync == SurfaceVsyncMode::Active
        && gpu_duration_ms.is_none()
        && wall_interval_ms.is_some_and(|wall_ms| {
            (wall_ms - target_frame_ms).abs() <= target_frame_ms * 0.05
                && cpu_duration_ms < target_frame_ms * 0.85
        })
}

fn mesh_triangle_count(mesh: &Mesh) -> u64 {
    let elem_count = match mesh.indices() {
        Some(indices) => indices.len(),
        None => mesh.count_vertices(),
    };
    match mesh.primitive_topology() {
        bevy::mesh::PrimitiveTopology::TriangleList => (elem_count / 3) as u64,
        bevy::mesh::PrimitiveTopology::TriangleStrip => elem_count.saturating_sub(2) as u64,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/diagnostics/performance/metrics/counters_tests.rs"]
mod tests;
