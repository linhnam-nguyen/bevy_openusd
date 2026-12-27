use super::*;

fn sample(
    epoch: u64,
    cpu_ms: f64,
    gpu_ms: Option<f64>,
    condition: FrameSampleCondition,
) -> GovernorFrameSample {
    GovernorFrameSample {
        epoch,
        target_frame_ms: 16.666,
        cpu_duration_ms: cpu_ms,
        gpu_duration_ms: gpu_ms,
        gpu_timing_available: gpu_ms.is_some(),
        upload_duration_ms: None,
        submitted_draw_batches: Some(200),
        submitted_triangles: Some(100_000),
        draw_counters_complete: true,
        includes_gpu_indirect_culling: false,
        condition,
    }
}

fn drive_downgrade(governor: &mut ViewQualityGovernor, obs: GovernorFrameSample, steps: usize) {
    let mut now = Instant::now();
    for _ in 0..steps {
        let _ = governor.observe(obs, now);
        now += Duration::from_millis(60);
    }
}

#[test]
fn fixed_policy_never_downgrades_and_keeps_baseline_directives_under_slow_frames() {
    let mut governor = ViewQualityGovernor::default();
    let start = Instant::now();
    for step in 0..24 {
        let outcome = governor.observe(
            sample(0, 40.0, Some(45.0), FrameSampleCondition::SteadyState),
            start + Duration::from_millis(step * 50),
        );
        assert_eq!(outcome, GovernorStepOutcome::FixedUnchanged);
        assert_eq!(governor.current_level(), AdaptiveQualityLevel::Full);
        assert_eq!(governor.directives(), AdaptiveQualityDirectives::baseline());
    }
}

#[test]
fn adaptive_policy_enforces_hysteresis_settle_interval_and_quality_floor() {
    let mut governor = ViewQualityGovernor::default();
    governor.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Medium);
    let mut now = Instant::now();

    // 5 slow samples are below the 6-sample slow threshold.
    for _ in 0..5 {
        assert_eq!(
            governor.observe(
                sample(0, 30.0, None, FrameSampleCondition::SteadyState),
                now
            ),
            GovernorStepOutcome::Steady
        );
        now += Duration::from_millis(20);
    }
    // 6th slow sample triggers downgrade Full -> High.
    assert_eq!(
        governor.observe(
            sample(0, 30.0, None, FrameSampleCondition::SteadyState),
            now
        ),
        GovernorStepOutcome::Downgraded(AdaptiveQualityLevel::High)
    );

    // Within 250ms settle interval, additional slow samples must not downgrade again.
    for _ in 0..6 {
        now += Duration::from_millis(20);
        assert_eq!(
            governor.observe(
                sample(0, 30.0, None, FrameSampleCondition::SteadyState),
                now
            ),
            GovernorStepOutcome::Steady
        );
    }

    // After 250ms settle interval has elapsed, next slow sample downgrades High -> Medium.
    now += Duration::from_millis(200);
    assert_eq!(
        governor.observe(
            sample(0, 30.0, None, FrameSampleCondition::SteadyState),
            now
        ),
        GovernorStepOutcome::Downgraded(AdaptiveQualityLevel::Medium)
    );

    // Floor is Medium: further slow samples never descend to Low.
    for _ in 0..10 {
        now += Duration::from_millis(100);
        assert_eq!(
            governor.observe(
                sample(0, 35.0, None, FrameSampleCondition::SteadyState),
                now
            ),
            GovernorStepOutcome::Steady
        );
        assert_eq!(governor.current_level(), AdaptiveQualityLevel::Medium);
    }

    // Fast recovery requires sustained < 0.80 * target frames (12 fast streak once EWMA drops).
    let mut upgraded = false;
    for _ in 0..25 {
        now += Duration::from_millis(40);
        if governor.observe(sample(0, 5.0, None, FrameSampleCondition::SteadyState), now)
            == GovernorStepOutcome::Upgraded(AdaptiveQualityLevel::High)
        {
            upgraded = true;
            break;
        }
    }
    assert!(upgraded);
    assert_eq!(governor.current_level(), AdaptiveQualityLevel::High);
}

