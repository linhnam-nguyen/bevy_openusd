use super::*;

#[test]
fn native_delivery_metrics_tracks_ack_generations_against_shared_origin() {
    let origin = Instant::now();
    let mut metrics = NativeDeliveryMetrics::with_origin(origin);
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);

    metrics.record_deferred();
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);
    assert_eq!(metrics.snapshot().deferred_frames, 1);

    metrics.record_submitted(7, 2);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.submitted_frames, 1);
    assert_eq!(snapshot.deferred_frames, 1);
    assert_eq!(snapshot.displayed_ack_generation, Some(7));
    assert_eq!(snapshot.displayed_ack_activation, Some(2));
    assert!(
        snapshot
            .first_presented_ack_ms
            .is_some_and(|ms| ms.is_finite() && ms >= 0.0)
    );
}
