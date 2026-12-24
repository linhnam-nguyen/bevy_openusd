use super::*;

#[test]
fn shared_gpu_route_records_zero_cpu_bytes_and_tracks_ack_generations() {
    let mut metrics = NativeDeliveryMetrics::new(NativeDeliveryRoute::SharedGpuTexture);
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);

    metrics.record_deferred();
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);
    assert_eq!(metrics.snapshot().deferred_frames, 1);

    metrics.record_submitted(7, 2);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.route, NativeDeliveryRoute::SharedGpuTexture);
    assert_eq!(snapshot.submitted_frames, 1);
    assert_eq!(snapshot.deferred_frames, 1);
    assert_eq!(snapshot.displayed_ack_generation, Some(7));
    assert_eq!(snapshot.displayed_ack_activation, Some(2));
    assert_eq!(snapshot.cpu_copy_bytes, 0);
    assert!(snapshot.first_presented_ack_ms.is_some());
}
