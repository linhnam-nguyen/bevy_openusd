use super::*;

#[test]
fn probe_distinguishes_timestamp_query_support_honestly() {
    let available = GpuTimestampCollector::probe(WgpuFeatures::TIMESTAMP_QUERY, Some(1.0), 16);
    assert_eq!(available.availability(), GpuTimingAvailability::Available);
    assert_eq!(available.latest_gpu_duration_ms(), None);

    let unavailable = GpuTimestampCollector::probe(WgpuFeatures::empty(), Some(1.0), 16);
    assert_eq!(
        unavailable.availability(),
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::MissingTimestampQueryFeature,
        }
    );
    assert_eq!(unavailable.latest_gpu_duration_ms(), None);

    let invalid_period = GpuTimestampCollector::probe(WgpuFeatures::TIMESTAMP_QUERY, Some(0.0), 16);
    assert_eq!(
        invalid_period.availability(),
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::InvalidTimestampPeriod,
        }
    );
}

#[test]
fn install_without_render_app_truthfully_reports_unavailable() {
    let mut app = App::new();
    install(&mut app);
    app.update();

    let collector = app.world().resource::<GpuTimestampCollector>();
    assert_eq!(
        collector.availability(),
        GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        }
    );
    assert_eq!(collector.latest_gpu_duration_ms(), None);
}

#[test]
fn unavailable_collector_never_records_zero_or_estimated_timings() {
    let mut collector = GpuTimestampCollector::probe(WgpuFeatures::empty(), None, 8);
    let epoch = collector.current_epoch();

    assert_eq!(
        collector.record_completion(1, epoch, 4.2),
        TimestampRecordOutcome::RejectedUnavailable
    );
    assert_eq!(collector.latest_gpu_duration_ms(), None);

    let snapshot = collector.snapshot();
    assert_eq!(snapshot.sample_count, 0);
    assert_eq!(snapshot.latest_gpu_duration_ms, None);
    assert_eq!(snapshot.median_gpu_ms, None);
    assert_eq!(snapshot.p95_gpu_ms, None);
}

#[test]
fn bounded_ring_evicts_oldest_and_counts_drops_without_blocking() {
    let mut collector = GpuTimestampCollector::new(3, GpuTimingAvailability::Available);
    let epoch = collector.current_epoch();

    assert_eq!(
        collector.record_completion(1, epoch, 2.0),
        TimestampRecordOutcome::Recorded
    );
    assert_eq!(
        collector.record_completion(2, epoch, 4.0),
        TimestampRecordOutcome::Recorded
    );
    assert_eq!(
        collector.record_completion(3, epoch, 6.0),
        TimestampRecordOutcome::Recorded
    );
    assert_eq!(
        collector.record_completion(4, epoch, 8.0),
        TimestampRecordOutcome::Recorded
    );

    assert_eq!(collector.snapshot().dropped_samples, 1);
    assert_eq!(collector.latest_gpu_sample(), Some((4, 8.0)));
    assert_eq!(collector.latest_gpu_duration_ms(), Some(8.0));
    let snapshot = collector.snapshot();
    assert_eq!(snapshot.sample_count, 3);
    assert_eq!(snapshot.latest_submission_id, Some(4));
    assert_eq!(snapshot.median_gpu_ms, Some(6.0));
    assert!(snapshot.p95_gpu_ms.is_some_and(|p95| p95 >= 7.5));
}

#[test]
fn scene_and_device_epoch_switches_retire_stale_out_of_order_completions() {
    let mut collector = GpuTimestampCollector::new(8, GpuTimingAvailability::Available);
    let initial_epoch = collector.current_epoch();
    assert_eq!(
        collector.record_completion(1, initial_epoch, 3.0),
        TimestampRecordOutcome::Recorded
    );

    collector.sync_scene_epoch(2);
    assert_eq!(collector.latest_gpu_duration_ms(), None);
    assert_eq!(
        collector.record_completion(2, initial_epoch, 99.0),
        TimestampRecordOutcome::RetiredStaleEpoch
    );
    assert_eq!(collector.snapshot().retired_stale_samples, 1);

    let scene_two_epoch = collector.current_epoch();
    assert_eq!(
        collector.record_completion(3, scene_two_epoch, 5.5),
        TimestampRecordOutcome::Recorded
    );
    assert_eq!(collector.latest_gpu_duration_ms(), Some(5.5));

    // Device availability transition advances device epoch and clears stale samples.
    collector.apply_device_availability(GpuTimingAvailability::Unavailable {
        reason: GpuTimingUnavailableReason::InvalidTimestampPeriod,
    });
    assert_eq!(collector.latest_gpu_duration_ms(), None);
    collector.apply_device_availability(GpuTimingAvailability::Available);
    assert_eq!(
        collector.record_completion(4, scene_two_epoch, 7.0),
        TimestampRecordOutcome::RetiredStaleEpoch
    );
    assert_eq!(collector.snapshot().retired_stale_samples, 2);
}

