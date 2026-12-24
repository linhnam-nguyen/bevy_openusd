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
