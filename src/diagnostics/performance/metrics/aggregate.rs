//! Aggregation functions and structured benchmark report schema.

use serde::{Deserialize, Serialize};
use viewport_streaming::FrameTransportSnapshot;

use super::counters::CounterMeasurementStatus;
use super::sample::{BenchmarkIdentity, FrameSample, RenderConfiguration};
use super::scenario::SteadyStateExpectations;

/// Summary metrics for Incident A (GroundGrid churn).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IncidentGridSummary {
    pub compute_extent_calls: u64,
    pub prims_scanned: u64,
    pub sync_calls: u64,
    pub host_writes: u64,
    pub visible_writes: u64,
    pub ground_y_writes: u64,
    pub coverage_radius_writes: u64,
    pub value_changes: u64,
    pub changed_observations: u64,
    pub update_alpha_calls: u64,
    pub lines_rebuilt: u64,
    pub dots_rebuilt: u64,
    pub structural_rebuilds: u64,
    pub vertices_generated: u64,
    pub indices_generated: u64,
}

/// Summary metrics for Incident B (Semantic stage snapshot cloning).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct IncidentSemanticSummary {
    pub sync_calls: u64,
    pub idle_skips: u64,
    pub snapshot_clones: u64,
    pub initial_extractions: u64,
    pub initial_extraction_failures: u64,
    pub changed_info_updates: u64,
    pub fallback_extractions: u64,
    pub subtree_extractions: u64,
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
    pub worker_submissions: u64,
    pub worker_submission_failures: u64,
    pub recovery_checkpoints: u64,
    pub recovery_successes: u64,
}

/// Summary metrics for WebRTC remote streaming path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WebRtcReportSummary {
    pub remote_commands_drained: u64,
    pub remote_inputs_applied: u64,
    pub authoritative_events_published: u64,
    pub first_remote_command_received_frame: Option<u64>,
    pub first_authoritative_event_published_frame: Option<u64>,
    pub captured_frames: u64,
    pub frame_queue_drops: u64,
    /// Cross-thread render/readback/encode counters. Older reports may omit
    /// this field while the legacy counters above remain available.
    #[serde(default)]
    pub frame_transport: FrameTransportSnapshot,
}

/// Renderer and encoder cadence are reported independently so a stream cap
/// cannot be mistaken for the rate at which Bevy actually produced frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RendererCadenceSummary {
    pub requested_fps: Option<u32>,
    pub effective_renderer_target_fps: Option<u32>,
    pub actual_rendered_fps: Option<f64>,
    #[serde(default)]
    pub configured_encoder_fps: Option<f64>,
    #[serde(default)]
    pub actual_readback_fps: Option<f64>,
    #[serde(default)]
    pub actual_encoder_push_fps: Option<f64>,
}

/// Summary metrics for Render / Data-Plane Isolation invariants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct IsolationReportSummary {
    pub sync_db_auth_waits_in_bevy: u64,
    pub query_saturations: u64,
    pub query_requests: u64,
    pub query_results: u64,
    pub query_failures: u64,
    pub query_high_water: u64,
    pub query_median_latency_ms: Option<f64>,
    pub query_p95_latency_ms: Option<f64>,
    pub auth_validation_bursts: u64,
    pub auth_lookup_count: u64,
    pub auth_snapshot_hits: u64,
    pub auth_validations: u64,
    pub auth_failures: u64,
    pub auth_high_water: u64,
}

/// Aggregated statistical timing metrics across measured frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameTimingAggregate {
    pub warmup_frames: u64,
    pub measured_frames: u64,
    pub median_frame_ms: f64,
    pub p95_frame_ms: f64,
    #[serde(default)]
    pub p99_frame_ms: f64,
    pub min_frame_ms: f64,
    pub max_frame_ms: f64,
    pub actual_renderer_fps: f64,
    pub avg_fps: f64,
    pub p95_fps_equivalent: f64,
    pub wall_median_ms: f64,
    pub wall_p95_ms: f64,
    #[serde(default)]
    pub wall_p99_ms: f64,
    pub gpu_median_frame_ms: Option<f64>,
    pub gpu_p95_frame_ms: Option<f64>,
    #[serde(default)]
    pub gpu_p99_frame_ms: Option<f64>,
}

