use super::*;

#[test]
fn aggregation_median_p95_and_p99_calculation() {
    let samples: Vec<FrameSample> = (1..=100)
        .map(|i| FrameSample {
            frame_index: i,
            cpu_duration_ms: i as f64,
            wall_interval_ms: Some((i as f64) * 2.0),
            gpu_duration_ms: None,
        })
        .collect();

    let agg = aggregate_frames(&samples, 10);
    assert_eq!(agg.warmup_frames, 10);
    assert_eq!(agg.measured_frames, 90);
    assert!((agg.median_frame_ms - 55.5).abs() < 0.1);
    assert!((agg.p95_frame_ms - 95.55).abs() < 0.1);
    assert!((agg.p99_frame_ms - 99.11).abs() < 0.1);
    assert!((agg.wall_p99_ms - 198.22).abs() < 0.1);
    assert_eq!(agg.gpu_p99_frame_ms, None);
    assert_eq!(agg.min_frame_ms, 11.0);
    assert_eq!(agg.max_frame_ms, 100.0);
    assert!(agg.actual_renderer_fps > 0.0);
}

#[test]
fn empty_sample_behavior_returns_zeroes_without_panic() {
    let agg = aggregate_frames(&[], 0);
    assert_eq!(agg.measured_frames, 0);
    assert_eq!(agg.median_frame_ms, 0.0);
    assert_eq!(agg.p99_frame_ms, 0.0);
    assert_eq!(agg.wall_p99_ms, 0.0);
    assert_eq!(agg.avg_fps, 0.0);
    assert_eq!(agg.gpu_median_frame_ms, None);
    assert_eq!(agg.gpu_p95_frame_ms, None);
    assert_eq!(agg.gpu_p99_frame_ms, None);
}

#[test]
fn aggregation_computes_real_gpu_percentiles_when_present_and_ignores_non_finite() {
    let samples = vec![
        FrameSample {
            frame_index: 1,
            cpu_duration_ms: 4.0,
            wall_interval_ms: Some(16.0),
            gpu_duration_ms: Some(2.0),
        },
        FrameSample {
            frame_index: 2,
            cpu_duration_ms: 5.0,
            wall_interval_ms: Some(16.0),
            gpu_duration_ms: Some(6.0),
        },
        FrameSample {
            frame_index: 3,
            cpu_duration_ms: 6.0,
            wall_interval_ms: Some(16.0),
            gpu_duration_ms: Some(10.0),
        },
        FrameSample {
            frame_index: 4,
            cpu_duration_ms: 7.0,
            wall_interval_ms: Some(16.0),
            gpu_duration_ms: Some(f64::NAN),
        },
    ];

    let agg = aggregate_frames(&samples, 0);
    assert_eq!(agg.gpu_median_frame_ms, Some(6.0));
    assert!(
        agg.gpu_p95_frame_ms
            .is_some_and(|p95| (p95 - 9.6).abs() < 0.01)
    );
    assert!(
        agg.gpu_p99_frame_ms
            .is_some_and(|p99| (p99 - 9.92).abs() < 0.01)
    );
}
