use viewport_protocol::{
    InputCommand, PointerMotion, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
    ViewportEventEnvelope, ViewportMetrics, ViewportReadModel,
};
use viewport_streaming::RenderServerInterface;
use viewport_streaming::RenderServerPortError;

#[test]
fn stream_generation_remains_monotonic_across_webview_reconnects() {
    let interface = RenderServerInterface::default();

    let first = interface
        .submit_stream_configuration(ViewportMetrics::default())
        .expect("initial configuration should be valid");
    assert_eq!(first.generation, 1);
    assert_eq!(interface.take_stream_configuration(), Some(first));

    let resized = interface
        .submit_stream_configuration(ViewportMetrics {
            generation: 2,
            ..ViewportMetrics::default()
        })
        .expect("resized configuration should be valid");
    assert_eq!(resized.generation, 2);
    assert_eq!(interface.take_stream_configuration(), Some(resized));

    // A Tauri WebView refresh starts its local counter at one again. The
    // server must advance from the prior resize instead of reusing one.
    let refreshed = interface
        .submit_stream_configuration(ViewportMetrics::default())
        .expect("reconnected configuration should be valid");
    assert_eq!(refreshed.generation, 3);
    assert_eq!(interface.take_stream_configuration(), Some(refreshed));
}

#[test]
fn snapshot_display_name_is_reduced_to_a_basename() {
    let interface = RenderServerInterface::default();
    interface
        .publish_viewport_event(ViewportEventEnvelope::new(
            None,
            ViewportEvent::Snapshot {
                state: Box::new(ViewportReadModel::unloaded(
                    "/private/stages/Kitchen_set.usdz",
                )),
            },
        ))
        .unwrap();

    assert_eq!(
        interface
            .take_latest_snapshot(ViewportReadModel::unloaded("fallback.usda"))
            .stage
            .display_name,
        "Kitchen_set.usdz"
    );
}

#[test]
fn taking_a_snapshot_preserves_events_for_other_sessions() {
    let interface = RenderServerInterface::default();
    let snapshot = ViewportReadModel::unloaded("stage.usda");
    interface
        .publish_viewport_event(ViewportEventEnvelope::new(
            None,
            ViewportEvent::Snapshot {
                state: Box::new(snapshot.clone()),
            },
        ))
        .unwrap();

    assert_eq!(interface.pending_event_count(), 1);
    assert_eq!(interface.take_latest_snapshot(snapshot.clone()), snapshot);
    assert_eq!(interface.pending_event_count(), 1);
}

#[test]
fn viewport_command_queue_rejects_invalid_correlation_metadata() {
    let interface = RenderServerInterface::default();
    let command = ViewportCommandEnvelope::new("", ViewportCommand::RequestSnapshot);

    assert_eq!(
        interface.submit_viewport_command(command),
        Err(RenderServerPortError::InvalidPayload)
    );
    assert_eq!(interface.pending_command_count(), 0);
}

#[test]
fn an_event_can_be_put_back_after_a_failed_transport_send() {
    let interface = RenderServerInterface::default();
    let event = ViewportEventEnvelope::new(
        Some("request-1".to_owned()),
        ViewportEvent::PhysicsChanged { running: true },
    );
    interface
        .publish_viewport_event(event.clone())
        .expect("event should enter the bounded queue");
    let removed = interface
        .pop_viewport_event()
        .expect("event should be available for transport");
    interface
        .requeue_viewport_event_front(removed)
        .expect("failed sends must be recoverable");

    assert_eq!(interface.pop_viewport_event(), Some(event));
}

#[test]
fn release_preserves_ordering_but_controller_replacement_retires_it() {
    let interface = RenderServerInterface::default();
    let first = interface
        .submit_stream_configuration(ViewportMetrics::default())
        .unwrap();
    let sample = |sequence, generation| {
        InputCommand::PointerMotion(PointerMotion {
            sequence,
            stream_generation: generation,
            geometry_revision: 1,
            x_css_pixels: 400.0,
            y_css_pixels: 300.0,
            dx_css_pixels: 1.0,
            dy_css_pixels: 0.0,
            wheel_x: 0.0,
            wheel_y: 0.0,
            viewport_css_width: 800.0,
            viewport_css_height: 600.0,
        })
    };
    interface
        .submit_input(sample(25, first.generation))
        .unwrap();
    interface.try_release_remote_input().unwrap();
    assert!(interface.take_input_release());
    assert!(!interface.take_input_reset());
    interface
        .submit_input(sample(24, first.generation))
        .unwrap();
    assert!(interface.take_latest_pointer_motion().is_none());
    interface
        .submit_input(sample(26, first.generation))
        .unwrap();
    assert_eq!(interface.take_latest_pointer_motion().unwrap().sequence, 26);
    interface.try_clear_remote_input().unwrap();
    assert!(interface.take_input_reset());
    let next = interface
        .submit_stream_configuration(ViewportMetrics::default())
        .unwrap();
    interface
        .submit_input(sample(99, first.generation))
        .unwrap();
    interface.submit_input(sample(1, next.generation)).unwrap();
    assert_eq!(interface.take_latest_pointer_motion().unwrap().sequence, 1);
}

#[test]
fn pointer_motion_keeps_only_the_newest_valid_packet() {
    let interface = RenderServerInterface::default();
    let motion = |sequence| PointerMotion {
        geometry_revision: 0,
        sequence,
        x_css_pixels: 400.0,
        y_css_pixels: 300.0,
        dx_css_pixels: sequence as f32,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 800.0,
        viewport_css_height: 600.0,
        stream_generation: 0,
    };

    interface
        .submit_input(InputCommand::PointerMotion(motion(1)))
        .unwrap();
    interface
        .submit_input(InputCommand::PointerMotion(motion(2)))
        .unwrap();
    interface
        .submit_input(InputCommand::PointerMotion(motion(1)))
        .unwrap();

    assert_eq!(interface.take_latest_pointer_motion().unwrap().sequence, 2);
    assert!(interface.take_latest_pointer_motion().is_none());
}

#[test]
fn reliable_input_state_is_preserved_in_order() {
    let interface = RenderServerInterface::default();
    interface
        .submit_input(InputCommand::ReleaseAll(
            viewport_protocol::ReleaseAllInput { sequence: 1 },
        ))
        .unwrap();
    assert!(matches!(
        interface.pop_input(),
        Some(InputCommand::ReleaseAll(_))
    ));
}