/// Breakdown of stage projection and mesh generation phases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PhaseMetrics {
    pub initial_projection_ms: Option<f64>,
    pub initial_projection_prims: u64,
    pub stage_traversal_ms: Option<f64>,
    pub mesh_generation_ms: Option<f64>,
    pub primvar_expansion_ms: Option<f64>,
    pub normal_generation_ms: Option<f64>,
    pub material_resolve_ms: Option<f64>,
}

/// Snapshot of asset, geometry, draw, and open-milestone caches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CacheSnapshot {
    pub live_stage_prims: u64,
    pub live_stage_animated_prims: u64,
    pub cached_materials: u64,
    pub cached_textures: u64,
    pub material_hits: u64,
    pub material_misses: u64,
    pub texture_hits: u64,
    pub texture_misses: u64,
    #[serde(default)]
    pub draw_calls: u64,
    #[serde(default)]
    pub rendered_entities: u64,
    #[serde(default)]
    pub rendered_triangles: u64,
    #[serde(default)]
    pub submitted_draw_batches: Option<u64>,
    #[serde(default)]
    pub main_pass_draw_batches: Option<u64>,
    #[serde(default)]
    pub shadow_draw_batches: Option<u64>,
    #[serde(default)]
    pub indirect_draw_batches: Option<u64>,
    #[serde(default)]
    pub submitted_render_entities: Option<u64>,
    #[serde(default)]
    pub submitted_triangles: Option<u64>,
    #[serde(default)]
    pub includes_gpu_indirect_culling: bool,
    #[serde(default)]
    pub draw_counter_status: CounterMeasurementStatus,
    #[serde(default)]
    pub estimated_visible_mesh_entities: u64,
    #[serde(default)]
    pub estimated_visible_triangles: u64,
    #[serde(default)]
    pub entity_scan_capped: bool,
    #[serde(default)]
    pub entity_scan_frame_age: u64,
    #[serde(default)]
    pub entity_scan_status: CounterMeasurementStatus,
    #[serde(default)]
    pub edge_segments: u64,
    #[serde(default)]
    pub feature_edge_boundary_segments: u64,
    #[serde(default)]
    pub feature_edge_non_manifold_segments: u64,
    #[serde(default)]
    pub feature_edge_crease_segments: u64,
    #[serde(default)]
    pub first_visible_ms: Option<f64>,
    #[serde(default)]
    pub canonical_ready_ms: Option<f64>,
    #[serde(default)]
    pub presented_ack_ms: Option<f64>,
}

/// Top-level standardized performance report JSON root.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceReport {
    pub schema_version: u32,
    pub identity: BenchmarkIdentity,
    pub requested_configuration: RenderConfiguration,
    pub effective_configuration: RenderConfiguration,
    pub configuration_matches: bool,
    pub expected_steady_state: SteadyStateExpectations,
    pub observed_steady_state: SteadyStateExpectations,
    pub steady_state_matches: bool,
    pub timing: FrameTimingAggregate,
    pub incident_grid: IncidentGridSummary,
    pub incident_semantic: IncidentSemanticSummary,
    pub webrtc_metrics: WebRtcReportSummary,
    pub renderer_cadence: RendererCadenceSummary,
    pub isolation_metrics: IsolationReportSummary,
    pub phase_metrics: PhaseMetrics,
    pub geometry_profile: Option<usd_bevy::GeometryProfile>,
    pub geometry_render_preparation: Option<super::render_profile::GeometryRenderPreparation>,
    #[serde(default)]
    pub gpu_timing: Option<super::gpu_timestamps::GpuTimingSnapshot>,
    pub cache_snapshot: CacheSnapshot,
    pub raw_samples: Vec<FrameSample>,
}

