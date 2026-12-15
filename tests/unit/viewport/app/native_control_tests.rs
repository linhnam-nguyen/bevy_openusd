use super::*;
use viewport_protocol::native::NativeSurfaceRect;
use viewport_protocol::{
    ClientCapabilities, ClientCommandEnvelope, ClientHello, PointerMotion, ViewportEventEnvelope,
    ViewportMetrics,
};

impl NativeControl {
    pub(crate) fn open_for_authority_test_on(
        bus: RenderServerInterface,
    ) -> (Self, RenderServerInterface, SessionId) {
        open_on(bus)
    }
}

fn configuration() -> NativeViewportConfiguration {
    NativeViewportConfiguration {
        metrics: ViewportMetrics::default(),
        surface: None,
        vsync: true,
    }
}

fn open() -> (NativeControl, RenderServerInterface, SessionId) {
    open_on(RenderServerInterface::default())
}

fn open_on(bus: RenderServerInterface) -> (NativeControl, RenderServerInterface, SessionId) {
    let control = NativeControl::new(bus.clone(), configuration());
    let hello = ClientCommandEnvelope::new(
        "hello",
        1,
        ClientCommand::Handshake(ClientHello::new("local", ClientCapabilities::default())),
    );
    let NativeReply::Opened {
        session, events, ..
    } = control.dispatch(NativeRequest::Handshake(hello)).unwrap()
    else {
        panic!("expected native handshake")
    };
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].sequence, 1);
    assert_eq!(events[2].sequence, 3);
    (control, bus, session)
}

#[test]
fn native_command_stamps_trusted_session_and_rejects_replay() {
    let (control, bus, session) = open();
    let command = ClientCommandEnvelope::for_session(
        "snapshot",
        session.clone(),
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    control
        .dispatch(NativeRequest::Command(command.clone()))
        .unwrap();
    assert_eq!(
        bus.pop_viewport_command().unwrap().source_session,
        Some(session)
    );
    assert!(control.dispatch(NativeRequest::Command(command)).is_err());
    assert!(bus.pop_viewport_command().is_none());
}

#[test]
fn native_session_rejects_foreign_and_retired_requests() {
    let (control, _, session) = open();
    assert!(
        control
            .dispatch(NativeRequest::Poll {
                session: SessionId::new("foreign")
            })
            .is_err()
    );
    control.retire();
    assert!(control.dispatch(NativeRequest::Poll { session }).is_err());
}

#[test]
fn native_configuration_requires_new_generation_and_clears_input() {
    let (control, bus, session) = open();
    assert!(
        control
            .dispatch(NativeRequest::Configure {
                session: session.clone(),
                configuration: configuration()
            })
            .is_err()
    );
    let mut config = configuration();
    config.metrics.generation = 2;
    control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: config.clone(),
        })
        .unwrap();
    assert!(bus.take_stream_configuration().is_none());
    assert!(control.queue_configuration(&config).unwrap());
    assert_eq!(bus.take_stream_configuration().unwrap().generation, 2);
    assert!(bus.take_input_release());
    assert!(!bus.take_input_reset());
}

#[test]
fn native_ignores_obsolete_presentation_completion() {
    let (control, _, session) = open();
    let mut old = configuration();
    old.surface = Some(NativeSurfaceRect {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    });
    let mut next = old.clone();
    next.metrics.generation = 2;
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: next.clone(),
        })
        .unwrap();
    control.presented(&old);
    let NativeReply::Polled { applied, .. } = control
        .dispatch(NativeRequest::Poll {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("expected poll")
    };
    assert!(applied.is_none());
    assert!(control.queue_configuration(&next).unwrap());
    assert!(control.presented(&next));
    let NativeReply::Polled { applied, .. } =
        control.dispatch(NativeRequest::Poll { session }).unwrap()
    else {
        panic!("expected poll")
    };
    assert_eq!(applied.unwrap().metrics.generation, 2);
}

#[test]
fn native_input_without_applied_surface_is_ignored_not_admitted() {
    let (control, bus, session) = open();
    let command = ClientCommandEnvelope::for_session(
        "focus",
        session,
        2,
        ClientCommand::Input(InputCommand::FocusChanged(viewport_protocol::FocusState {
            focused: true,
            sequence: 1,
        })),
    );
    assert!(matches!(
        control.dispatch(NativeRequest::Command(command)).unwrap(),
        NativeReply::InputIgnored
    ));
    assert!(bus.pop_input().is_none());
}

#[test]
fn native_cadence_does_not_report_an_encoder() {
    let mut cadence = crate::app::cadence::RendererCadence::new(Some(60));
    assert!(cadence.request_native(Some(30), 1));
    assert_eq!(cadence.apply_pending().unwrap().fps, Some(30));
    assert_eq!(cadence.effective_encoded_fps(), None);
    assert!(!cadence.request_native(Some(60), 1));
}

#[test]
fn native_rejects_requests_before_handshake_and_repeated_handshake() {
    let bus = RenderServerInterface::default();
    let control = NativeControl::new(bus, configuration());
    let fake_session = SessionId::new("not-open");
    assert!(
        control
            .dispatch(NativeRequest::Poll {
                session: fake_session.clone()
            })
            .is_err()
    );
    assert!(
        control
            .dispatch(NativeRequest::Suspend {
                session: fake_session.clone()
            })
            .is_err()
    );
    assert!(
        control
            .dispatch(NativeRequest::ReleaseInput {
                session: fake_session
            })
            .is_err()
    );

    let hello = ClientCommandEnvelope::new(
        "hello-1",
        1,
        ClientCommand::Handshake(ClientHello::new("local", ClientCapabilities::default())),
    );
    control
        .dispatch(NativeRequest::Handshake(hello.clone()))
        .unwrap();
    assert!(control.dispatch(NativeRequest::Handshake(hello)).is_err());
}

