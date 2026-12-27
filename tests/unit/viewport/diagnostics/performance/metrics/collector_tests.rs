use super::*;

#[test]
fn cache_snapshot_empty_world() {
    let world = World::new();
    let snapshot = collect_cache_snapshot_from_world(&world);
    assert_eq!(snapshot.live_stage_prims, 0);
    assert_eq!(snapshot.live_stage_animated_prims, 0);
    assert_eq!(snapshot.cached_materials, 0);
    assert_eq!(snapshot.cached_textures, 0);
    assert_eq!(snapshot.submitted_draw_batches, None);
    assert_eq!(
        snapshot.draw_counter_status,
        CounterMeasurementStatus::Unavailable
    );
    assert_eq!(
        snapshot.entity_scan_status,
        CounterMeasurementStatus::Unavailable
    );
}

#[test]
fn phase_metrics_conversion_and_fallback() {
    let mut world = World::new();
    world.insert_resource(ProjectionStats {
        initial_projection_ms: Some(12.5),
        initial_projection_prims: 34,
        stage_traversal_ms: Some(8.2),
        mesh_generation_ms: Some(2.1),
        primvar_expansion_ms: Some(0.8),
        normal_generation_ms: Some(0.7),
        material_resolve_ms: Some(0.7),
    });

    let metrics = collect_phase_metrics_from_world(&world);
    assert_eq!(metrics.initial_projection_ms, Some(12.5));
    assert_eq!(metrics.initial_projection_prims, 34);
    assert_eq!(metrics.stage_traversal_ms, Some(8.2));
    assert_eq!(metrics.mesh_generation_ms, Some(2.1));
}

#[test]
fn cache_snapshot_reads_material_texture_counters_and_draw_provenance() {
    let mut world = World::new();
    world.init_resource::<UsdMaterialCache>();
    world.init_resource::<UsdTextureCache>();
    let mut counters = RendererCounters::default();
    counters.draw_calls = 42;
    counters.rendered_entities = 40;
    counters.rendered_triangles = 120_000;
    counters.submitted_draw_batches = Some(18);
    counters.main_pass_draw_batches = Some(12);
    counters.shadow_draw_batches = Some(6);
    counters.indirect_draw_batches = Some(2);
    counters.submitted_render_entities = Some(40);
    counters.submitted_triangles = None;
    counters.includes_gpu_indirect_culling = true;
    counters.draw_counter_status = CounterMeasurementStatus::MeasuredRenderWorld;
    counters.estimated_visible_mesh_entities = 40;
    counters.estimated_visible_triangles = 120_000;
    counters.entity_scan_capped = false;
    counters.entity_scan_frame_age = 3;
    counters.entity_scan_status = CounterMeasurementStatus::Stale;
    counters.edge_segments = 950;
    counters.first_visible_ms = Some(14.0);
    counters.canonical_ready_ms = Some(32.5);
    counters.presented_ack_ms = Some(41.2);
    world.insert_resource(counters);
    world.insert_resource(EdgeOverlayStats {
        enabled: true,
        feature_edges_active: true,
        total_segments: 950,
        boundary_segments: 600,
        non_manifold_segments: 50,
        crease_segments: 300,
        ..Default::default()
    });

    let snapshot = collect_cache_snapshot_from_world(&world);
    assert_eq!(snapshot.draw_calls, 42);
    assert_eq!(snapshot.rendered_entities, 40);
    assert_eq!(snapshot.rendered_triangles, 120_000);
    assert_eq!(snapshot.submitted_draw_batches, Some(18));
    assert_eq!(snapshot.main_pass_draw_batches, Some(12));
    assert_eq!(snapshot.shadow_draw_batches, Some(6));
    assert_eq!(snapshot.indirect_draw_batches, Some(2));
    assert_eq!(snapshot.submitted_render_entities, Some(40));
    assert_eq!(snapshot.submitted_triangles, None);
    assert!(snapshot.includes_gpu_indirect_culling);
    assert_eq!(
        snapshot.draw_counter_status,
        CounterMeasurementStatus::MeasuredRenderWorld
    );
    assert_eq!(snapshot.estimated_visible_mesh_entities, 40);
    assert_eq!(snapshot.estimated_visible_triangles, 120_000);
    assert!(!snapshot.entity_scan_capped);
    assert_eq!(snapshot.entity_scan_frame_age, 3);
    assert_eq!(snapshot.entity_scan_status, CounterMeasurementStatus::Stale);
    assert_eq!(snapshot.edge_segments, 950);
    assert_eq!(snapshot.feature_edge_boundary_segments, 600);
    assert_eq!(snapshot.feature_edge_non_manifold_segments, 50);
    assert_eq!(snapshot.feature_edge_crease_segments, 300);
    assert_eq!(snapshot.first_visible_ms, Some(14.0));
    assert_eq!(snapshot.canonical_ready_ms, Some(32.5));
    assert_eq!(snapshot.presented_ack_ms, Some(41.2));
    assert_eq!(snapshot.material_hits, 0);
    assert_eq!(snapshot.texture_hits, 0);
}
