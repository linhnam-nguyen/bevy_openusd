use super::super::interface::RenderServerInterface;
use viewport_protocol::{SessionId, ViewportCommand, ViewportCommandEnvelope};

#[test]
fn retired_remote_origin_is_rejected_and_replacement_can_execute() {
    let bus = RenderServerInterface::default();
    let a = SessionId::new("remote-a");
    let b = SessionId::new("remote-b");
    bus.note_handoff_controller(a.clone()).unwrap();
    assert!(bus.current_controller_execution(&a).is_ok());
    let mut envelope = ViewportCommandEnvelope::new("queued-a", ViewportCommand::ClearSelection);
    envelope.source_session = Some(a.clone());
    bus.submit_authenticated_viewport_command(envelope).unwrap();
    bus.clear_handoff_controller(&a);
    bus.note_handoff_controller(b.clone()).unwrap();
    let old = bus
        .pop_viewport_command()
        .expect("queue retains original identity");
    assert_eq!(old.source_session.as_ref(), Some(&a));
    assert!(bus.current_controller_execution(&a).is_err());
    assert!(bus.current_controller_execution(&b).is_ok());
    bus.clear_handoff_controller(&a); // obsolete close cannot revoke B
    assert!(bus.current_controller_execution(&b).is_ok());
    assert!(
        bus.submit_authenticated_viewport_command(ViewportCommandEnvelope::new(
            "missing-wire-identity",
            ViewportCommand::ClearSelection
        ))
        .is_err()
    );
}
#[test]
fn retired_remote_session_cannot_enqueue_input_for_replacement_batch() {
    use viewport_protocol::{FocusState, InputCommand};

    let bus = RenderServerInterface::default();
    let a = SessionId::new("input-controller-a");
    let b = SessionId::new("input-controller-b");
    let focus = InputCommand::FocusChanged(FocusState {
        focused: true,
        sequence: 1,
    });
    assert!(
        bus.submit_controller_input(&a, focus.clone(), false)
            .is_err()
    );
    bus.note_handoff_controller(a.clone()).unwrap();
    bus.submit_controller_input(&a, focus.clone(), false)
        .unwrap();
    bus.clear_handoff_controller(&a);
    bus.note_handoff_controller(b.clone()).unwrap();
    assert!(
        bus.submit_controller_input(&a, focus.clone(), false)
            .is_err()
    );
    assert!(bus.pop_input().is_none());
    bus.submit_controller_input(&b, focus.clone(), false)
        .unwrap();
    assert_eq!(bus.pop_input(), Some(focus));
}