#[test]
fn native_motion_requires_applied_generation_and_rejects_non_motion() {
    let (control, bus, session) = open();
    let mut visible = configuration();
    visible.metrics.generation = 2;
    visible.surface = Some(NativeSurfaceRect {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    });
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: visible.clone(),
        })
        .unwrap();

    let motion_for = |generation| {
        InputCommand::PointerMotion(PointerMotion {
            sequence: 1,
            geometry_revision: 0,
            x_css_pixels: 100.0,
            y_css_pixels: 80.0,
            dx_css_pixels: 4.0,
            dy_css_pixels: -2.0,
            wheel_x: 0.0,
            wheel_y: 0.0,
            viewport_css_width: 1280.0,
            viewport_css_height: 720.0,
            stream_generation: generation,
        })
    };

    // Before presentation completes, motion is ignored rather than admitted.
    assert!(matches!(
        control
            .dispatch(NativeRequest::Motion {
                session: session.clone(),
                command: motion_for(2)
            })
            .unwrap(),
        NativeReply::InputIgnored
    ));
    assert!(bus.take_latest_pointer_motion().is_none());

    // Non-motion commands are rejected on the coalesced motion endpoint.
    assert!(
        control
            .dispatch(NativeRequest::Motion {
                session: session.clone(),
                command: InputCommand::ReleaseAll(viewport_protocol::ReleaseAllInput {
                    sequence: 1
                }),
            })
            .is_err()
    );

    // After presentation completes, matching generation is admitted while stale is ignored.
    assert!(control.queue_configuration(&visible).unwrap());
    control.note_rendered();
    assert!(control.presented(&visible));
    assert!(matches!(
        control
            .dispatch(NativeRequest::Motion {
                session: session.clone(),
                command: motion_for(1)
            })
            .unwrap(),
        NativeReply::InputIgnored
    ));
    assert!(bus.take_latest_pointer_motion().is_none());

    assert!(matches!(
        control
            .dispatch(NativeRequest::Motion {
                session: session.clone(),
                command: motion_for(2)
            })
            .unwrap(),
        NativeReply::Accepted
    ));
    assert!(bus.take_latest_pointer_motion().is_none());
    assert!(matches!(
        bus.pop_input(),
        Some(InputCommand::PointerMotion(_))
    ));

    // Suspend increments generation, clears applied state, and resets input.
    let NativeReply::ConfigurationAccepted(suspended) = control
        .dispatch(NativeRequest::Suspend {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("expected configuration accepted");
    };
    assert_eq!(suspended.metrics.generation, 3);
    assert!(suspended.surface.is_none());
    assert!(bus.take_input_release());
    assert!(!bus.take_input_reset());

    // Telemetry reflects actual rendered/presented counts and does not fabricate extra presents.
    let NativeReply::Polled {
        applied, telemetry, ..
    } = control.dispatch(NativeRequest::Poll { session }).unwrap()
    else {
        panic!("expected polled reply");
    };
    assert!(applied.is_none());
    assert_eq!(telemetry.rendered_frames, 1);
    assert_eq!(telemetry.submitted_presents, 1);
    assert!(telemetry.vsync);
}

#[test]
fn native_release_input_clears_bus_even_when_hidden() {
    let (control, bus, session) = open();
    assert!(!bus.take_input_release());
    assert!(matches!(
        control
            .dispatch(NativeRequest::ReleaseInput { session })
            .unwrap(),
        NativeReply::Accepted
    ));
    assert!(bus.take_input_release());
}

#[test]
fn native_retirement_is_terminal_and_idempotent() {
    let (control, bus, session) = open();
    assert!(matches!(
        control
            .dispatch(NativeRequest::Retire {
                session: session.clone()
            })
            .unwrap(),
        NativeReply::Accepted
    ));
    assert!(control.is_retired());
    assert!(bus.take_input_reset());
    assert!(!bus.take_input_release());
    assert!(
        control
            .dispatch(NativeRequest::Poll {
                session: session.clone()
            })
            .is_err()
    );
    assert!(control.dispatch(NativeRequest::Retire { session }).is_ok());
    assert!(
        control
            .dispatch(NativeRequest::Retire {
                session: SessionId::new("foreign")
            })
            .is_err()
    );
    // The host creates a new control only on a fresh, safely established owner.
    let (replacement, _, replacement_session) = open();
    assert!(!replacement.is_retired());
    assert!(
        control
            .dispatch(NativeRequest::Poll {
                session: replacement_session
            })
            .is_err()
    );
}

#[test]
fn native_preflight_failure_keeps_last_successful_configuration() {
    let (control, bus, session) = open();
    let mut visible = configuration();
    visible.metrics.generation = 2;
    visible.surface = Some(NativeSurfaceRect {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    });
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: visible.clone(),
        })
        .unwrap();
    assert!(control.queue_configuration(&visible).unwrap());
    assert!(control.presented(&visible));
    let _ = bus.take_stream_configuration();
    let mut candidate = visible.clone();
    candidate.metrics.generation = 3;
    candidate.vsync = false;
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: candidate.clone(),
        })
        .unwrap();
    // Simulate owner preflight rejection: no renderer configuration was queued.
    control.unavailable("unsupported present mode".into());
    assert!(bus.take_stream_configuration().is_none());
    assert!(!control.queue_configuration(&visible).unwrap());
    assert!(!control.presented(&candidate));
    let state = control.state.lock().unwrap();
    assert_eq!(state.last_successful.as_ref(), Some(&visible));
    assert!(state.applied.is_none());
    assert_eq!(state.failure.as_deref(), Some("unsupported present mode"));
}

