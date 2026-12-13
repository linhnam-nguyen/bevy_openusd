//! Test-only helpers attached to the owning production module.
use super::*;
use viewport_protocol::ViewportCommandEnvelope;

impl ViewportCommandInbox {
    /// Existing CPU fixtures explicitly manufacture a trusted local or stamped
    /// authenticated envelope; production code has no unqualified push.
    pub(crate) fn push(&mut self, envelope: ViewportCommandEnvelope) {
        let result = if envelope.source_session.is_some() {
            self.push_authenticated(envelope)
        } else {
            self.push_trusted_local(envelope)
        };
        result.expect("fixture has a consistent origin");
    }

    pub(crate) fn pop(&mut self) -> Option<ViewportCommandEnvelope> {
        self.pop_qualified().map(|work| work.envelope)
    }
}

impl ViewportTreeCommandInbox {
    pub(crate) fn push(&mut self, command: ViewportTreeCommand) {
        let _ = self.push_qualified(ViewportTreeWork {
            command,
            origin: CommandOrigin::TrustedLocal,
            stage_generation: None,
        });
    }

    pub(crate) fn pop(&mut self) -> Option<ViewportTreeCommand> {
        self.pop_qualified().map(|work| work.command)
    }

    pub(crate) fn pending_focus_for_authority_test(&self) -> Option<&ViewportTreeWork> {
        self.pending_focus.as_ref()
    }

    pub(crate) fn pending_focus_count(&self) -> usize {
        usize::from(self.pending_focus.is_some())
    }
}