#[test]
fn non_finite_and_negative_durations_are_rejected_explicitly() {
    let mut collector = GpuTimestampCollector::new(4, GpuTimingAvailability::Available);
    let epoch = collector.current_epoch();

    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1] {
        assert_eq!(
            collector.record_completion(1, epoch, invalid),
            TimestampRecordOutcome::RejectedInvalid
        );
    }
    assert_eq!(collector.snapshot().invalid_samples, 4);
    assert_eq!(collector.latest_gpu_duration_ms(), None);
}

#[test]
fn decode_frame_duration_ms_validates_byte_order_period_scaling_and_zero_or_inverted_ticks() {
    let encode = |start: u64, end: u64| -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&start.to_le_bytes());
        bytes[8..16].copy_from_slice(&end.to_le_bytes());
        bytes
    };

    // Valid little-endian [start, end] with ns-to-ms scaling:
    // (2_501_000 - 1_000) ticks * 2.0 ns / 1_000_000 = 5.0 ms.
    let valid = encode(1_000, 2_501_000);
    let ms = decode_frame_duration_ms(&valid, 2.0).expect("valid ticks decode cleanly");
    assert!((ms - 5.0).abs() < 1e-9, "decoded={ms}");

    // Inverted end < start (also catches swapped [0..8]/[8..16] slices) is rejected.
    let inverted = encode(2_501_000, 1_000);
    assert_eq!(decode_frame_duration_ms(&inverted, 2.0), None);

    // Unwritten zeroed buffer (start == 0) is rejected rather than fabricating 0.0 ms.
    assert_eq!(decode_frame_duration_ms(&encode(0, 0), 1.0), None);
    assert_eq!(decode_frame_duration_ms(&encode(0, 5_000), 1.0), None);

    // Invalid timestamp period is rejected.
    assert_eq!(decode_frame_duration_ms(&valid, 0.0), None);
    assert_eq!(decode_frame_duration_ms(&valid, -1.0), None);
    assert_eq!(decode_frame_duration_ms(&valid, f32::NAN), None);
}

#[test]
fn failed_readback_map_releases_slot_back_to_free_and_syncs_counters() {
    let epoch = RenderTimingEpoch {
        scene_epoch: 1,
        device_epoch: 0,
    };
    let status = Arc::new(AtomicU8::new(MAP_PENDING));
    let mut state = TimestampSlotState::InFlight {
        submission_id: 7,
        epoch,
        status: status.clone(),
    };

    // Pending readback remains InFlight.
    assert_eq!(state.poll_harvest(), SlotHarvestAction::StillPending);
    assert!(matches!(state, TimestampSlotState::InFlight { .. }));

    // Failed readback transitions slot back to Free so the ring cannot wedge permanently.
    status.store(MAP_FAILED, Ordering::Release);
    assert_eq!(state.poll_harvest(), SlotHarvestAction::FailedRelease);
    assert!(matches!(state, TimestampSlotState::Free));

    // Ready readback returns submission/epoch and transitions slot back to Free.
    let ready_status = Arc::new(AtomicU8::new(MAP_READY));
    let mut ready_state = TimestampSlotState::InFlight {
        submission_id: 9,
        epoch,
        status: ready_status,
    };
    assert_eq!(
        ready_state.poll_harvest(),
        SlotHarvestAction::ReadAndUnmap {
            submission_id: 9,
            epoch,
        }
    );
    assert!(matches!(ready_state, TimestampSlotState::Free));

    // Verify render-side invalid and drop counters propagate through epoch sync.
    let bridge = GpuTimestampBridge(Arc::new(SharedGpuTimestampChannel::new(
        GpuTimingAvailability::Available,
    )));
    bridge.0.render_dropped.fetch_add(2, Ordering::Relaxed);
    bridge.0.render_invalid.fetch_add(3, Ordering::Relaxed);

    let mut app = App::new();
    app.insert_resource(GpuTimestampCollector::new(
        8,
        GpuTimingAvailability::Available,
    ))
    .insert_resource(bridge)
    .add_systems(Update, sync_gpu_timestamp_epoch_system);
    app.update();

    let snapshot = app.world().resource::<GpuTimestampCollector>().snapshot();
    assert_eq!(snapshot.dropped_samples, 2);
    assert_eq!(snapshot.invalid_samples, 3);
}