#[test]
fn native_motion_and_button_edges_share_one_ordered_fifo() {
    let (control, bus, session) = open();
    let mut visible = configuration();
    visible.metrics.generation = 2;
    visible.surface = Some(NativeSurfaceRect {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    });
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: visible.clone(),
        })
        .unwrap();
    assert!(control.queue_configuration(&visible).unwrap());
    assert!(control.presented(&visible));
    let button = |sequence, primary| {
        InputCommand::ButtonState(viewport_protocol::ButtonState {
            sequence,
            buttons: viewport_protocol::PointerButtons {
                primary,
                ..Default::default()
            },
            modifiers: Default::default(),
            stream_generation: 2,
        })
    };
    let motion = InputCommand::PointerMotion(PointerMotion {
        sequence: 1,
        geometry_revision: 0,
        x_css_pixels: 100.0,
        y_css_pixels: 80.0,
        dx_css_pixels: 4.0,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 1280.0,
        viewport_css_height: 720.0,
        stream_generation: 2,
    });
    for command in [button(1, true), motion.clone(), button(2, false)] {
        assert!(matches!(
            control
                .dispatch(NativeRequest::Input {
                    session: session.clone(),
                    command
                })
                .unwrap(),
            NativeReply::Accepted
        ));
    }
    assert!(matches!(
        control
            .dispatch(NativeRequest::Motion {
                session,
                command: motion
            })
            .unwrap(),
        NativeReply::InputIgnored
    ));
    assert!(
        matches!(bus.pop_input(), Some(InputCommand::ButtonState(value)) if value.buttons.primary)
    );
    assert!(
        matches!(bus.pop_input(), Some(InputCommand::PointerMotion(value)) if value.dx_css_pixels == 4.0)
    );
    assert!(
        matches!(bus.pop_input(), Some(InputCommand::ButtonState(value)) if !value.buttons.primary)
    );
    assert!(bus.pop_input().is_none());
    assert!(bus.take_latest_pointer_motion().is_none());
}

#[test]
fn native_application_bus_does_not_install_webrtc_or_capture_resources() {
    use bevy::prelude::*;
    let mut app = App::new();
    crate::api::install_application_bus(&mut app);
    assert!(
        app.world()
            .contains_resource::<crate::api::RenderServerInterface>()
    );
    assert!(
        !app.world()
            .contains_resource::<crate::transport::webrtc::WebRtcTransportState>()
    );
    assert!(
        !app.world()
            .contains_resource::<crate::transport::FrameTransportResource>()
    );
}

#[test]
fn native_application_consumer_preserves_motion_before_release_across_frames() {
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use bevy::prelude::*;
    let mut app = App::new();
    app.insert_resource(crate::app::hosts::native::NativePresentation)
        .init_resource::<crate::api::RenderServerInterface>()
        .init_resource::<ViewportNavigationInput>()
        .add_systems(Update, crate::api::apply_remote_navigation_input);
    let bus = app
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    bind_application_consumer_for_test(&mut app, &bus);
    let button = |sequence, primary| {
        InputCommand::ButtonState(viewport_protocol::ButtonState {
            sequence,
            buttons: viewport_protocol::PointerButtons {
                primary,
                ..Default::default()
            },
            modifiers: Default::default(),
            stream_generation: 2,
        })
    };
    let motion = InputCommand::PointerMotion(PointerMotion {
        sequence: 1,
        geometry_revision: 0,
        x_css_pixels: 100.0,
        y_css_pixels: 80.0,
        dx_css_pixels: 4.0,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 1280.0,
        viewport_css_height: 720.0,
        stream_generation: 2,
    });
    for input in [button(1, true), motion, button(2, false)] {
        bus.submit_reliable_input(input).unwrap();
    }
    app.update();
    assert!(
        app.world()
            .resource::<ViewportNavigationInput>()
            .buttons
            .primary
    );
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .reset_frame_motion();
    app.update();
    let input = app.world().resource::<ViewportNavigationInput>();
    assert!(input.buttons.primary);
    assert_eq!(input.pointer_position, Some(Vec2::new(100.0, 80.0)));
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .reset_frame_motion();
    app.update();
    let input = app.world().resource::<ViewportNavigationInput>();
    assert!(!input.buttons.primary);
    assert_eq!(input.pointer_delta, Vec2::ZERO);
}

fn bind_application_consumer_for_test(app: &mut bevy::prelude::App, bus: &RenderServerInterface) {
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use crate::viewport::navigation::interaction::NativeInteractionController;
    use crate::viewport::presentation::queues::CommandOrigin;

    let (control, _, session) = NativeControl::open_for_authority_test_on(bus.clone());
    app.insert_resource(NativeInteractionController(control));
    let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
    input.bind_command_origin(CommandOrigin::Controller(session));
    input.begin_stream_generation(2);
}

#[test]
fn native_shared_resolution_intent_reserves_generation_and_hides_stale_aspect() {
    let (control, bus, session) = open();
    let mut visible = configuration();
    visible.metrics.generation = 10;
    visible.surface = Some(NativeSurfaceRect {
        left: 0,
        top: 0,
        width: 1280,
        height: 720,
    });
    control
        .dispatch(NativeRequest::Configure {
            session: session.clone(),
            configuration: visible.clone(),
        })
        .unwrap();
    assert!(control.queue_configuration(&visible).unwrap());
    assert!(control.presented(&visible));
    let _ = bus.take_stream_configuration();
    let mut metrics = ViewportMetrics::default();
    metrics.requested_width = 800;
    metrics.requested_height = 600;
    let command = ClientCommandEnvelope::for_session(
        "resolution",
        session,
        2,
        ClientCommand::Stream(StreamCommand::ConfigureViewport { metrics }),
    );
    let NativeReply::ConfigurationAccepted(candidate) =
        control.dispatch(NativeRequest::Command(command)).unwrap()
    else {
        panic!("expected native candidate")
    };
    assert_eq!(candidate.metrics.generation, 11);
    assert_eq!(
        (
            candidate.metrics.requested_width,
            candidate.metrics.requested_height
        ),
        (800, 600)
    );
    assert!(candidate.surface.is_none());
    assert!(!control.presented(&visible));
    assert!(bus.take_stream_configuration().is_none());
}

