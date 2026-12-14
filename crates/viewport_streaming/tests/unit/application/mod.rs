pub(crate) use super::types::MAX_PENDING_MESSAGES;

mod controller_authority_tests;
mod sync;

#[test]
fn obsolete_channel_close_cannot_reset_replacement_controller() {
    use super::interface::RenderServerInterface;
    use viewport_protocol::{FocusState, InputCommand, SessionId};

    let bus = RenderServerInterface::default();
    let old = SessionId::new("old-controller");
    let replacement = SessionId::new("replacement-controller");
    bus.note_handoff_controller(old.clone()).unwrap();
    bus.clear_handoff_controller(&old);
    assert!(bus.take_input_reset());

    bus.note_handoff_controller(replacement.clone()).unwrap();
    let focus = InputCommand::FocusChanged(FocusState {
        focused: true,
        sequence: 1,
    });
    bus.submit_reliable_input(focus.clone())
        .expect("queue the replacement controller's input");
    let _ = bus.try_release_controller_input(&old);
    bus.clear_handoff_controller(&old);
    assert!(!bus.take_input_release());
    assert!(!bus.take_input_reset());
    assert_eq!(bus.handoff_controller().unwrap(), Some(replacement.clone()));
    assert_eq!(bus.pop_input(), Some(focus));

    bus.clear_handoff_controller(&replacement);
    assert!(bus.take_input_reset());
    assert_eq!(bus.handoff_controller().unwrap(), None);
}

#[test]
fn restoration_allows_only_current_controller_interaction_subscription() {
    use super::interface::RenderServerInterface;
    use viewport_protocol::viewport::interaction::{InteractionRequest, InteractionStamp};
    use viewport_protocol::{SessionId, ViewportCommand, ViewportCommandEnvelope};

    let bus = RenderServerInterface::default();
    bus.begin_target_restoration("test-client".to_owned(), None)
        .unwrap();
    let owner = SessionId::new("restoring-owner".to_owned());
    let foreign = SessionId::new("foreign".to_owned());
    bus.note_handoff_controller(owner.clone()).unwrap();
    let subscribe = |session| {
        let mut envelope = ViewportCommandEnvelope::new(
            "restore-subscribe",
            ViewportCommand::Interaction {
                request: InteractionRequest::Subscribe,
            },
        );
        envelope.source_session = session;
        envelope
    };
    assert!(bus.submit_viewport_command(subscribe(None)).is_err());
    assert!(
        bus.submit_viewport_command(subscribe(Some(foreign)))
            .is_err()
    );
    assert!(
        bus.submit_viewport_command(subscribe(Some(owner.clone())))
            .is_ok()
    );

    let mut invoke = ViewportCommandEnvelope::new(
        "restore-invoke",
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: "section.manipulate".to_owned(),
                token: 1,
                stamp: InteractionStamp {
                    stage_generation: 0,
                    scene_revision: 0,
                    hierarchy_revision: 0,
                    stream_generation: 0,
                    camera_revision: 0,
                    selection_revision: 0,
                    gesture_revision: 0,
                },
                context_id: None,
                tool_token: None,
            },
        },
    );
    invoke.source_session = Some(owner.clone());
    assert!(bus.submit_viewport_command(invoke.clone()).is_err());
    bus.clear_handoff_controller(&owner);
    assert!(
        bus.submit_viewport_command(subscribe(Some(owner.clone())))
            .is_err()
    );
    bus.note_handoff_controller(owner.clone()).unwrap();
    bus.commit_target_restoration().unwrap();
    assert!(bus.submit_authenticated_viewport_command(invoke).is_ok());
    assert!(bus.current_controller_execution(&owner).is_ok());
}
