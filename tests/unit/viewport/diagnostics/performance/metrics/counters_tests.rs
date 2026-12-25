use super::*;

#[test]
fn reset_preserves_configuration_flags() {
    let mut counters = RendererCounters {
        configuration_grid_enabled: false,
        grid_structural_rebuilds: 42,
        semantic_snapshot_clones: 15,
        ..Default::default()
    };

    counters.reset();

    assert_eq!(counters.grid_structural_rebuilds, 0);
    assert_eq!(counters.semantic_snapshot_clones, 0);
    assert!(!counters.configuration_grid_enabled);
}

#[test]
fn query_latency_percentiles_are_derived_from_completed_samples() {
    let mut counters = RendererCounters::default();
    counters.record_query_latency_ms(9.0);
    counters.record_query_latency_ms(1.0);
    counters.record_query_latency_ms(5.0);

    counters.finalize_query_latency();

    assert_eq!(counters.query_median_latency_ms, Some(5.0));
    assert_eq!(counters.query_p95_latency_ms, Some(8.6));
}

#[test]
fn vsync_clamped_distinguishes_fast_vsync_wait_from_cpu_saturation_and_headless() {
    let target_ms = 16.666;
    // Fast 2 ms CPU frame sleeping on active VSync at ~16.67 ms wall => VSync clamped.
    assert!(is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        None,
        Some(16.65),
        2.0,
        target_ms
    ));
    // Heavy 16.5 ms CPU frame at ~16.65 ms wall => genuinely CPU-bound, NOT VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        None,
        Some(16.65),
        16.5,
        target_ms
    ));
    // Headless / non-VSync target => NEVER VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Inactive,
        None,
        Some(16.65),
        2.0,
        target_ms
    ));
    // Real GPU duration present => NEVER VSync clamped.
    assert!(!is_vsync_clamped_sample(
        SurfaceVsyncMode::Active,
        Some(12.0),
        Some(16.65),
        2.0,
        target_ms
    ));
}

#[test]
fn gpu_duration_sample_deduplicates_unchanged_submissions_across_frames() {
    let mut last_id = None;

    // First completion for submission #1 is emitted once.
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 4.25))),
        Some(4.25)
    );
    // Repeated poll before a newer submission completes returns None (no duplicate skew).
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 4.25))),
        None
    );
    // Advancing to submission #2 emits the fresh GPU duration.
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((2, 5.5))),
        Some(5.5)
    );
    // Clearing samples (e.g. epoch reset) clears the cursor so submission #1 on a new device emits.
    assert_eq!(advance_gpu_duration_sample(&mut last_id, None), None);
    assert_eq!(
        advance_gpu_duration_sample(&mut last_id, Some((1, 3.0))),
        Some(3.0)
    );
}

#[test]
fn open_milestones_share_one_session_timing_origin() {
    use std::time::Duration;

    let origin = SessionTimingOrigin::default();
    std::thread::sleep(Duration::from_millis(20));

    let mut delivery = NativeDeliveryMetrics::with_origin(origin.instant());
    delivery.record_submitted(1, 1);

    let mut app = App::new();
    app.insert_resource(origin)
        .insert_resource(delivery)
        .insert_resource(RendererCounters::default())
        .insert_resource(usd_bevy::ProjectionStats {
            initial_projection_ms: Some(1.5),
            ..Default::default()
        })
        .init_resource::<Assets<Mesh>>()
        .add_systems(Last, collect_renderer_counters_system);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::new(
            bevy::mesh::PrimitiveTopology::TriangleList,
            bevy::asset::RenderAssetUsages::MAIN_WORLD,
        ));
    app.world_mut().spawn(Mesh3d(mesh_handle));

    app.update();

    let counters = app.world().resource::<RendererCounters>();
    let first_visible = counters
        .first_visible_ms
        .expect("first_visible_ms recorded");
    let canonical_ready = counters
        .canonical_ready_ms
        .expect("canonical_ready_ms recorded");
    let presented_ack = counters
        .presented_ack_ms
        .expect("presented_ack_ms recorded");

    // All three milestones must be measured from the same 20ms-old session origin
    // rather than mixing ProjectionStats duration (~1.5ms) or first-Last-frame (~0ms).
    assert!(first_visible >= 15.0, "first_visible_ms={first_visible}");
    assert!(
        canonical_ready >= 15.0,
        "canonical_ready_ms={canonical_ready}"
    );
    assert!(presented_ack >= 15.0, "presented_ack_ms={presented_ack}");
    assert!(
        presented_ack <= first_visible + 1.0,
        "presented_ack_ms={presented_ack} vs first_visible_ms={first_visible}"
    );
}