#[test]
fn native_exact_queue_preserves_all_metrics_including_uncapped_fps() {
    let (control, bus, session) = open();
    let mut desired = configuration();
    desired.metrics.generation = 2;
    desired.metrics.requested_width = 800;
    desired.metrics.requested_height = 600;
    desired.metrics.css_width = 400;
    desired.metrics.css_height = 300;
    desired.metrics.device_pixel_ratio = 1.5;
    desired.metrics.preferred_fps = None;
    let NativeReply::ConfigurationAccepted(accepted) = control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: desired.clone(),
        })
        .unwrap()
    else {
        panic!("expected accepted configuration")
    };
    assert_eq!(accepted, desired);
    assert!(control.queue_configuration(&accepted).unwrap());
    assert_eq!(bus.take_stream_configuration(), Some(accepted.metrics));
}

#[test]
fn native_competing_generation_does_not_replace_existing_queue_entry() {
    let (control, bus, session) = open();
    let mut desired = configuration();
    desired.metrics.generation = 2;
    control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: desired.clone(),
        })
        .unwrap();
    let mut competing = desired.metrics.clone();
    competing.generation = 9;
    competing.preferred_fps = Some(30);
    assert_eq!(
        bus.submit_stream_configuration(competing.clone()).unwrap(),
        competing
    );
    assert!(control.queue_configuration(&desired).is_err());
    assert!(control.is_retired());
    assert_eq!(bus.take_stream_configuration(), Some(competing));
    assert!(bus.take_input_reset());
}

#[test]
fn native_retirement_requires_application_queue_and_result_reconciliation() {
    let (control, bus, session) = open();
    assert!(control.drain_retired_results().is_err());
    assert!(!control.retired_and_drained());
    let command = ClientCommandEnvelope::for_session(
        "snapshot",
        session.clone(),
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    control.dispatch(NativeRequest::Command(command)).unwrap();
    control
        .dispatch(NativeRequest::Retire {
            session: session.clone(),
        })
        .unwrap();
    assert!(!control.retired_and_drained());
    assert!(bus.take_input_reset());
    assert!(!control.retired_and_drained());
    let command = bus.pop_viewport_command().unwrap();
    bus.publish_viewport_event(ViewportEventEnvelope::new(
        Some(command.request_id),
        ViewportEvent::Snapshot {
            state: Box::new(ViewportReadModel::unloaded("snapshot")),
        },
    ))
    .unwrap();
    assert!(!control.retired_and_drained());
    assert!(control.dispatch(NativeRequest::Poll { session }).is_err());
    let NativeReply::Polled { events, .. } = control.drain_retired_results().unwrap() else {
        panic!("expected owner reconciliation")
    };
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].request_id.as_deref(), Some("snapshot"));
    assert!(control.retired_and_drained());
}

#[test]
fn native_owner_waits_for_matching_inflight_activation_result_after_retire() {
    use project_protocol::ProjectStageTarget;
    use usd_project::{ProjectId, SceneId};
    let (control, bus, session) = open();
    let command = ProjectActivationCommand::new(
        "activate",
        1,
        ProjectId::parse("11111111-1111-4111-8111-111111111111").unwrap(),
        ProjectStageTarget::Scene(SceneId::parse("22222222-2222-4222-8222-222222222222").unwrap()),
    );
    control
        .dispatch(NativeRequest::Activate {
            session: session.clone(),
            command: command.clone(),
        })
        .unwrap();
    assert!(bus.pop_project_activation().is_some()); // admitted worker still running
    control
        .dispatch(NativeRequest::Retire {
            session: session.clone(),
        })
        .unwrap();
    bus.take_input_reset();
    assert!(!control.retired_and_drained());
    let mut wrong = command.clone();
    wrong.generation = 2;
    bus.publish_project_activation_result(viewport_streaming::ProjectActivationResult {
        session_id: session.clone(),
        reply: ProjectActivationReply::failed(&wrong, "wrong generation"),
    })
    .unwrap();
    control.drain_retired_results().unwrap();
    assert!(!control.retired_and_drained());
    bus.publish_project_activation_result(viewport_streaming::ProjectActivationResult {
        session_id: session,
        reply: ProjectActivationReply::failed(&command, "fixture rejected activation"),
    })
    .unwrap();
    let NativeReply::Polled { activations, .. } = control.drain_retired_results().unwrap() else {
        panic!("expected reconciled activation")
    };
    assert_eq!(activations.len(), 1);
    assert!(activations[0].matches_command(&command));
    assert!(control.retired_and_drained());
}

#[test]
fn native_poll_reports_observed_renderer_target_not_surface_metadata() {
    let (control, _, session) = open();
    control.note_renderer_cadence(Some(42));
    let NativeReply::Polled { telemetry, .. } = control
        .dispatch(NativeRequest::Poll {
            session: session.clone(),
        })
        .unwrap()
    else {
        panic!("expected poll")
    };
    assert_eq!(telemetry.target_fps, Some(42));
    control.note_renderer_cadence(None);
    let NativeReply::Polled { telemetry, .. } =
        control.dispatch(NativeRequest::Poll { session }).unwrap()
    else {
        panic!("expected poll")
    };
    assert_eq!(telemetry.target_fps, None);
}

#[test]
fn native_uncapped_configuration_reaches_renderer_cadence_without_encoder() {
    let (control, bus, session) = open();
    let mut desired = configuration();
    desired.metrics.generation = 2;
    desired.metrics.preferred_fps = None;
    control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: desired.clone(),
        })
        .unwrap();
    assert!(control.queue_configuration(&desired).unwrap());
    let queued = bus.take_stream_configuration().unwrap();
    let mut cadence = crate::app::cadence::RendererCadence::new(Some(60));
    assert!(cadence.request_native(queued.preferred_fps, queued.generation));
    cadence.apply_pending().unwrap();
    assert_eq!(cadence.effective_renderer_target_fps(), None);
    assert_eq!(cadence.effective_encoded_fps(), None);
    assert_eq!(cadence.applied_generation(), desired.metrics.generation);
}

