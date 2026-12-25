//! Renderer frame execution counters and incident observability resources.

use bevy::prelude::*;
use std::time::Instant;

use crate::app::cadence::RendererCadence;
use crate::app::headless::OffscreenTarget;
use crate::app::hosts::native::delivery_metrics::NativeDeliveryMetrics;
use crate::diagnostics::performance::gpu_timestamps::GpuTimestampCollector;
use crate::diagnostics::performance::render_profile::GeometryRenderPreparation;
use crate::transport::FrameReadbackCorrelation;
use crate::viewport::presentation::{DisplayToggles, EdgeOverlayStats};
use crate::viewport::rendering::governor::{
    FrameSampleCondition, GovernorFrameSample, GovernorStepOutcome, ViewQualityGovernor,
};
use crate::viewport::stage::StageInfo;

const MAX_BOUNDED_ENTITY_SCAN: usize = 16_384;
const COUNTER_SCAN_STRIDE_FRAMES: u64 = 30;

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

    // Bounded draw, geometry, edge, GPU timing, and open-milestone counters
    pub draw_calls: u64,
    pub rendered_entities: u64,
    pub rendered_triangles: u64,
    pub edge_segments: u64,
    pub first_visible_ms: Option<f64>,
    pub canonical_ready_ms: Option<f64>,
    pub presented_ack_ms: Option<f64>,
    pub gpu_frame_duration_ms: Option<f64>,
    session_start_instant: Option<Instant>,
    last_recorded_gpu_submission_id: Option<u64>,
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
            edge_segments: 0,
            first_visible_ms: None,
            canonical_ready_ms: None,
            presented_ack_ms: None,
            gpu_frame_duration_ms: None,
            session_start_instant: None,
            last_recorded_gpu_submission_id: None,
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
        self.edge_segments = 0;
        self.first_visible_ms = None;
        self.canonical_ready_ms = None;
        self.presented_ack_ms = None;
        self.gpu_frame_duration_ms = None;
        self.session_start_instant = None;
        self.last_recorded_gpu_submission_id = None;
        self.last_observed_target_generation = None;
        self.last_observed_render_mode = None;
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

/// Collects frame CPU duration and inter-frame wall-clock delta in the `Last` schedule.
#[allow(clippy::too_many_arguments)]
pub fn collect_renderer_counters_system(
    mut counters: ResMut<RendererCounters>,
    cadence: Option<Res<RendererCadence>>,
    frame_transport: Option<Res<crate::transport::FrameTransportResource>>,
    telemetry: (
        Option<Res<GpuTimestampCollector>>,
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
    let (gpu_timestamps, edge_stats, proj_stats, native_delivery, render_prep, session_origin) =
        telemetry;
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

    if counters.frame_count == 1
        || counters
            .frame_count
            .is_multiple_of(COUNTER_SCAN_STRIDE_FRAMES)
    {
        let mut visible_entities = 0u64;
        let mut triangles = 0u64;
        for (mesh_3d, visibility) in rendered_meshes.iter().take(MAX_BOUNDED_ENTITY_SCAN) {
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
        let visible_edge_overlays = edge_overlays
            .iter()
            .take(MAX_BOUNDED_ENTITY_SCAN)
            .filter(|visibility| visibility.is_none_or(|vis| vis.get()))
            .count() as u64;
        counters.rendered_entities = visible_entities;
        counters.rendered_triangles = triangles;
        counters.draw_calls = visible_entities.saturating_add(visible_edge_overlays);
        if counters.first_visible_ms.is_none() && visible_entities > 0 {
            counters.first_visible_ms = Some(origin.elapsed_ms(now));
        }
    }

    if let Some(gpu_timestamps) = gpu_timestamps.as_deref() {
        counters.gpu_frame_duration_ms = advance_gpu_duration_sample(
            &mut counters.last_recorded_gpu_submission_id,
            gpu_timestamps.latest_gpu_sample(),
        );
    }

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
        let epoch = stage_info
            .as_deref()
            .map(|info| info.activation_generation)
            .or_else(|| {
                gpu_timestamps
                    .as_deref()
                    .map(|ts| ts.current_epoch().scene_epoch)
            })
            .unwrap_or_else(|| governor.epoch());
        governor.reset_for_epoch(epoch);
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
            counters.gpu_frame_duration_ms,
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
        let sample = GovernorFrameSample {
            epoch,
            target_frame_ms,
            cpu_duration_ms: counters.frame_cpu_duration_ms,
            gpu_duration_ms: counters.gpu_frame_duration_ms,
            upload_duration_ms: render_prep
                .as_deref()
                .map(|prep| prep.render_mesh_prepare_upload_ms),
            rendered_triangles: counters.rendered_triangles,
            draw_calls: counters.draw_calls,
            condition,
        };
        match governor.observe(sample, now) {
            GovernorStepOutcome::Downgraded(level) | GovernorStepOutcome::Upgraded(level) => {
                bevy::log::debug!(
                    "view quality governor transitioned to {level:?} (bottleneck={:?}, ignored={})",
                    governor.bottleneck(),
                    governor.ignored_samples()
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
