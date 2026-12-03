use super::{RetiredOwner, advance_retired_owner, hide_checked};
use crate::app::hosts::native::{NativeError, NativeErrorKind};

#[derive(Default)]
struct InjectedOwner {
    reason: Option<String>,
    next_hide: Option<NativeError>,
    updates: usize,
    drains: usize,
    hides: usize,
    transitions: usize,
}

impl RetiredOwner for InjectedOwner {
    fn terminal_reason(&self) -> Option<&str> { self.reason.as_deref() }
    fn progress_accepted_work(&mut self) { self.updates += 1; }
    fn retain_completed_results(&mut self) -> Result<(), NativeError> {
        self.drains += 1;
        Ok(())
    }
    fn hide_surface(&mut self) -> Result<(), NativeError> {
        self.hides += 1;
        match self.next_hide.take() { Some(error) => Err(error), None => Ok(()) }
    }
    fn record_terminal_loss(&mut self, error: &NativeError) {
        self.transitions += 1;
        self.reason = Some(error.to_string());
    }
}

#[test]
fn retired_hide_loss_stops_all_later_updates_but_keeps_result_draining() {
    let mut owner = InjectedOwner {
        next_hide: Some(NativeError::caused_by(
            NativeErrorKind::TerminalDeviceLoss, "hide failed",
            std::io::Error::other("device removed"),
        )), ..Default::default()
    };
    let first = advance_retired_owner(&mut owner).expect_err("terminal hide must fail");
    assert_eq!(first.kind(), NativeErrorKind::TerminalDeviceLoss);
    assert!(std::error::Error::source(&first).is_some());
    assert_eq!(owner.reason.as_deref(), Some("hide failed: device removed"));
    for _ in 0..3 {
        assert_eq!(advance_retired_owner(&mut owner).unwrap_err().kind(), NativeErrorKind::TerminalDeviceLoss);
    }
    assert_eq!(owner.updates, 1, "no ordinary update after observed terminal error");
    assert_eq!(owner.drains, 4, "already-produced results can still be drained");
    assert_eq!(owner.hides, 1);
    assert_eq!(owner.transitions, 1);
}

#[test]
fn nonterminal_hide_does_not_close_the_update_gate() {
    let mut owner = InjectedOwner {
        next_hide: Some(NativeError::new(NativeErrorKind::Presentation, "surface unavailable")),
        ..Default::default()
    };
    assert_eq!(advance_retired_owner(&mut owner).unwrap_err().kind(), NativeErrorKind::Presentation);
    assert!(owner.reason.is_none());
    advance_retired_owner(&mut owner).expect("healthy retry must progress");
    assert_eq!((owner.updates, owner.drains, owner.hides, owner.transitions), (2, 2, 2, 0));
}

#[test]
fn checked_hide_used_before_update_preserves_the_first_terminal_cause() {
    let mut owner = InjectedOwner {
        next_hide: Some(NativeError::new(NativeErrorKind::TerminalDeviceLoss, "first cause")),
        ..Default::default()
    };
    assert!(hide_checked(&mut owner).is_err());
    owner.next_hide = Some(NativeError::new(NativeErrorKind::TerminalDeviceLoss, "later cause"));
    assert!(hide_checked(&mut owner).is_err());
    assert_eq!(owner.reason.as_deref(), Some("first cause"));
    assert_eq!(owner.transitions, 1);
    assert!(advance_retired_owner(&mut owner).is_err());
    assert_eq!(owner.updates, 0);
    assert_eq!(owner.drains, 1);
}