#[test]
fn native_exact_configuration_is_applied_by_production_resize_system() {
    use crate::app::cadence::RendererCadence;
    use crate::app::headless::{OffscreenTarget, new_offscreen_image};
    use bevy::prelude::*;
    let mut app = App::new();
    app.init_resource::<Assets<Image>>()
        .insert_resource(crate::api::RenderServerInterface::default())
        .insert_resource(crate::app::hosts::native::NativePresentation)
        .insert_resource(RendererCadence::new(Some(30)));
    let image_handle = app
        .world_mut()
        .resource_mut::<Assets<Image>>()
        .add(new_offscreen_image(1280, 720));
    app.insert_resource(OffscreenTarget {
        image_handle,
        width: 1280,
        height: 720,
        generation: 0,
    })
    .add_systems(
        Update,
        crate::app::hosts::resize::apply_stream_configuration,
    );
    let bus = app
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    let config = ViewportMetrics {
        requested_width: 800,
        requested_height: 600,
        preferred_fps: None,
        generation: 1,
        ..Default::default()
    };
    bus.submit_native_configuration(config.clone()).unwrap();
    app.update();
    let target = app.world().resource::<OffscreenTarget>();
    assert_eq!(
        (target.width, target.height, target.generation),
        (800, 600, 1)
    );
    let mut cadence = app.world_mut().resource_mut::<RendererCadence>();
    assert_eq!(cadence.apply_pending().unwrap().fps, None);
    assert_eq!(cadence.effective_renderer_target_fps(), None);
    assert_eq!(cadence.effective_encoded_fps(), None);
    assert_eq!(cadence.applied_generation(), config.generation);
}

#[test]
fn native_benchmark_keeps_fixed_render_size_fps_and_vsync_across_geometry_changes() {
    let benchmark = NativeBenchmarkOverrides::new(Some((1280, 720)), Some(None), Some(false));
    let initial = benchmark
        .normalize(configuration())
        .expect("valid fixed benchmark configuration");
    let bus = RenderServerInterface::default();
    let control = NativeControl::new_with_benchmark(bus, initial, benchmark);
    let hello = ClientCommandEnvelope::new(
        "hello",
        1,
        ClientCommand::Handshake(ClientHello::new("local", ClientCapabilities::default())),
    );
    let NativeReply::Opened { session, .. } = control
        .dispatch(NativeRequest::Handshake(hello))
        .expect("open benchmark session")
    else {
        panic!("expected native handshake")
    };
    for (generation, width, height) in [(2, 1920, 1080), (3, 2560, 1440)] {
        let mut candidate = configuration();
        candidate.metrics.generation = generation;
        candidate.metrics.requested_width = width;
        candidate.metrics.requested_height = height;
        candidate.metrics.preferred_fps = Some(60);
        candidate.surface = Some(NativeSurfaceRect {
            left: 0,
            top: 0,
            width,
            height,
        });
        let NativeReply::ConfigurationAccepted(accepted) = control
            .dispatch(NativeRequest::Configure {
                session: session.clone(),
                configuration: candidate,
            })
            .expect("admit geometry update")
        else {
            panic!("expected accepted configuration")
        };
        assert_eq!(
            (
                accepted.metrics.requested_width,
                accepted.metrics.requested_height
            ),
            (1280, 720)
        );
        assert_eq!(accepted.metrics.preferred_fps, None);
        assert!(!accepted.vsync);
        assert_eq!(accepted.metrics.generation, generation);
        assert_eq!(
            accepted.surface.map(|rect| (rect.width, rect.height)),
            Some((width, height))
        );
    }
}

#[test]
fn native_benchmark_rejects_invalid_override_and_invalid_incoming_geometry() {
    let invalid = NativeBenchmarkOverrides::new(Some((0, 720)), None, None);
    assert!(invalid.normalize(configuration()).is_err());
    let fixed = NativeBenchmarkOverrides::new(Some((1280, 720)), None, None);
    let mut invalid_geometry = configuration();
    invalid_geometry.metrics.css_width = 0;
    assert!(fixed.normalize(invalid_geometry).is_err());
}

#[test]
fn native_already_retired_with_pending_work_is_not_idle() {
    use project_protocol::ProjectStageTarget;
    use usd_project::{ProjectId, SceneId};
    let (control, bus, session) = open();
    let command = ProjectActivationCommand::new(
        "activate-pending",
        1,
        ProjectId::parse("11111111-1111-4111-8111-111111111111").unwrap(),
        ProjectStageTarget::Scene(SceneId::parse("22222222-2222-4222-8222-222222222222").unwrap()),
    );
    control
        .dispatch(NativeRequest::Activate {
            session: session.clone(),
            command: command.clone(),
        })
        .unwrap();
    // Retire admission while the activation is still queued/outstanding.
    control
        .dispatch(NativeRequest::Retire {
            session: session.clone(),
        })
        .unwrap();
    assert!(bus.take_input_reset());
    // Even though `retired` is already true, try_retire_if_idle must return Ok(false)
    // until both application queues and outstanding_activations are completely drained.
    assert!(!control.try_retire_if_idle().unwrap());
    let _ = bus.pop_project_activation().unwrap();
    assert!(!control.try_retire_if_idle().unwrap());
    bus.publish_project_activation_result(viewport_streaming::ProjectActivationResult {
        session_id: session,
        reply: ProjectActivationReply::failed(&command, "done"),
    })
    .unwrap();
    let _ = control.drain_retired_results().unwrap();
    assert!(control.try_retire_if_idle().unwrap());
}