#[test]
fn bottleneck_classification_requires_complete_verified_provenance() {
    let mut governor = ViewQualityGovernor::default();
    let now = Instant::now();

    // Missing GPU timestamps with slow CPU => CpuSubmit (never Gpu*).
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: Some(5_000_000),
            submitted_draw_batches: Some(10_000),
            ..sample(0, 28.0, None, FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::CpuSubmit);

    // Real GPU timestamps + verified high triangle/draw pressure => GpuGeometry.
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: Some(1_000_000),
            submitted_draw_batches: Some(3_000),
            ..sample(0, 8.0, Some(25.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuGeometry);

    // Real GPU timestamps + complete uncapped non-indirect low geometry => GpuPixel.
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: Some(5_000),
            submitted_draw_batches: Some(10),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: false,
            ..sample(0, 6.0, Some(24.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuPixel);

    // Incomplete/stale/capped/main-world-only counters must NEVER guess GpuPixel.
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: Some(0),
            submitted_draw_batches: Some(0),
            draw_counters_complete: false,
            includes_gpu_indirect_culling: false,
            ..sample(0, 6.0, Some(24.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuUnknown);

    // Indirect GPU-culled draws with unknown triangle count must NEVER guess GpuPixel.
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: None,
            submitted_draw_batches: Some(25),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: true,
            ..sample(0, 6.0, Some(24.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuUnknown);

    // Indirect GPU-culled draws whose verified batch count already exceeds threshold => GpuGeometry.
    let _ = governor.observe(
        GovernorFrameSample {
            submitted_triangles: None,
            submitted_draw_batches: Some(2_500),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: true,
            ..sample(0, 6.0, Some(24.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuGeometry);

    // Dominant per-frame upload duration => Upload.
    let _ = governor.observe(
        GovernorFrameSample {
            upload_duration_ms: Some(12.0),
            ..sample(0, 15.0, Some(4.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::Upload);
}

#[test]
fn directives_route_adaptation_by_bottleneck_and_restore_baseline_on_fixed() {
    let baseline = AdaptiveQualityDirectives::baseline();

    // 1. Upload bottleneck throttles upload/streaming only; shadows, edges, and LOD stay baseline.
    let mut upload_gov = ViewQualityGovernor::default();
    upload_gov.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
    drive_downgrade(
        &mut upload_gov,
        GovernorFrameSample {
            upload_duration_ms: Some(18.0),
            ..sample(0, 24.0, Some(5.0), FrameSampleCondition::SteadyState)
        },
        18,
    );
    assert_eq!(upload_gov.bottleneck(), BottleneckKind::Upload);
    assert!(upload_gov.current_level() >= AdaptiveQualityLevel::Medium);
    let upload_dir = upload_gov.directives();
    assert!(upload_dir.upload_budget_scale < 1.0);
    assert!(upload_dir.visual_streaming_rate_scale < 1.0);
    assert_eq!(upload_dir.edge_budget_scale, baseline.edge_budget_scale);
    assert_eq!(upload_dir.lod_threshold_scale, baseline.lod_threshold_scale);
    assert_eq!(upload_dir.shadow_cascade_cap, baseline.shadow_cascade_cap);
    assert_eq!(
        upload_dir.shadow_distance_scale,
        baseline.shadow_distance_scale
    );
    assert_eq!(
        upload_dir.shadow_map_size_scale,
        baseline.shadow_map_size_scale
    );

    // 2. GpuPixel bottleneck scales shadows while keeping upload/streaming/LOD/edges baseline.
    let mut pixel_gov = ViewQualityGovernor::default();
    pixel_gov.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
    drive_downgrade(
        &mut pixel_gov,
        GovernorFrameSample {
            submitted_draw_batches: Some(25),
            submitted_triangles: Some(10_000),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: false,
            ..sample(0, 6.0, Some(30.0), FrameSampleCondition::SteadyState)
        },
        18,
    );
    assert_eq!(pixel_gov.bottleneck(), BottleneckKind::GpuPixel);
    let pixel_dir = pixel_gov.directives();
    assert!(pixel_dir.shadow_cascade_cap < baseline.shadow_cascade_cap);
    assert!(pixel_dir.shadow_distance_scale < 1.0);
    assert!(pixel_dir.shadow_map_size_scale < 1.0);
    assert_eq!(pixel_dir.upload_budget_scale, 1.0);
    assert_eq!(pixel_dir.visual_streaming_rate_scale, 1.0);
    assert_eq!(pixel_dir.lod_threshold_scale, 1.0);
    assert_eq!(pixel_dir.edge_budget_scale, 1.0);

    // 3. GpuGeometry bottleneck scales LOD, shadows, and edges while leaving upload baseline.
    let mut geom_gov = ViewQualityGovernor::default();
    geom_gov.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
    drive_downgrade(
        &mut geom_gov,
        GovernorFrameSample {
            submitted_draw_batches: Some(3_000),
            submitted_triangles: Some(1_000_000),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: false,
            ..sample(0, 6.0, Some(30.0), FrameSampleCondition::SteadyState)
        },
        18,
    );
    assert_eq!(geom_gov.bottleneck(), BottleneckKind::GpuGeometry);
    let geom_dir = geom_gov.directives();
    assert!(geom_dir.edge_budget_scale < 1.0);
    assert!(geom_dir.lod_threshold_scale > 1.0);
    assert!(geom_dir.shadow_cascade_cap < baseline.shadow_cascade_cap);
    assert!(geom_dir.shadow_distance_scale < 1.0);
    assert_eq!(geom_dir.upload_budget_scale, 1.0);
    assert_eq!(geom_dir.visual_streaming_rate_scale, 1.0);
    assert!(matches!(
        geom_dir.resolution_sampling,
        ResolutionSamplingAdaptation::RetainedFixed { .. }
    ));

    // Switching back to Fixed immediately restores exact baseline directives.
    geom_gov.sync_configuration(QualityPolicy::Fixed, QualityFloor::Low);
    assert_eq!(geom_gov.directives(), baseline);
}

#[test]
fn ignores_stale_warmup_resize_vsync_and_invalid_samples_and_resets_on_epoch() {
    let mut governor = ViewQualityGovernor::default();
    governor.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
    governor.reset_for_epoch(3);
    let now = Instant::now();

    for invalid_sample in [
        sample(2, 40.0, None, FrameSampleCondition::SteadyState),
        sample(3, 40.0, None, FrameSampleCondition::Warmup),
        sample(3, 40.0, None, FrameSampleCondition::ResizeTransition),
        sample(3, 40.0, None, FrameSampleCondition::VsyncClamped),
        sample(3, f64::NAN, None, FrameSampleCondition::SteadyState),
        sample(3, -1.0, None, FrameSampleCondition::SteadyState),
    ] {
        assert_eq!(
            governor.observe(invalid_sample, now),
            GovernorStepOutcome::Ignored
        );
    }
    assert_eq!(governor.current_level(), AdaptiveQualityLevel::Full);
}

#[test]
fn resize_transition_resets_ewma_and_slow_streak_window() {
    let mut governor = ViewQualityGovernor::default();
    governor.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Low);
    let mut now = Instant::now();

    // Accumulate 5 slow samples (1 shy of downgrade threshold 6).
    for _ in 0..5 {
        assert_eq!(
            governor.observe(
                sample(0, 30.0, None, FrameSampleCondition::SteadyState),
                now
            ),
            GovernorStepOutcome::Steady
        );
        now += Duration::from_millis(20);
    }

    // Resize transition must reset the EWMA/streak window so the next single
    // slow frame cannot immediately trigger a downgrade from stale history.
    assert_eq!(
        governor.observe(
            sample(0, 30.0, None, FrameSampleCondition::ResizeTransition),
            now
        ),
        GovernorStepOutcome::Ignored
    );
    now += Duration::from_millis(20);
    assert_eq!(
        governor.observe(
            sample(0, 30.0, None, FrameSampleCondition::SteadyState),
            now
        ),
        GovernorStepOutcome::Steady
    );
    assert_eq!(governor.current_level(), AdaptiveQualityLevel::Full);
}

#[test]
fn demand_scheduler_preserves_continuous_mode_and_gates_demand_driven_waits() {
    let configured = Some(Duration::from_millis(16));

    let continuous = DemandRenderScheduler::default();
    assert_eq!(continuous.next_wait(configured), configured);

    let mut demand = DemandRenderScheduler::new(SchedulerMode::DemandDriven);
    // Clean demand-driven tick returns the full idle poll interval so callers
    // subtracting frame step cost achieve a steady 10 Hz poll cadence.
    assert_eq!(
        demand.next_wait(configured),
        Some(DEFAULT_IDLE_POLL_INTERVAL)
    );
    demand.record_rendered();
    assert_eq!(
        demand.next_wait(configured),
        Some(DEFAULT_IDLE_POLL_INTERVAL)
    );
    // Marking dirty immediately restores active cadence wait until consumed.
    demand.mark_dirty(DirtyReason::CameraOrInput);
    assert_eq!(demand.next_wait(configured), configured);
    demand.record_rendered();
    assert_eq!(
        demand.next_wait(configured),
        Some(DEFAULT_IDLE_POLL_INTERVAL)
    );
}

#[test]
fn demand_scheduler_idle_loop_maintains_steady_poll_period_without_double_counting() {
    let mut demand = DemandRenderScheduler::new(SchedulerMode::DemandDriven);
    let configured = Some(Duration::from_millis(16));
    let step_cost = Duration::from_millis(2);

    // Simulate consecutive idle iterations matching run_headless and native::step,
    // where each caller subtracts step_cost from the returned target interval.
    let mut sleeps = Vec::new();
    for _ in 0..3 {
        let wait = demand
            .next_wait(configured)
            .expect("demand mode returns an idle poll interval");
        demand.record_rendered();
        sleeps.push(wait.saturating_sub(step_cost));
    }

    let expected_sleep = DEFAULT_IDLE_POLL_INTERVAL - step_cost;
    assert_eq!(sleeps, vec![expected_sleep, expected_sleep, expected_sleep]);
}

#[test]
fn same_workload_compares_fixed_and_adaptive_policies_with_production_percentiles() {
    use crate::diagnostics::performance::aggregate::calculate_percentile;

    let frame_cpu_ms = [
        24.0, 26.0, 28.0, 30.0, 32.0, 34.0, 35.0, 36.0, 37.0, 38.0, 39.0, 40.0, 41.0, 42.0, 43.0,
        44.0,
    ];
    let mut sorted = frame_cpu_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let p50 = calculate_percentile(&sorted, 0.50);
    let p95 = calculate_percentile(&sorted, 0.95);
    assert!(p50 > 16.666 && p95 >= p50);

    let mut fixed = ViewQualityGovernor::default();
    fixed.sync_configuration(QualityPolicy::Fixed, QualityFloor::Medium);
    let mut adaptive = ViewQualityGovernor::default();
    adaptive.sync_configuration(QualityPolicy::Adaptive, QualityFloor::Medium);

    let start = Instant::now();
    for (idx, &cpu_ms) in frame_cpu_ms.iter().enumerate() {
        let now = start + Duration::from_millis((idx as u64) * 50);
        let obs = sample(0, cpu_ms, None, FrameSampleCondition::SteadyState);
        let _ = fixed.observe(obs, now);
        let _ = adaptive.observe(obs, now);
    }

    assert_eq!(fixed.current_level(), AdaptiveQualityLevel::Full);
    assert_eq!(fixed.directives().edge_budget_scale, 1.0);
    assert!(adaptive.current_level() > AdaptiveQualityLevel::Full);
    assert!(adaptive.current_level() <= AdaptiveQualityLevel::Medium);
    assert!(adaptive.directives().edge_budget_scale < 1.0);
}
