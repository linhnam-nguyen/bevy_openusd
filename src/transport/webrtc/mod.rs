//! Bevy-side ownership boundary for the external WebRTC transport.
//!
//! GStreamer and Tokio stay outside the ECS. Commands and authoritative events
//! cross the boundary through the shared application interface.

use bevy::prelude::*;
use viewport_protocol::{
    InputCommand, SessionId, SessionRole,
};

use crate::api::{RenderServerInterface, SessionRegistry};

// Compatibility for the existing benchmark and transport tests. The
// transport-neutral ECS implementation is owned by the application API.
pub(crate) use crate::api::{apply_remote_navigation_input, drain_remote_commands, publish_authoritative_events};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelState {
    #[default]
    Closed,
    Connecting,
    Open,
}

#[allow(dead_code)]
#[derive(Debug, Resource, Default)]
pub struct WebRtcTransportState {
    pub control: ChannelState,
    pub input: ChannelState,
    pub sessions: SessionRegistry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthenticatedInputError {
    NotController,
    QueueRejected,
}

impl WebRtcTransportState {
    /// Applies the same in-memory admission snapshot used after a WebRTC
    /// session handshake before allowing input onto the renderer bus. The
    /// benchmark uses this adapter to exercise the production input consumer;
    /// database/network authorization is intentionally not performed here.
    pub(crate) fn submit_authenticated_input(
        &self,
        session_id: &SessionId,
        interface: &RenderServerInterface,
        command: InputCommand,
    ) -> Result<(), AuthenticatedInputError> {
        if self.sessions.role(session_id) != Some(SessionRole::Controller) {
            return Err(AuthenticatedInputError::NotController);
        }
        interface
            .submit_input(command)
            .map_err(|_| AuthenticatedInputError::QueueRejected)
    }
}

pub struct WebRtcTransportPlugin;

impl Plugin for WebRtcTransportPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<WebRtcTransportState>();
        crate::api::install_application_bus(app);
    }
}
