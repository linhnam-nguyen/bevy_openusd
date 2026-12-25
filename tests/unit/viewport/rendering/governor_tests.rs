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
        upload_duration_ms: None,
        rendered_triangles: 100_000,
        draw_calls: 200,
        condition,
    }
}

#[test]
fn fixed_policy_never_downgrades_under_sustained_slow_frames() {
    let mut governor = ViewQualityGovernor::default();
    let start = Instant::now();
    for step in 0..24 {
        let outcome = governor.observe(
            sample(0, 40.0, Some(45.0), FrameSampleCondition::SteadyState),
            start + Duration::from_millis(step * 50),
        );
        assert_eq!(outcome, GovernorStepOutcome::FixedUnchanged);
        assert_eq!(governor.current_level(), AdaptiveQualityLevel::Full);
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
fn bottleneck_classification_never_guesses_gpu_when_timestamps_unavailable() {
    let mut governor = ViewQualityGovernor::default();
    let now = Instant::now();

    // Missing GPU timestamps with slow CPU => CpuSubmit (never GpuGeometry/GpuPixel).
    let _ = governor.observe(
        GovernorFrameSample {
            rendered_triangles: 5_000_000,
            draw_calls: 10_000,
            ..sample(0, 28.0, None, FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::CpuSubmit);

    // Real GPU timestamps + high triangle/draw pressure => GpuGeometry.
    let _ = governor.observe(
        GovernorFrameSample {
            rendered_triangles: 1_000_000,
            draw_calls: 3_000,
            ..sample(0, 8.0, Some(25.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuGeometry);

    // Real GPU timestamps + low geometry pressure => GpuPixel.
    let _ = governor.observe(
        GovernorFrameSample {
            rendered_triangles: 5_000,
            draw_calls: 10,
            ..sample(0, 6.0, Some(24.0), FrameSampleCondition::SteadyState)
        },
        now,
    );
    assert_eq!(governor.bottleneck(), BottleneckKind::GpuPixel);

    // Dominant upload duration => Upload.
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
    assert_eq!(fixed.edge_budget_scale(), 1.0);
    assert!(adaptive.current_level() > AdaptiveQualityLevel::Full);
    assert!(adaptive.current_level() <= AdaptiveQualityLevel::Medium);
    assert!(adaptive.edge_budget_scale() < 1.0);
}
