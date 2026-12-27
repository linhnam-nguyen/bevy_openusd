//! Extraction functions for renderer phase breakdown metrics and cache snapshots.

use bevy::prelude::*;
use usd_bevy::route::material::{UsdMaterialCache, UsdTextureCache};
use usd_bevy::{AnimatedPrims, PrimEntities, ProjectionStats};

use super::aggregate::{CacheSnapshot, PhaseMetrics};
use super::counters::{CounterMeasurementStatus, RendererCounters};
use super::gpu_timestamps::{GpuTimestampCollector, GpuTimingSnapshot};
use crate::app::hosts::native::delivery_metrics::NativeDeliveryMetrics;
use crate::viewport::presentation::EdgeOverlayStats;

/// Optional detailed phase timing resource for fine-grained renderer diagnostics.
#[derive(Resource, Debug, Clone, Default)]
pub struct ProjectionPhaseTimings {
    pub mesh_generation_ms: Option<f64>,
    pub primvar_expansion_ms: Option<f64>,
    pub normal_generation_ms: Option<f64>,
    pub material_resolve_ms: Option<f64>,
}

/// Collects phase breakdown timings from the Bevy world.
pub fn collect_phase_metrics_from_world(world: &World) -> PhaseMetrics {
    let proj_stats = world.get_resource::<ProjectionStats>();
    let phase_timings = world.get_resource::<ProjectionPhaseTimings>();

    let initial_projection_ms = proj_stats.and_then(|s| s.initial_projection_ms);
    let initial_projection_prims = proj_stats.map(|s| s.initial_projection_prims).unwrap_or(0);
    let stage_traversal_ms = proj_stats.and_then(|s| s.stage_traversal_ms);

    let mesh_generation_ms = phase_timings
        .and_then(|t| t.mesh_generation_ms)
        .or_else(|| proj_stats.and_then(|s| s.mesh_generation_ms));
    let primvar_expansion_ms = phase_timings
        .and_then(|t| t.primvar_expansion_ms)
        .or_else(|| proj_stats.and_then(|s| s.primvar_expansion_ms));
    let normal_generation_ms = phase_timings
        .and_then(|t| t.normal_generation_ms)
        .or_else(|| proj_stats.and_then(|s| s.normal_generation_ms));
    let material_resolve_ms = phase_timings
        .and_then(|t| t.material_resolve_ms)
        .or_else(|| proj_stats.and_then(|s| s.material_resolve_ms));

    PhaseMetrics {
        initial_projection_ms,
        initial_projection_prims,
        stage_traversal_ms,
        mesh_generation_ms,
        primvar_expansion_ms,
        normal_generation_ms,
        material_resolve_ms,
    }
}

/// Collects cache snapshot, real material/texture hit/miss counters, draw
/// bounds, and open-milestone timings from the Bevy world.
pub fn collect_cache_snapshot_from_world(world: &World) -> CacheSnapshot {
    let prim_entities = world.get_resource::<PrimEntities>();
    let animated_prims = world.get_resource::<AnimatedPrims>();

    let live_stage_prims = prim_entities.map(|p| p.len() as u64).unwrap_or(0);
    let live_stage_animated_prims = animated_prims.map(|a| a.0.len() as u64).unwrap_or(0);

    let cached_materials = world
        .get_resource::<Assets<StandardMaterial>>()
        .map(|m| m.len() as u64)
        .unwrap_or(0);

    let cached_textures = world
        .get_resource::<Assets<Image>>()
        .map(|img| img.len() as u64)
        .unwrap_or(0);

    let material_stats = world
        .get_resource::<UsdMaterialCache>()
        .map(UsdMaterialCache::stats)
        .unwrap_or_default();
    let texture_stats = world
        .get_resource::<UsdTextureCache>()
        .map(UsdTextureCache::stats)
        .unwrap_or_default();

    let counters = world.get_resource::<RendererCounters>();
    let edge_stats = world.get_resource::<EdgeOverlayStats>();
    let native_delivery = world
        .get_resource::<NativeDeliveryMetrics>()
        .map(NativeDeliveryMetrics::snapshot);

    let edge_segments = counters
        .map(|c| c.edge_segments)
        .filter(|&count| count > 0)
        .or_else(|| edge_stats.map(|stats| stats.total_segments))
        .unwrap_or(0);
    let canonical_ready_ms = counters.and_then(|c| c.canonical_ready_ms);
    let presented_ack_ms = counters
        .and_then(|c| c.presented_ack_ms)
        .or_else(|| native_delivery.and_then(|snapshot| snapshot.first_presented_ack_ms));

    CacheSnapshot {
        live_stage_prims,
        live_stage_animated_prims,
        cached_materials,
        cached_textures,
        material_hits: material_stats.hits,
        material_misses: material_stats.misses,
        texture_hits: texture_stats.hits,
        texture_misses: texture_stats.misses,
        draw_calls: counters.map_or(0, |c| c.draw_calls),
        rendered_entities: counters.map_or(0, |c| c.rendered_entities),
        rendered_triangles: counters.map_or(0, |c| c.rendered_triangles),
        submitted_draw_batches: counters.and_then(|c| c.submitted_draw_batches),
        main_pass_draw_batches: counters.and_then(|c| c.main_pass_draw_batches),
        shadow_draw_batches: counters.and_then(|c| c.shadow_draw_batches),
        indirect_draw_batches: counters.and_then(|c| c.indirect_draw_batches),
        submitted_render_entities: counters.and_then(|c| c.submitted_render_entities),
        submitted_triangles: counters.and_then(|c| c.submitted_triangles),
        includes_gpu_indirect_culling: counters.is_some_and(|c| c.includes_gpu_indirect_culling),
        draw_counter_status: counters.map_or(CounterMeasurementStatus::Unavailable, |c| {
            c.draw_counter_status
        }),
        estimated_visible_mesh_entities: counters.map_or(0, |c| c.estimated_visible_mesh_entities),
        estimated_visible_triangles: counters.map_or(0, |c| c.estimated_visible_triangles),
        entity_scan_capped: counters.is_some_and(|c| c.entity_scan_capped),
        entity_scan_frame_age: counters.map_or(0, |c| c.entity_scan_frame_age),
        entity_scan_status: counters.map_or(CounterMeasurementStatus::Unavailable, |c| {
            c.entity_scan_status
        }),
        edge_segments,
        feature_edge_boundary_segments: edge_stats.map_or(0, |stats| stats.boundary_segments),
        feature_edge_non_manifold_segments: edge_stats
            .map_or(0, |stats| stats.non_manifold_segments),
        feature_edge_crease_segments: edge_stats.map_or(0, |stats| stats.crease_segments),
        first_visible_ms: counters.and_then(|c| c.first_visible_ms),
        canonical_ready_ms,
        presented_ack_ms,
    }
}

/// Collects the truthful GPU timestamp telemetry snapshot from the Bevy world.
pub(crate) fn collect_gpu_timing_snapshot_from_world(world: &World) -> Option<GpuTimingSnapshot> {
    world
        .get_resource::<GpuTimestampCollector>()
        .map(GpuTimestampCollector::snapshot)
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/diagnostics/performance/metrics/collector_tests.rs"]
mod tests;
