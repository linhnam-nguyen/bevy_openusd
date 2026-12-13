use super::*;
use std::sync::TryLockError;
use viewport_protocol::SessionId;

#[test]
fn effect_permit_excludes_retirement_until_commit() {
    let bus = RenderServerInterface::default();
    let owner = SessionId::new("controller-a");
    bus.note_handoff_controller(owner.clone()).unwrap();
    let permit = bus.current_controller_execution(&owner).unwrap();
    assert!(matches!(
        bus.controller_boundary.try_write(),
        Err(TryLockError::WouldBlock)
    ));
    // The effect commits while the read permit is held. A lifecycle mutation
    // cannot obtain its exclusive permit until this boundary is released.
    drop(permit);
    assert!(bus.controller_boundary.try_write().is_ok());
    bus.clear_handoff_controller(&owner);
    assert!(bus.current_controller_execution(&owner).is_err());
}

#[test]
fn real_remote_release_serializes_with_effect_and_obsolete_close_on_cloned_bus() {
    use crate::data_channel::ApplicationSession;
    use crate::session::SessionAdmission;
    use std::sync::mpsc;
    use std::time::Duration;
    use viewport_protocol::{
        AuthorizationPolicy, ServerCapabilities, SessionRole, ViewportReadModel,
    };
    let bus = RenderServerInterface::default();
    let admission = SessionAdmission::default();
    let a = SessionId::new("remote-effect-a");
    let b = SessionId::new("remote-effect-b");
    admission
        .register(a.clone(), SessionRole::Controller)
        .unwrap();
    bus.note_handoff_controller(a.clone()).unwrap();
    let old = ApplicationSession::new_with_capabilities(
        a.clone(),
        ViewportReadModel::unloaded("stage.usda"),
        bus.clone(),
        ServerCapabilities::default(),
        AuthorizationPolicy::default(),
        admission.clone(),
    );
    let permit = bus.current_controller_execution(&a).unwrap();
    let (attempted, attempt) = mpsc::channel();
    let (finished, finish) = mpsc::channel();
    let closing = old.clone();
    let worker = std::thread::spawn(move || {
        attempted.send(()).unwrap();
        closing.release_admission();
        finished.send(()).unwrap();
    });
    attempt.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(matches!(
        bus.controller_boundary.try_write(),
        Err(TryLockError::WouldBlock)
    ));
    {
        let pending = bus
            .pending
            .try_lock()
            .expect("close cannot hold the pending mutex while waiting for the fence");
        assert_eq!(pending.handoff_controller.as_ref(), Some(&a));
    }
    assert!(finish.try_recv().is_err());
    let mut effect = 0;
    effect += 1;
    drop(permit);
    finish.recv_timeout(Duration::from_secs(3)).unwrap();
    worker.join().unwrap();
    assert_eq!(effect, 1);
    assert!(bus.current_controller_execution(&a).is_err());
    admission
        .register(b.clone(), SessionRole::Controller)
        .unwrap();
    bus.note_handoff_controller(b.clone()).unwrap();
    assert!(bus.take_input_reset());
    old.close_control_channel();
    old.close_input_channel();
    assert!(!bus.take_input_reset());
    assert!(bus.current_controller_execution(&b).is_ok());
    assert!(bus.current_controller_execution(&a).is_err());
}