/// Computes percentile value from a pre-sorted slice.
pub fn calculate_percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = pct * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    let weight = rank - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

/// Calculates timing aggregate from raw frame samples and warmup count.
pub fn aggregate_frames(samples: &[FrameSample], warmup_count: usize) -> FrameTimingAggregate {
    let measured_samples = if samples.len() > warmup_count {
        &samples[warmup_count..]
    } else {
        samples
    };

    if measured_samples.is_empty() {
        return FrameTimingAggregate {
            warmup_frames: warmup_count as u64,
            measured_frames: 0,
            median_frame_ms: 0.0,
            p95_frame_ms: 0.0,
            p99_frame_ms: 0.0,
            min_frame_ms: 0.0,
            max_frame_ms: 0.0,
            actual_renderer_fps: 0.0,
            avg_fps: 0.0,
            p95_fps_equivalent: 0.0,
            wall_median_ms: 0.0,
            wall_p95_ms: 0.0,
            wall_p99_ms: 0.0,
            gpu_median_frame_ms: None,
            gpu_p95_frame_ms: None,
            gpu_p99_frame_ms: None,
        };
    }

    let mut cpu_times: Vec<f64> = measured_samples.iter().map(|s| s.cpu_duration_ms).collect();
    cpu_times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let mut wall_intervals: Vec<f64> = measured_samples
        .iter()
        .filter_map(|s| s.wall_interval_ms)
        .collect();
    wall_intervals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let mut gpu_times: Vec<f64> = measured_samples
        .iter()
        .filter_map(|s| s.gpu_duration_ms)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .collect();
    gpu_times.sort_by(f64::total_cmp);
    let (gpu_median_frame_ms, gpu_p95_frame_ms, gpu_p99_frame_ms) = if gpu_times.is_empty() {
        (None, None, None)
    } else {
        (
            Some(calculate_percentile(&gpu_times, 0.50)),
            Some(calculate_percentile(&gpu_times, 0.95)),
            Some(calculate_percentile(&gpu_times, 0.99)),
        )
    };

    let min_frame_ms = *cpu_times.first().unwrap_or(&0.0);
    let max_frame_ms = *cpu_times.last().unwrap_or(&0.0);
    let median_frame_ms = calculate_percentile(&cpu_times, 0.50);
    let p95_frame_ms = calculate_percentile(&cpu_times, 0.95);
    let p99_frame_ms = calculate_percentile(&cpu_times, 0.99);

    let wall_median_ms = calculate_percentile(&wall_intervals, 0.50);
    let wall_p95_ms = calculate_percentile(&wall_intervals, 0.95);
    let wall_p99_ms = calculate_percentile(&wall_intervals, 0.99);

    let actual_renderer_fps = if wall_median_ms > 0.0 {
        1000.0 / wall_median_ms
    } else if median_frame_ms > 0.0 {
        1000.0 / median_frame_ms
    } else {
        0.0
    };

    let avg_fps = if median_frame_ms > 0.0 {
        1000.0 / median_frame_ms
    } else {
        0.0
    };
    let p95_fps_equivalent = if p95_frame_ms > 0.0 {
        1000.0 / p95_frame_ms
    } else {
        0.0
    };

    FrameTimingAggregate {
        warmup_frames: warmup_count as u64,
        measured_frames: measured_samples.len() as u64,
        median_frame_ms,
        p95_frame_ms,
        p99_frame_ms,
        min_frame_ms,
        max_frame_ms,
        actual_renderer_fps,
        avg_fps,
        p95_fps_equivalent,
        wall_median_ms,
        wall_p95_ms,
        wall_p99_ms,
        gpu_median_frame_ms,
        gpu_p95_frame_ms,
        gpu_p99_frame_ms,
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/diagnostics/performance/metrics/aggregate_tests.rs"]
mod tests;
