use super::*;

#[test]
fn startup_publishes_initial_requested_and_effective_target() {
    let cadence = RendererCadence::new(Some(60));

    assert_eq!(cadence.requested_fps(), Some(60));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(60));
    assert_eq!(cadence.applied_generation(), 0);
    assert_eq!(
        cadence.wait_duration(),
        Some(Duration::from_secs_f64(1.0 / 60.0))
    );
}

#[test]
fn cadence_transitions_30_to_60_to_120_only_after_application() {
    let mut cadence = RendererCadence::new(Some(60));

    assert!(cadence.request_local(Some(30), "fps-30".to_owned()));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(60));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(30));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(30));

    assert!(cadence.request_local(Some(60), "fps-60".to_owned()));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(30));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(60));

    assert!(cadence.request_local(Some(120), "fps-120".to_owned()));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(60));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(120));
    assert_eq!(
        cadence.wait_duration(),
        Some(Duration::from_secs_f64(1.0 / 120.0))
    );
}

#[test]
fn stale_stream_generation_cannot_replace_a_newer_request() {
    let mut cadence = RendererCadence::new(Some(60));

    assert!(cadence.request_stream(Some(30), 2));
    assert!(!cadence.request_stream(Some(120), 1));
    assert_eq!(cadence.requested_fps(), Some(30));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(30));
}

#[test]
fn accepted_stream_fps_survives_a_same_frame_local_request() {
    let mut cadence = RendererCadence::new(Some(60));

    assert!(cadence.request_stream(Some(120), 2));
    assert!(!cadence.request_local(Some(60), "presentation-1".to_owned()));

    let applied = cadence
        .apply_pending()
        .expect("stream cadence must remain queued");
    assert_eq!(applied.fps, Some(120));
    assert_eq!(applied.request_id, None);
    assert_eq!(cadence.effective_renderer_target_fps(), Some(120));
}

#[test]
fn local_fps_has_explicit_priority_but_does_not_discard_stream_fps() {
    let mut cadence = RendererCadence::new(Some(60));

    assert!(cadence.request_stream(Some(120), 2));
    assert!(cadence.request_local(Some(30), "presentation-1".to_owned()));

    assert_eq!(cadence.apply_pending().unwrap().fps, Some(30));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(120));
}

#[test]
fn fps_only_stream_update_does_not_own_dimensions() {
    let mut cadence = RendererCadence::new(Some(30));
    assert!(cadence.request_stream(Some(120), 3));
    let applied = cadence.apply_pending().unwrap();

    assert_eq!(applied.fps, Some(120));
    assert_eq!(cadence.effective_renderer_target_fps(), Some(120));
    // Dimensions are intentionally absent from this resource: stream
    // resize ownership remains with OffscreenTarget.
}

#[test]
fn effective_state_is_not_published_until_pending_request_is_applied() {
    let mut cadence = RendererCadence::new(Some(60));
    assert!(cadence.request_local(None, "uncapped".to_owned()));

    assert_eq!(cadence.effective_renderer_target_fps(), Some(60));
    let applied = cadence.apply_pending().unwrap();
    assert!(applied.changed);
    assert_eq!(applied.request_id.as_deref(), Some("uncapped"));
    assert_eq!(cadence.effective_renderer_target_fps(), None);
}

#[test]
fn demand_scheduler_idles_without_remote_subscriber_and_stays_dirty_when_stream_or_fly_to_active() {
    use crate::transport::FrameTransportResource;
    use crate::viewport::navigation::camera::FlyTo;
    use viewport_streaming::FrameTransportMetrics;

    let idle_wait = Some(Duration::from_millis(100));
    let active_wait = Some(Duration::from_secs_f64(1.0 / 30.0));

    let mut world = bevy::prelude::World::new();
    // Installing FrameTransportResource alone (headless startup with no WebRTC
    // peer connected) must NOT defeat demand-driven idling.
    world.insert_resource(FrameTransportResource(FrameTransportMetrics::default()));
    world.insert_resource(RendererCadence {
        effective_renderer_target_fps: Some(30),
        effective_encoded_fps: None,
        demand_scheduler: DemandRenderScheduler::new(SchedulerMode::DemandDriven),
        ..RendererCadence::default()
    });

    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        idle_wait
    );

    // Once a WebRTC subscriber stream is active, every consecutive tick stays at active cadence.
    world
        .resource_mut::<RendererCadence>()
        .effective_encoded_fps = Some(30);
    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        active_wait
    );

    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        active_wait
    );

    // Clearing the stream and activating FlyTo keeps active cadence until FlyTo finishes.
    world
        .resource_mut::<RendererCadence>()
        .effective_encoded_fps = None;
    world.insert_resource(FlyTo {
        remaining: 0.5,
        duration: 1.0,
        ..Default::default()
    });
    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        active_wait
    );

    // Once FlyTo completes, no stale dirty bits remain and demand mode idles cleanly.
    world.resource_mut::<FlyTo>().remaining = 0.0;
    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        idle_wait
    );
}

#[test]
fn demand_scheduler_stays_dirty_while_residency_load_is_in_flight_after_dequeue() {
    use crate::viewport::rendering::residency::{
        ResidencyAuthority, ResidencyBudgets, ResidencyReason, ScenePayloadKey,
    };
    use bevy::asset::Assets;
    use bevy::mesh::Mesh;
    use usd_model::HashDigest;
    use usd_project::SceneId;

    let active_wait = Some(Duration::from_secs_f64(1.0 / 60.0));
    let idle_wait = Some(Duration::from_millis(100));

    let scene = SceneId::new_v4();
    let payload_key = ScenePayloadKey {
        scene_id: scene,
        blob_hash: HashDigest::new([7u8; HashDigest::BYTE_LEN]),
    };

    let mut authority = ResidencyAuthority::with_budgets(ResidencyBudgets {
        cpu_bytes: 64,
        gpu_bytes: 64,
        upload_bytes_per_frame: 64,
    });
    authority.install_scene(scene, 1, Vec::new());
    assert!(authority.request_reason(payload_key, ResidencyReason::CameraNear, 1, 8, 8));
    // Dequeue onto worker: queue_len() drops to 0 while the payload is in flight.
    let job = authority
        .begin_next_load()
        .expect("queued residency load must start");
    assert_eq!(authority.queue_len(), 0);
    assert!(authority.has_pending_work());

    let mut world = bevy::prelude::World::new();
    world.insert_resource(RendererCadence {
        effective_renderer_target_fps: Some(60),
        demand_scheduler: DemandRenderScheduler::new(SchedulerMode::DemandDriven),
        ..RendererCadence::default()
    });
    world.insert_resource(authority);

    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        active_wait
    );

    // Complete CPU load (now awaiting GPU upload): still dirty.
    assert!(
        world
            .resource_mut::<ResidencyAuthority>()
            .complete_cpu(job.key, 1, 8, 8)
    );
    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        active_wait
    );

    // Upload completes: pending work clears cleanly and scheduler idles.
    let mut assets = Assets::<Mesh>::default();
    let uploaded = world
        .resource_mut::<ResidencyAuthority>()
        .pump_uploads(&mut assets, Some(64));
    assert_eq!(uploaded, vec![payload_key]);
    assert!(!world.resource::<ResidencyAuthority>().has_pending_work());
    let _ = RendererCadence::sync_demand_dirty_reasons(&mut world);
    assert_eq!(
        world
            .resource_mut::<RendererCadence>()
            .record_frame_and_wait(),
        idle_wait
    );
}
