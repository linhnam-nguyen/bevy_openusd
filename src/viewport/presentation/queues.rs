//! Neutral command/event queues shared between generic viewport systems and
//! external protocol/API adapters.

use std::collections::VecDeque;

use bevy::prelude::Resource;
use viewport_protocol::{
    RequestId, SessionId, ViewportCommand, ViewportCommandEnvelope, ViewportEventEnvelope,
};

/// Immutable origin assigned at a trusted boundary, never reconstructed from
/// the current owner. The wire DTO itself is not a trust discriminator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandOrigin {
    TrustedLocal,
    Controller(SessionId),
}

impl CommandOrigin {
    pub(crate) fn session(&self) -> Option<&SessionId> {
        match self {
            Self::TrustedLocal => None,
            Self::Controller(session) => Some(session),
        }
    }
}

pub(crate) struct ViewportCommandWork {
    pub(crate) envelope: ViewportCommandEnvelope,
    pub(crate) origin: CommandOrigin,
}

/// Commands accepted from in-process adapters and serialized transports.
#[derive(Resource, Default)]
pub(crate) struct ViewportCommandInbox {
    next_request_id: u64,
    pending: VecDeque<ViewportCommandWork>,
}

impl ViewportCommandInbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Queues a command from a trusted renderer-local producer.
    pub(crate) fn send(&mut self, command: ViewportCommand) -> RequestId {
        self.send_for_origin(CommandOrigin::TrustedLocal, command)
    }

    /// Queue the outcome of an ordered input gesture for its original owner.
    pub(crate) fn send_for_origin(
        &mut self,
        origin: CommandOrigin,
        command: ViewportCommand,
    ) -> RequestId {
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request_id = format!("local-{}", self.next_request_id);
        let mut envelope = ViewportCommandEnvelope::new(request_id.clone(), command);
        envelope.source_session = origin.session().cloned();
        self.pending
            .push_back(ViewportCommandWork { envelope, origin });
        request_id
    }

    /// The explicit local bus route must not erase a server-stamped session.
    pub(crate) fn push_trusted_local(
        &mut self,
        envelope: ViewportCommandEnvelope,
    ) -> Result<(), ViewportCommandEnvelope> {
        if envelope.source_session.is_some() {
            return Err(envelope);
        }
        self.pending.push_back(ViewportCommandWork {
            envelope,
            origin: CommandOrigin::TrustedLocal,
        });
        Ok(())
    }

    /// Reject a missing transport identity rather than promoting it to local.
    pub(crate) fn push_authenticated(
        &mut self,
        envelope: ViewportCommandEnvelope,
    ) -> Result<(), ViewportCommandEnvelope> {
        let Some(session) = envelope.source_session.clone() else {
            return Err(envelope);
        };
        self.pending.push_back(ViewportCommandWork {
            envelope,
            origin: CommandOrigin::Controller(session),
        });
        Ok(())
    }

    pub(crate) fn pop_qualified(&mut self) -> Option<ViewportCommandWork> {
        self.pending.pop_front()
    }

    pub(crate) fn retain(&mut self, keep: impl FnMut(&ViewportCommandWork) -> bool) {
        self.pending.retain(keep);
    }

    /// Stably drains matching work without discarding its immutable origin.
    pub(crate) fn drain_matching_qualified(
        &mut self,
        mut predicate: impl FnMut(&ViewportCommandEnvelope) -> bool,
    ) -> Vec<ViewportCommandWork> {
        let mut matched = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.pending.len());
        while let Some(work) = self.pending.pop_front() {
            if predicate(&work.envelope) {
                matched.push(work);
            } else {
                remaining.push_back(work);
            }
        }
        self.pending = remaining;
        matched
    }
}

/// Events emitted after the native viewport applies a command.
#[derive(Resource, Default)]
pub(crate) struct ViewportEventOutbox {
    pending: VecDeque<ViewportEventEnvelope>,
    published: VecDeque<ViewportEventEnvelope>,
}

impl ViewportEventOutbox {
    /// Only pending transport deliveries matter for owner shutdown. The
    /// published copy belongs to the in-world event reducer.
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn push(&mut self, event: ViewportEventEnvelope) {
        self.published.push_back(event.clone());
        self.pending.push_back(event);
    }

    pub(crate) fn push_front(&mut self, event: ViewportEventEnvelope) {
        self.pending.push_front(event);
    }

    #[allow(dead_code)]
    pub(crate) fn pop(&mut self) -> Option<ViewportEventEnvelope> {
        self.pending.pop_front()
    }

    /// Drains newly emitted events without consuming the transport queue.
    pub(crate) fn take_published(&mut self) -> Vec<ViewportEventEnvelope> {
        self.published.drain(..).collect()
    }
}
