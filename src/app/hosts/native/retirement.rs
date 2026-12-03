//! Checked owner progress after admission closes. Terminal loss stops the
//! ordinary update path but does not prevent draining already-produced results.

use super::{NativeError, NativeErrorKind};

pub(super) trait RetiredOwner {
    fn terminal_reason(&self) -> Option<&str>;
    fn progress_accepted_work(&mut self);
    fn retain_completed_results(&mut self) -> Result<(), NativeError>;
    fn hide_surface(&mut self) -> Result<(), NativeError>;
    fn record_terminal_loss(&mut self, error: &NativeError);
}

/// Record confirmed terminal loss before any caller can continue owner work.
pub(super) fn hide_checked(owner: &mut impl RetiredOwner) -> Result<(), NativeError> {
    let result = owner.hide_surface();
    if let Err(error) = &result {
        if error.kind() == NativeErrorKind::TerminalDeviceLoss && owner.terminal_reason().is_none() {
            owner.record_terminal_loss(error);
        }
    }
    result
}

/// Only a non-terminal owner may execute the ordinary Bevy update. Delivery
/// is read-only and remains available even when the update gate is closed.
/// Neither an error nor this read-only path proves GPU retirement.
pub(super) fn advance_retired_owner(owner: &mut impl RetiredOwner) -> Result<(), NativeError> {
    if owner.terminal_reason().is_none() {
        owner.progress_accepted_work();
    }
    owner.retain_completed_results()?;
    if let Some(reason) = owner.terminal_reason() {
        return Err(NativeError::new(NativeErrorKind::TerminalDeviceLoss, reason));
    }
    hide_checked(owner)
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_retirement_tests.rs"]
mod tests;