#[test]
fn native_application_consumer_coalesces_adjacent_motion_without_crossing_release() {
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use bevy::prelude::*;
    let mut app = App::new();
    app.insert_resource(crate::app::hosts::native::NativePresentation)
        .init_resource::<crate::api::RenderServerInterface>()
        .init_resource::<ViewportNavigationInput>()
        .add_systems(Update, crate::api::apply_remote_navigation_input);
    let bus = app
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    bind_application_consumer_for_test(&mut app, &bus);
    let button = |sequence, primary| {
        InputCommand::ButtonState(viewport_protocol::ButtonState {
            sequence,
            buttons: viewport_protocol::PointerButtons {
                primary,
                ..Default::default()
            },
            modifiers: Default::default(),
            stream_generation: 2,
        })
    };
    let motion = |sequence, x, dx, dy| {
        InputCommand::PointerMotion(PointerMotion {
            sequence,
            geometry_revision: 0,
            x_css_pixels: x,
            y_css_pixels: 80.0,
            dx_css_pixels: dx,
            dy_css_pixels: dy,
            wheel_x: 0.0,
            wheel_y: 0.0,
            viewport_css_width: 1280.0,
            viewport_css_height: 720.0,
            stream_generation: 2,
        })
    };
    for input in [
        button(1, true),
        motion(1, 104.0, 4.0, 1.0),
        motion(2, 110.0, 6.0, -2.0),
        motion(3, 115.0, 5.0, 3.0),
        button(2, false),
    ] {
        bus.submit_reliable_input(input).unwrap();
    }
    // Frame 1: button press only.
    app.update();
    assert!(
        app.world()
            .resource::<ViewportNavigationInput>()
            .buttons
            .primary
    );
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .reset_frame_motion();
    // Frame 2: all three adjacent compatible motions coalesce into one frame delta,
    // without pulling the button release into the same frame.
    app.update();
    let input = app.world().resource::<ViewportNavigationInput>();
    assert!(input.buttons.primary);
    assert_eq!(input.pointer_position, Some(Vec2::new(115.0, 80.0)));
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .reset_frame_motion();
    // Frame 3: button release arrives cleanly in the next frame.
    app.update();
    let input = app.world().resource::<ViewportNavigationInput>();
    assert!(!input.buttons.primary);
    assert_eq!(input.pointer_delta, Vec2::ZERO);
}

#[test]
fn native_coalesced_input_stops_at_zero_delta_edge_snapshot() {
    let bus = RenderServerInterface::default();
    let motion = |sequence, x, dx| {
        InputCommand::PointerMotion(PointerMotion {
            sequence,
            geometry_revision: 0,
            x_css_pixels: x,
            y_css_pixels: 80.0,
            dx_css_pixels: dx,
            dy_css_pixels: 0.0,
            wheel_x: 0.0,
            wheel_y: 0.0,
            viewport_css_width: 1280.0,
            viewport_css_height: 720.0,
            stream_generation: 2,
        })
    };
    bus.submit_reliable_input(motion(1, 104.0, 4.0)).unwrap();
    bus.submit_reliable_input(motion(2, 110.0, 6.0)).unwrap();
    bus.submit_reliable_input(motion(3, 110.0, 0.0)).unwrap();
    let (first, count) = bus.pop_coalesced_native_input().unwrap();
    assert_eq!(count, 2);
    assert!(
        matches!(first, InputCommand::PointerMotion(m) if m.dx_css_pixels == 10.0 && m.sequence == 2)
    );
    let (second, count2) = bus.pop_coalesced_native_input().unwrap();
    assert_eq!(count2, 1);
    assert!(
        matches!(second, InputCommand::PointerMotion(m) if m.dx_css_pixels == 0.0 && m.sequence == 3)
    );
}

#[test]
fn native_public_errors_preserve_protocol_cause_and_session_category() {
    use super::{NativeError, NativeErrorKind};
    use std::error::Error;
    fn requires_error<T: Error>() {}
    requires_error::<NativeError>();
    let (control, _, session) = open();
    let foreign = control
        .dispatch(NativeRequest::Poll {
            session: SessionId::new("foreign"),
        })
        .expect_err("foreign session must fail");
    assert_eq!(foreign.kind(), NativeErrorKind::SessionRejected);
    let mut invalid = configuration();
    invalid.metrics.generation = 2;
    invalid.metrics.css_width = 0;
    let invalid = control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: invalid,
        })
        .expect_err("invalid configuration must fail");
    assert_eq!(invalid.kind(), NativeErrorKind::InvalidConfiguration);
    assert!(
        invalid
            .source()
            .and_then(|cause| cause.downcast_ref::<viewport_protocol::ProtocolValidationError>())
            .is_some()
    );
}

#[test]
fn retired_initial_session_can_authorize_read_only_delivery_without_reopening_commands() {
    let (control, bus, session) = open();
    control.retire();
    assert!(control.authorizes_retirement_delivery(&session));
    assert!(control.authorizes_result_delivery(&session));
    assert!(!control.authorizes_retirement_delivery(&SessionId::new("foreign")));
    let command = ClientCommandEnvelope::for_session(
        "snapshot",
        session.clone(),
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    assert!(control.dispatch(NativeRequest::Command(command)).is_err());
    assert!(bus.pop_viewport_command().is_none());
    control.abandon();
    assert!(!control.authorizes_retirement_delivery(&session));
    assert!(!control.authorizes_result_delivery(&session));
}

#[test]
fn terminal_ingress_rejection_reports_each_unstarted_operation_once() {
    use project_protocol::ProjectStageTarget;
    use usd_project::{ProjectId, SceneId};
    let (control, bus, session) = open();
    let request = ClientCommandEnvelope::for_session(
        "unstarted",
        session.clone(),
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    control.dispatch(NativeRequest::Command(request)).unwrap();
    let activation = ProjectActivationCommand::new(
        "unstarted-activation",
        1,
        ProjectId::parse("11111111-1111-4111-8111-111111111111").unwrap(),
        ProjectStageTarget::Scene(SceneId::parse("22222222-2222-4222-8222-222222222222").unwrap()),
    );
    control
        .dispatch(NativeRequest::Activate {
            session: session.clone(),
            command: activation.clone(),
        })
        .unwrap();
    control.dispatch(NativeRequest::Retire { session }).unwrap();
    bus.reject_unstarted_native_work("terminal").unwrap();
    bus.reject_unstarted_native_work("terminal").unwrap();
    assert!(bus.pop_viewport_command().is_none());
    assert!(bus.pop_project_activation().is_none());
    let NativeReply::Polled {
        events,
        activations,
        ..
    } = control.drain_retired_results().unwrap()
    else {
        panic!("expected terminal outcomes")
    };
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0].event, ServerEvent::Viewport(ViewportEvent::CommandRejected { request_id, .. }) if request_id == "unstarted")
    );
    assert_eq!(activations.len(), 1);
    assert!(activations[0].matches_command(&activation));
    assert!(matches!(
        &activations[0].result,
        project_protocol::ProjectActivationResult::Failed { .. }
    ));
    assert!(control.retired_and_drained());
}

