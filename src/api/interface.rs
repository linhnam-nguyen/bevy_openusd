//! Bevy-facing re-export of the transport-neutral render-server application bus.
//!
//! The concrete queue lives in `viewport_streaming` so the WebRTC library and
//! the Bevy binary share the same dependency direction. This module keeps the
//! existing Bevy API ownership narrow and transport-agnostic.

use bevy::prelude::Resource;

/// Bevy-owned resource wrapper around the transport crate's thread-safe bus.
#[derive(Debug, Clone, Default, Resource)]
pub(crate) struct RenderServerInterface(viewport_streaming::RenderServerInterface);

impl RenderServerInterface {
    pub(crate) fn current_controller_execution(
        &self,
        session: &viewport_protocol::SessionId,
    ) -> Result<
        viewport_streaming::application::ControllerExecutionPermit<'_>,
        viewport_streaming::RenderServerPortError,
    > {
        self.0.current_controller_execution(session)
    }

    pub(crate) fn shared(&self) -> viewport_streaming::RenderServerInterface {
        self.0.clone()
    }

    pub(crate) fn pop_viewport_command_ingress(
        &self,
    ) -> Option<viewport_streaming::application::ViewportCommandIngress> {
        self.0.pop_viewport_command_ingress()
    }

    pub(crate) fn pop_input(&self) -> Option<viewport_protocol::InputCommand> {
        self.0.pop_input()
    }

    pub(crate) fn pop_coalesced_native_input(
        &self,
    ) -> Option<(viewport_protocol::InputCommand, usize)> {
        self.0.pop_coalesced_native_input()
    }

    pub(crate) fn submit_project_activation(
        &self,
        request: viewport_streaming::ProjectActivationRequest,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0.submit_project_activation(request)
    }

    pub(crate) fn pop_project_activation(
        &self,
    ) -> Option<viewport_streaming::ProjectActivationRequest> {
        self.0.pop_project_activation()
    }

    pub(crate) fn publish_project_activation_result(
        &self,
        result: viewport_streaming::ProjectActivationResult,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0.publish_project_activation_result(result)
    }

    pub(crate) fn take_project_activation_result(
        &self,
        session_id: &viewport_protocol::SessionId,
    ) -> Option<viewport_streaming::ProjectActivationResult> {
        self.0.take_project_activation_result(session_id)
    }

    pub(crate) fn take_latest_pointer_motion(&self) -> Option<viewport_protocol::PointerMotion> {
        self.0.take_latest_pointer_motion()
    }

    pub(crate) fn take_input_release(&self) -> bool {
        self.0.take_input_release()
    }

    pub(crate) fn take_input_reset(&self) -> bool {
        self.0.take_input_reset()
    }

    pub(crate) fn take_stream_configuration(&self) -> Option<viewport_protocol::ViewportMetrics> {
        self.0.take_stream_configuration()
    }

    /// The in-process performance driver is not a wire controller.
    pub(crate) fn submit_trusted_local_viewport_command(
        &self,
        command: viewport_protocol::ViewportCommandEnvelope,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0.submit_trusted_local_viewport_command(command)
    }

    pub(crate) fn submit_input(
        &self,
        command: viewport_protocol::InputCommand,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0.submit_input(command)
    }

    pub(crate) fn submit_pointer_motion(
        &self,
        motion: viewport_protocol::PointerMotion,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0
            .submit_input(viewport_protocol::InputCommand::PointerMotion(motion))
    }

    pub(crate) fn publish_viewport_event(
        &self,
        event: viewport_protocol::ViewportEventEnvelope,
    ) -> Result<(), viewport_streaming::RenderServerPortError> {
        self.0.publish_viewport_event(event)
    }

    pub(crate) fn pop_viewport_event(&self) -> Option<viewport_protocol::ViewportEventEnvelope> {
        self.0.pop_viewport_event()
    }
}
