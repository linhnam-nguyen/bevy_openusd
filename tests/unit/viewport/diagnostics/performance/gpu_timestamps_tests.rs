use super::*;

fn active_collector(capacity: usize) -> GpuTimestampCollector {
    let mut collector = GpuTimestampCollector::new(capacity, GpuTimingAvailability::Available);
    let _ = collector.sync_collection_demand(true, false);
    collector
}

#[test]
fn probe_distinguishes_timestamp_query_support_honestly() {
    let available = GpuTimestampCollector::probe(WgpuFeatures::TIMESTAMP_QUERY, Some(1.0), 16);
    assert_eq!(available.availability(), GpuTimingAvailability::Available);
    assert_eq!(
        available.collection_state(),
        GpuTimingCollectionState::Disabled
    );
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
fn install_without_render_app_truthfully_reports_unavailable_and_disabled() {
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
    assert_eq!(
        collector.collection_state(),
        GpuTimingCollectionState::Disabled
    );
    assert_eq!(collector.latest_gpu_duration_ms(), None);
    assert!(
        !app.world()
            .resource::<GpuTimestampBridge>()
            .is_collection_enabled()
    );
}

#[test]
fn unavailable_collector_never_records_zero_or_estimated_timings() {
    let mut collector = GpuTimestampCollector::probe(WgpuFeatures::empty(), None, 8);
    let _ = collector.sync_collection_demand(true, false);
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
    assert_eq!(snapshot.p99_gpu_ms, None);
}

#[test]
fn disabled_collector_distinguishes_disabled_from_hardware_unavailable() {
    let mut collector = GpuTimestampCollector::new(8, GpuTimingAvailability::Available);
    let epoch = collector.current_epoch();

    assert_eq!(collector.availability(), GpuTimingAvailability::Available);
    assert_eq!(
        collector.collection_state(),
        GpuTimingCollectionState::Disabled
    );
    assert!(!collector.is_actively_collecting());
    assert_eq!(
        collector.record_completion(1, epoch, 4.5),
        TimestampRecordOutcome::RejectedDisabled
    );

    let snapshot = collector.snapshot();
    assert_eq!(snapshot.availability, GpuTimingAvailability::Available);
    assert_eq!(
        snapshot.collection_state,
        GpuTimingCollectionState::Disabled
    );
    assert_eq!(snapshot.sample_count, 0);
    assert_eq!(snapshot.latest_gpu_duration_ms, None);
    assert_eq!(snapshot.p99_gpu_ms, None);
}

#[test]
fn default_fixed_non_benchmark_keeps_collection_disabled_and_ring_uninitialized() {
    let bridge = GpuTimestampBridge(Arc::new(SharedGpuTimestampChannel::new(
        GpuTimingAvailability::Available,
    )));
    let mut app = App::new();
    app.insert_resource(DisplayToggles::default())
        .insert_resource(GpuTimestampCollector::new(
            8,
            GpuTimingAvailability::Available,
        ))
        .insert_resource(bridge.clone())
        .add_systems(Update, sync_gpu_timestamp_epoch_system);

    app.update();

    let collector = app.world().resource::<GpuTimestampCollector>();
    assert_eq!(collector.availability(), GpuTimingAvailability::Available);
    assert_eq!(
        collector.collection_state(),
        GpuTimingCollectionState::Disabled
    );
    assert!(!bridge.is_collection_enabled());

    let ring = RenderGpuTimestampRing::default();
    assert!(!ring.initialized);
    assert!(!ring.has_in_flight_slots());
}

#[test]
fn adaptive_benchmark_and_native_profile_each_enable_gpu_timestamp_collection() {
    // Adaptive quality policy enables collection.
    let adaptive_toggles = DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            quality_policy: QualityPolicy::Adaptive,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(consumer_demands_gpu_timestamps(
        None,
        Some(&adaptive_toggles),
        None
    ));

    // Fixed quality policy without benchmark or native profiling keeps it disabled.
    let fixed_toggles = DisplayToggles::default();
    assert!(!consumer_demands_gpu_timestamps(
        None,
        Some(&fixed_toggles),
        None
    ));

    // BenchmarkLaunchConfig enables collection even when quality policy is Fixed.
    let benchmark = BenchmarkLaunchConfig {
        scenario: None,
        renderer_matrix: false,
        mesh_profile: false,
        warmup_frames: 1,
        target_frames: 10,
        output_path: None,
        label: "test".to_owned(),
        width: 640,
        height: 480,
        requested_fps: 60.0,
        asset_path: None,
        client_ready_file: None,
        measurement_start_file: None,
        measurement_idle_file: None,
        measurement_complete_file: None,
    };
    assert!(consumer_demands_gpu_timestamps(
        Some(&benchmark),
        Some(&fixed_toggles),
        None
    ));

    // Explicit native diagnostic profiling enables collection even under Fixed policy.
    let native_profiling = NativeDiagnosticsProfiling;
    assert!(consumer_demands_gpu_timestamps(
        None,
        Some(&fixed_toggles),
        Some(&native_profiling)
    ));

    // Verify end-to-end sync activation in an ECS App.
    let bridge = GpuTimestampBridge(Arc::new(SharedGpuTimestampChannel::new(
        GpuTimingAvailability::Available,
    )));
    let mut app = App::new();
    app.insert_resource(fixed_toggles)
        .insert_resource(NativeDiagnosticsProfiling)
        .insert_resource(GpuTimestampCollector::new(
            8,
            GpuTimingAvailability::Available,
        ))
        .insert_resource(bridge.clone())
        .add_systems(Update, sync_gpu_timestamp_epoch_system);

    app.update();
    assert!(bridge.is_collection_enabled());
    assert_eq!(
        app.world()
            .resource::<GpuTimestampCollector>()
            .collection_state(),
        GpuTimingCollectionState::Active
    );
}

#[test]
fn disable_drains_in_flight_slots_safely_and_reenable_advances_epoch() {
    let bridge = GpuTimestampBridge(Arc::new(SharedGpuTimestampChannel::new(
        GpuTimingAvailability::Available,
    )));
    let mut app = App::new();
    app.insert_resource(DisplayToggles {
        renderer: viewport_protocol::RendererConfiguration {
            quality_policy: QualityPolicy::Adaptive,
            ..Default::default()
        },
        ..Default::default()
    })
    .insert_resource(GpuTimestampCollector::new(
        8,
        GpuTimingAvailability::Available,
    ))
    .insert_resource(bridge.clone())
    .add_systems(Update, sync_gpu_timestamp_epoch_system);

    // Frame 1: Adaptive enables collection and advances epoch.
    app.update();
    assert!(bridge.is_collection_enabled());
    let active_epoch = bridge.current_epoch();
    assert_eq!(
        app.world()
            .resource::<GpuTimestampCollector>()
            .collection_state(),
        GpuTimingCollectionState::Active
    );

    // Simulate two in-flight GPU timestamp slots and one completed sample.
    bridge.0.set_in_flight_slot_count(2);
    bridge.0.push_completion(1, active_epoch, 6.5);
    app.update();
    assert_eq!(
        app.world()
            .resource::<GpuTimestampCollector>()
            .latest_gpu_duration_ms(),
        Some(6.5)
    );

    // Switch Adaptive -> Fixed while 2 slots are still in flight.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = QualityPolicy::Fixed;
    // Queue a late completion that arrived just as collection disabled.
    bridge.0.push_completion(2, active_epoch, 7.2);
    app.update();

    assert!(!bridge.is_collection_enabled());
    let collector = app.world().resource::<GpuTimestampCollector>();
    assert_eq!(
        collector.collection_state(),
        GpuTimingCollectionState::Draining
    );
    assert_eq!(collector.latest_gpu_duration_ms(), None);
    assert_eq!(bridge.0.pending_completion_count.load(Ordering::Acquire), 0);

    // Simulate both in-flight slots draining via MAP_READY and MAP_FAILED.
    let ready_status = Arc::new(AtomicU8::new(MAP_READY));
    let mut ready_slot = TimestampSlotState::InFlight {
        submission_id: 3,
        epoch: active_epoch,
        status: ready_status,
    };
    let failed_status = Arc::new(AtomicU8::new(MAP_FAILED));
    let mut failed_slot = TimestampSlotState::InFlight {
        submission_id: 4,
        epoch: active_epoch,
        status: failed_status,
    };
    assert_eq!(
        ready_slot.poll_harvest(),
        SlotHarvestAction::ReadAndUnmap {
            submission_id: 3,
            epoch: active_epoch,
        }
    );
    assert_eq!(failed_slot.poll_harvest(), SlotHarvestAction::FailedRelease);
    assert!(matches!(ready_slot, TimestampSlotState::Free));
    assert!(matches!(failed_slot, TimestampSlotState::Free));
    bridge.0.set_in_flight_slot_count(0);

    app.update();
    assert_eq!(
        app.world()
            .resource::<GpuTimestampCollector>()
            .collection_state(),
        GpuTimingCollectionState::Disabled
    );

    // Re-enable collection: device epoch advances and pre-disable completions are retired.
    app.world_mut()
        .resource_mut::<DisplayToggles>()
        .renderer
        .quality_policy = QualityPolicy::Adaptive;
    app.update();
    let reenabled_epoch = bridge.current_epoch();
    assert!(reenabled_epoch.device_epoch > active_epoch.device_epoch);

    bridge.0.push_completion(5, active_epoch, 99.0);
    bridge.0.push_completion(6, reenabled_epoch, 4.25);
    app.update();

    let snapshot = app.world().resource::<GpuTimestampCollector>().snapshot();
    assert_eq!(snapshot.collection_state, GpuTimingCollectionState::Active);
    assert_eq!(snapshot.sample_count, 1);
    assert_eq!(snapshot.retired_stale_samples, 1);
    assert_eq!(snapshot.latest_gpu_duration_ms, Some(4.25));
}

#[test]
fn bounded_ring_evicts_oldest_and_counts_drops_without_blocking() {
    let mut collector = active_collector(3);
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
    assert!(snapshot.p99_gpu_ms.is_some_and(|p99| p99 >= 7.9));
}

#[test]
fn scene_and_device_epoch_switches_retire_stale_out_of_order_completions() {
    let mut collector = active_collector(8);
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
    let mut collector = active_collector(4);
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