#[test]
fn idle_handoff_never_seals_with_accepted_authoring_work() {
    let (control, bus, session) = open();
    let request = ClientCommandEnvelope::for_session(
        "before-seal",
        session.clone(),
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    control.dispatch(NativeRequest::Command(request)).unwrap();
    assert!(!bus.try_seal_idle_handoff().unwrap());
    assert!(bus.pop_viewport_command().is_some());
    assert!(bus.try_seal_idle_handoff().unwrap());
    let later = ClientCommandEnvelope::for_session(
        "after-seal",
        session,
        3,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    assert!(control.dispatch(NativeRequest::Command(later)).is_err());
    assert!(bus.pop_viewport_command().is_none());
}

#[test]
fn healthy_document_decision_fence_is_reversible_and_preserves_session() {
    let (control, bus, session) = open();
    let command = ClientCommandEnvelope::for_session(
        "after-decision",
        session,
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    assert!(control.try_begin_document_decision().unwrap());
    assert!(!control.is_retired());
    assert!(
        control
            .dispatch(NativeRequest::Command(command.clone()))
            .is_err()
    );
    assert!(bus.pop_viewport_command().is_none());
    assert!(!control.try_retire_if_idle().unwrap());
    control.finish_document_decision().unwrap();
    control
        .dispatch(NativeRequest::Command(command))
        .expect("original session remains editable");
    assert!(bus.pop_viewport_command().is_some());
}

#[test]
fn releasing_document_fence_does_not_reopen_retired_owner() {
    let (control, _, session) = open();
    assert!(control.try_begin_document_decision().unwrap());
    control.retire();
    control.finish_document_decision().unwrap();
    assert!(control.is_retired());
    assert!(control.dispatch(NativeRequest::Poll { session }).is_err());
}

#[test]
fn successful_document_decision_consumes_fence_without_reopening_ingress() {
    let (control, bus, session) = open();
    assert!(control.try_begin_document_decision().unwrap());
    control.retire_after_document_decision().unwrap();
    assert!(control.is_retired());
    let command = ClientCommandEnvelope::for_session(
        "post-discard",
        session,
        2,
        ClientCommand::Viewport(ViewportCommand::RequestSnapshot),
    );
    assert!(control.dispatch(NativeRequest::Command(command)).is_err());
    assert!(bus.pop_viewport_command().is_none());
}

#[test]
fn native_retirement_serializes_with_effect_and_replacement_on_shared_bus() {
    use std::sync::mpsc;
    use std::time::Duration;
    let (a, bus, a_id) = open();
    let permit = a.controller_execution(&a_id).unwrap();
    let (attempted, attempt) = mpsc::channel();
    let (finished, finish) = mpsc::channel();
    let old = a.clone();
    let id = a_id.clone();
    let worker = std::thread::spawn(move || {
        attempted.send(()).unwrap();
        let retired = old.dispatch(NativeRequest::Retire { session: id }).is_ok();
        finished.send(retired).unwrap();
    });
    attempt.recv_timeout(Duration::from_secs(3)).unwrap();
    {
        let state = a
            .state
            .try_lock()
            .expect("retirement cannot hold Native state while waiting for the fence");
        assert!(state.open && !state.retired && state.session == a_id);
    }
    assert!(finish.try_recv().is_err());
    // The effect's commit is inside this permit; the real retirement can
    // finish only after the synchronous operation releases the boundary.
    let mut effect = 0;
    effect += 1;
    drop(permit);
    assert!(finish.recv_timeout(Duration::from_secs(3)).unwrap());
    worker.join().unwrap();
    assert_eq!(effect, 1);
    assert!(a.controller_execution(&a_id).is_err());
    let (b, _, b_id) = open_on(bus);
    assert!(b.controller_execution(&a_id).is_err());
    assert!(b.controller_execution(&b_id).is_ok());
    assert!(a.dispatch(NativeRequest::Retire { session: a_id }).is_ok());
    assert!(b.controller_execution(&b_id).is_ok());
}

// Runs the native owner, real controller dispatch, live interaction publication,
// and material reconciliation. Only the external surface presenter is a fixture;
// it owns no platform resources and cannot attest to a displayed frame.
#[test]
#[ignore = "requires the configured native Bevy GPU and asset environment"]
fn native_inspection_entry_point_changes_live_selected_material() {
    use super::super::{
        NativeGpuContext, NativeGpuFrame, NativeGpuPresenter, NativeHostOptions,
        NativePresentOutcome, NativeRenderer,
    };
    use crate::viewport::navigation::section_box::SectionClipMaterial;
    use crate::viewport::navigation::selection::SelectedRenderableProjection;
    use crate::viewport::rendering::scene::SceneAnchorIndex;
    use crate::viewport::stage::{
        StagePresentationContext, activate_stage_with_cache_context_for_generation,
    };
    use bevy::pbr::{MaterialExtension, MeshMaterial3d, StandardMaterial};
    use bevy::prelude::{AlphaMode, Assets};
    use viewport_protocol::SceneAnchor;
    use viewport_protocol::viewport::interaction::{InteractionReadModel, InteractionRequest};

    struct NoSurface;
    impl NativeGpuPresenter for NoSurface {
        fn preflight(
            &self,
            _: &NativeGpuContext,
            config: &NativeViewportConfiguration,
        ) -> Result<(), NativeError> {
            assert!(config.surface.is_none());
            Ok(())
        }
        fn present(
            &mut self,
            _: &NativeGpuContext,
            _: &NativeGpuFrame,
            _: &NativeViewportConfiguration,
        ) -> Result<NativePresentOutcome, NativeError> {
            panic!("a surface-free fixture must not present")
        }
        fn hide(&mut self) -> Result<(), NativeError> {
            Ok(())
        }
        fn try_shutdown(&mut self) -> Result<bool, NativeError> {
            Ok(true)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let stage_path = temp.path().join("inspection.usda");
    std::fs::write(
        &stage_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
)
def Xform "World" {
    def Mesh "Target" {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(-1, 0, 0), (1, 0, 0), (0, 1, 0)]
        uniform token subdivisionScheme = "none"
        uniform bool doubleSided = false
    }
}
"#,
    )
    .unwrap();
    let mut renderer = NativeRenderer::start(
        NativeHostOptions {
            registry_path: temp.path().join("registry.json"),
            asset_root: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"),
            initial_configuration: configuration(),
        },
        |_| Ok(Box::new(NoSurface)),
    )
    .unwrap();
    let control = renderer.control();
    let hello = ClientCommandEnvelope::new(
        "inspection-fixture",
        1,
        ClientCommand::Handshake(ClientHello::new("local", ClientCapabilities::default())),
    );
    let NativeReply::Opened { session, .. } =
        control.dispatch(NativeRequest::Handshake(hello)).unwrap()
    else {
        panic!("native controller handshake failed");
    };
    activate_stage_with_cache_context_for_generation(
        renderer.state_mut().app.world_mut(),
        stage_path,
        None,
        1,
        StagePresentationContext::default(),
    )
    .unwrap();
    let target = SceneAnchor::active_session("/World/Target");
    let poll = |control: &NativeControl| -> Option<InteractionReadModel> {
        let NativeReply::Polled { events, .. } = control
            .dispatch(NativeRequest::Poll {
                session: session.clone(),
            })
            .unwrap()
        else {
            panic!("expected native poll");
        };
        events
            .into_iter()
            .filter_map(|event| match event.event {
                ServerEvent::Viewport(ViewportEvent::InteractionChanged { state }) => Some(state),
                _ => None,
            })
            .last()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let entity = loop {
        renderer.step().unwrap();
        let _ = poll(&control);
        let world = renderer.state().app.world();
        if let Some(entity) = world.resource::<SceneAnchorIndex>().resolve(&target)
            && world
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .is_some()
        {
            break entity;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stage did not become resident"
        );
    };
    let dispatch = |sequence, command| {
        control
            .dispatch(NativeRequest::Command(ClientCommandEnvelope::for_session(
                format!("inspection-{sequence}"),
                session.clone(),
                sequence,
                ClientCommand::Viewport(command),
            )))
            .unwrap();
    };
    dispatch(
        2,
        ViewportCommand::SelectTarget {
            target: Some(target),
        },
    );
    dispatch(
        3,
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    let next_model = |renderer: &mut NativeRenderer| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut latest = None;
        loop {
            renderer.step().unwrap();
            if let Some(model) = poll(&control) {
                latest = Some(model);
            }
            let world = renderer.state().app.world();
            let selected = world.resource::<SelectedRenderableProjection>();
            let scene = world.resource::<SceneAnchorIndex>();
            if latest.as_ref().is_some_and(|model| {
                !model.available_actions.is_empty()
                    && selected.renderables().contains(&entity)
                    && selected.outline_memberships_ready(
                        model.stamp.selection_revision,
                        (scene.revision(), scene.resident_binding_revision()),
                    )
            }) {
                break latest.unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no admitted selection interaction"
            );
        }
    };
    let model = next_model(&mut renderer);
    let mut stale = model.stamp;
    stale.stage_generation += 1;
    assert!(
        renderer
            .set_inspection_transparency(&session, model.token, stale, Some(0.35))
            .is_err()
    );
    let (_, _, foreign) = open();
    assert!(
        renderer
            .set_inspection_transparency(&foreign, model.token, model.stamp, Some(0.35))
            .is_err()
    );
    assert!(
        renderer
            .set_inspection_transparency(
                &session,
                model.token.wrapping_add(1),
                model.stamp,
                Some(0.35)
            )
            .is_err()
    );
    renderer
        .set_inspection_transparency(&session, model.token, model.stamp, Some(0.35))
        .unwrap();
    assert!(
        renderer
            .set_inspection_transparency(&session, model.token, model.stamp, None)
            .is_err()
    );
    let current = next_model(&mut renderer);
    {
        let world = renderer.state().app.world();
        let wrapper = world
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .unwrap();
        let assets = world.resource::<Assets<SectionClipMaterial>>();
        let material = assets.get(&wrapper.0).unwrap();
        assert_eq!(
            material.extension.alpha_mode_override(),
            Some(AlphaMode::Blend)
        );
        assert!(material.base.double_sided);
    }
    renderer
        .set_inspection_transparency(&session, current.token, current.stamp, None)
        .unwrap();
    for _ in 0..4 {
        renderer.step().unwrap();
        let _ = poll(&control);
    }
    assert!(
        renderer
            .state()
            .app
            .world()
            .get::<MeshMaterial3d<SectionClipMaterial>>(entity)
            .is_none()
    );
    assert!(
        renderer
            .state()
            .app
            .world()
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_some()
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !renderer.try_begin_shutdown().unwrap() {
        renderer.step().unwrap();
        let _ = poll(&control);
        assert!(
            std::time::Instant::now() < deadline,
            "native retirement blocked"
        );
    }
    while !renderer.advance_shutdown().unwrap() {
        renderer.reconcile_shutdown_replies(|_| Ok(true)).unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "native shutdown blocked"
        );
    }
}
