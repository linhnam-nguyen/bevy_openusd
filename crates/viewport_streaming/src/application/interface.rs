use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[cfg(test)]
#[path = "../../tests/unit/application/controller_fence_tests.rs"]
mod controller_fence_tests;

use viewport_protocol::{
    ClientCommandEnvelope, InputCommand, PointerMotion, ViewportCommandEnvelope, ViewportEvent,
    ViewportEventEnvelope, ViewportMetrics, ViewportReadModel,
};

use super::state::PendingMessages;
use super::types::{
    MAX_PENDING_MESSAGES, ProjectActivationRequest, ProjectActivationResult, RenderServerPortError,
    safe_display_name,
};

/// Transport-neutral application boundary shared across the ECS and WebRTC
/// threads. It contains no Bevy, GStreamer, Tokio, or DOM objects.
#[derive(Debug, Clone, Default)]
pub struct RenderServerInterface {
    pub(super) pending: Arc<Mutex<PendingMessages>>,
    controller_boundary: Arc<RwLock<()>>,
}

/// Only the trusted local launcher may configure this gate, before publishing
/// the application interface to network threads. The opaque launch identity
/// is delivered to the main WebView over local IPC, not over signaling.
#[derive(Debug)]
pub(super) struct TargetRestorationAdmission {
    client_identity: String,
    expected: Option<project_protocol::ProjectActivationCommand>,
    activation_admitted: bool,
}

fn restoration_read(command: &viewport_protocol::ViewportCommand) -> bool {
    use viewport_protocol::ViewportCommand;
    matches!(
        command,
        ViewportCommand::RequestSnapshot
            | ViewportCommand::RequestSceneChildren { .. }
            | ViewportCommand::RequestHierarchyChildren { .. }
            | ViewportCommand::RequestBimClassificationFieldCatalogue { .. }
            | ViewportCommand::RequestBimProperties
            | ViewportCommand::RequestBimPropertyProvenance { .. }
            | ViewportCommand::SearchScene { .. }
            | ViewportCommand::SearchHierarchy { .. }
            | ViewportCommand::SearchBim { .. }
    )
}

/// Origin is established at a trusted Rust ingress, not deserialized from a
/// wire envelope. In particular a missing wire identity is never local work.
#[derive(Debug)]
pub enum ViewportCommandIngress {
    TrustedLocal(ViewportCommandEnvelope),
    Authenticated(ViewportCommandEnvelope),
}

impl ViewportCommandIngress {
    fn envelope(&self) -> &ViewportCommandEnvelope {
        match self {
            Self::TrustedLocal(envelope) | Self::Authenticated(envelope) => envelope,
        }
    }

    fn into_envelope(self) -> ViewportCommandEnvelope {
        match self {
            Self::TrustedLocal(envelope) | Self::Authenticated(envelope) => envelope,
        }
    }
}

/// Synchronous effect fence; never hold across await or transport delivery.
pub struct ControllerExecutionPermit<'a> {
    _guard: RwLockReadGuard<'a, ()>,
}

/// Exclusive controller lifecycle fence.
pub struct ControllerLifecyclePermit<'a> {
    _guard: RwLockWriteGuard<'a, ()>,
}

impl RenderServerInterface {
    /// Acquire before checking Native identity; retain through the effect.
    pub fn controller_execution(
        &self,
    ) -> Result<ControllerExecutionPermit<'_>, RenderServerPortError> {
        self.controller_boundary
            .read()
            .map(|guard| ControllerExecutionPermit { _guard: guard })
            .map_err(|_| RenderServerPortError::QueueClosed)
    }

    /// Lock order: controller boundary, then pending/Native state mutex.
    pub fn controller_lifecycle(
        &self,
    ) -> Result<ControllerLifecyclePermit<'_>, RenderServerPortError> {
        self.controller_boundary
            .write()
            .map(|guard| ControllerLifecyclePermit { _guard: guard })
            .map_err(|_| RenderServerPortError::QueueClosed)
    }

    /// Qualify the Remote owner while the execution fence is held.
    pub fn current_controller_execution(
        &self,
        session: &viewport_protocol::SessionId,
    ) -> Result<ControllerExecutionPermit<'_>, RenderServerPortError> {
        let permit = self.controller_execution()?;
        let current = {
            let pending = self
                .pending
                .lock()
                .map_err(|_| RenderServerPortError::QueueClosed)?;
            !pending.handoff_sealed && pending.handoff_controller.as_ref() == Some(session)
        };
        if !current {
            return Err(RenderServerPortError::SessionClosed);
        }
        Ok(permit)
    }

    /// Wire adapters must supply a server-stamped identity. This entry point
    /// cannot create a trusted-local queue item.
    pub fn submit_authenticated_viewport_command(
        &self,
        command: ViewportCommandEnvelope,
    ) -> Result<(), RenderServerPortError> {
        if command.source_session.is_none() {
            return Err(RenderServerPortError::SessionClosed);
        }
        self.enqueue_viewport_command(ViewportCommandIngress::Authenticated(command))
    }

    /// Explicit trusted in-process producer (e.g. the performance driver).
    /// A supplied session may not be erased or relabelled as local authority.
    pub fn submit_trusted_local_viewport_command(
        &self,
        command: ViewportCommandEnvelope,
    ) -> Result<(), RenderServerPortError> {
        if command.source_session.is_some() {
            return Err(RenderServerPortError::InvalidPayload);
        }
        self.enqueue_viewport_command(ViewportCommandIngress::TrustedLocal(command))
    }

    /// Fence a managed target before any Remote session is admitted.
    pub fn begin_target_restoration(
        &self,
        client_identity: String,
        expected: Option<project_protocol::ProjectActivationCommand>,
    ) -> Result<(), RenderServerPortError> {
        let _lifecycle = self.controller_lifecycle()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if client_identity.is_empty()
            || pending.target_restoration.is_some()
            || pending.handoff_controller.is_some()
        {
            return Err(RenderServerPortError::InvalidPayload);
        }
        pending.target_restoration = Some(TargetRestorationAdmission {
            client_identity,
            expected,
            activation_admitted: false,
        });
        Ok(())
    }

    /// Check the local launch capability before registering a controller.
    pub(crate) fn target_controller_allowed(&self, client_identity: &str) -> bool {
        self.pending.lock().is_ok_and(|pending| {
            pending
                .target_restoration
                .as_ref()
                .is_none_or(|target| target.client_identity == client_identity)
        })
    }

    /// Called only by the owning render loop after verifying the atomically
    /// committed preference against the current launch and owner identity.
    pub fn commit_target_restoration(&self) -> Result<(), RenderServerPortError> {
        let _lifecycle = self.controller_lifecycle()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        pending.target_restoration = None;
        Ok(())
    }

    /// A managed launcher can qualify the actual controller that completed the
    /// application handshake. No frontend or network caller can set this value.
    pub(crate) fn note_handoff_controller(
        &self,
        session: viewport_protocol::SessionId,
    ) -> Result<(), RenderServerPortError> {
        let _lifecycle = self.controller_lifecycle()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.handoff_sealed
            || pending
                .handoff_controller
                .as_ref()
                .is_some_and(|owner| owner != &session)
        {
            return Err(RenderServerPortError::SessionClosed);
        }
        pending.handoff_controller = Some(session);
        Ok(())
    }

    pub(crate) fn clear_handoff_controller(&self, session: &viewport_protocol::SessionId) {
        let Ok(_lifecycle) = self.controller_lifecycle() else {
            return;
        };
        if let Ok(mut pending) = self.pending.lock()
            && pending.handoff_controller.as_ref() == Some(session)
        {
            pending.handoff_controller = None;
            pending.reset_input();
        }
    }

    /// Release capture only for the currently admitted controller. The owner
    /// check and queue mutation share the same lock as controller retirement.
    pub(crate) fn try_release_controller_input(
        &self,
        session: &viewport_protocol::SessionId,
    ) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if !pending.handoff_sealed && pending.handoff_controller.as_ref() == Some(session) {
            pending.release_input();
        }
        Ok(())
    }

    /// Read the current authenticated controller identity without consuming work.
    pub fn handoff_controller(
        &self,
    ) -> Result<Option<viewport_protocol::SessionId>, RenderServerPortError> {
        self.pending
            .lock()
            .map(|pending| pending.handoff_controller.clone())
            .map_err(|_| RenderServerPortError::QueueClosed)
    }

    pub fn pending_command_count(&self) -> usize {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .commands
            .len()
    }

    pub fn pending_event_count(&self) -> usize {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .viewport_events
            .len()
    }

    pub fn pending_input_count(&self) -> usize {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .input_commands
            .len()
    }

    pub fn submit(&self, command: ClientCommandEnvelope) -> Result<(), RenderServerPortError> {
        command
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.handoff_sealed || pending.target_restoration.is_some() {
            return Err(RenderServerPortError::SessionClosed);
        }
        if pending.commands.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.commands.push_back(command);
        Ok(())
    }

    pub fn pop_command(&self) -> Option<ClientCommandEnvelope> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .commands
            .pop_front()
    }

    /// Compatibility for existing trusted Rust producers and contract tests.
    /// Network adapters MUST call `submit_authenticated_viewport_command`;
    /// they never call this method. The tagged item records the decision here,
    /// so the renderer does not infer local authority from an absent session.
    pub fn submit_viewport_command(
        &self,
        command: ViewportCommandEnvelope,
    ) -> Result<(), RenderServerPortError> {
        if command.source_session.is_some() {
            self.submit_authenticated_viewport_command(command)
        } else {
            self.submit_trusted_local_viewport_command(command)
        }
    }

    fn enqueue_viewport_command(
        &self,
        ingress: ViewportCommandIngress,
    ) -> Result<(), RenderServerPortError> {
        let command = ingress.envelope();
        command
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        // Subscription is a read-model registration, not a viewport mutation.
        // During managed restoration only the authenticated target controller
        // may subscribe. Invoke remains fenced until restoration is committed.
        let restoration_subscription = matches!(
            &command.command,
            viewport_protocol::ViewportCommand::Interaction {
                request: viewport_protocol::viewport::interaction::InteractionRequest::Subscribe,
            }
        ) && command.source_session.is_some()
            && command.source_session.as_ref() == pending.handoff_controller.as_ref();
        if pending.handoff_sealed
            || (pending.target_restoration.is_some()
                && !restoration_read(&command.command)
                && !restoration_subscription)
        {
            return Err(RenderServerPortError::SessionClosed);
        }
        if pending.viewport_commands.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.viewport_commands.push_back(ingress);
        Ok(())
    }

    /// Renderer-facing dequeue: provenance must survive the bus boundary.
    pub fn pop_viewport_command_ingress(&self) -> Option<ViewportCommandIngress> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .viewport_commands
            .pop_front()
    }

    /// Compatibility accessor for transport-neutral diagnostics and tests.
    /// The actual renderer uses the tagged dequeue above.
    pub fn pop_viewport_command(&self) -> Option<ViewportCommandEnvelope> {
        self.pop_viewport_command_ingress()
            .map(ViewportCommandIngress::into_envelope)
    }

    /// Queues reliable input state and keeps only the newest motion packet.
    pub fn submit_input(&self, command: InputCommand) -> Result<(), RenderServerPortError> {
        self.submit_input_with_policy(command, true, None)
    }

    /// Reliable control may carry the event position of the following button edge.
    pub fn submit_reliable_input(
        &self,
        command: InputCommand,
    ) -> Result<(), RenderServerPortError> {
        self.submit_input_with_policy(command, false, None)
    }

    /// Require the same controller for remote input admission and batch routing.
    pub(crate) fn submit_controller_input(
        &self,
        session: &viewport_protocol::SessionId,
        command: InputCommand,
        coalesce_motion: bool,
    ) -> Result<(), RenderServerPortError> {
        self.submit_input_with_policy(command, coalesce_motion, Some(session))
    }

    fn submit_input_with_policy(
        &self,
        command: InputCommand,
        coalesce_motion: bool,
        controller: Option<&viewport_protocol::SessionId>,
    ) -> Result<(), RenderServerPortError> {
        command
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.handoff_sealed
            || pending.target_restoration.is_some()
            || controller
                .is_some_and(|session| pending.handoff_controller.as_ref() != Some(session))
        {
            return Err(RenderServerPortError::SessionClosed);
        }
        if coalesce_motion && let InputCommand::PointerMotion(motion) = command {
            if pending.latest_stream_generation != 0
                && motion.stream_generation != pending.latest_stream_generation
            {
                return Ok(());
            }
            if motion.sequence <= pending.last_pointer_sequence {
                return Ok(());
            }
            pending.last_pointer_sequence = motion.sequence;
            pending.latest_pointer_motion = Some(motion);
            return Ok(());
        }
        if pending.input_commands.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.input_commands.push_back(command);
        Ok(())
    }

    pub fn pop_input(&self) -> Option<InputCommand> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .input_commands
            .pop_front()
    }

    /// Pops one Native input item, coalescing any immediately following
    /// compatible nonzero `PointerMotion` samples from the same stream
    /// generation and viewport extent without ever crossing a reliable edge,
    /// zero-delta edge-position snapshot, or generation boundary.
    pub fn pop_coalesced_native_input(&self) -> Option<(InputCommand, usize)> {
        let mut pending = self
            .pending
            .lock()
            .expect("render-server interface queue is not poisoned");
        let first = pending.input_commands.pop_front()?;
        let InputCommand::PointerMotion(mut agg) = first else {
            return Some((first, 1));
        };
        let is_nonzero = |m: &viewport_protocol::PointerMotion| {
            m.dx_css_pixels != 0.0 || m.dy_css_pixels != 0.0 || m.wheel_x != 0.0 || m.wheel_y != 0.0
        };
        if !is_nonzero(&agg) {
            return Some((InputCommand::PointerMotion(agg), 1));
        }
        let mut count = 1usize;
        while let Some(InputCommand::PointerMotion(next)) = pending.input_commands.front() {
            if !is_nonzero(next)
                || next.stream_generation != agg.stream_generation
                || next.geometry_revision != agg.geometry_revision
                || next.sequence <= agg.sequence
                || next.viewport_css_width != agg.viewport_css_width
                || next.viewport_css_height != agg.viewport_css_height
            {
                break;
            }
            let dx = agg.dx_css_pixels + next.dx_css_pixels;
            let dy = agg.dy_css_pixels + next.dy_css_pixels;
            let wx = agg.wheel_x + next.wheel_x;
            let wy = agg.wheel_y + next.wheel_y;
            if !dx.is_finite() || !dy.is_finite() || !wx.is_finite() || !wy.is_finite() {
                break;
            }
            let Some(InputCommand::PointerMotion(next)) = pending.input_commands.pop_front() else {
                break;
            };
            agg.dx_css_pixels = dx;
            agg.dy_css_pixels = dy;
            agg.wheel_x = wx;
            agg.wheel_y = wy;
            agg.x_css_pixels = next.x_css_pixels;
            agg.y_css_pixels = next.y_css_pixels;
            agg.sequence = next.sequence;
            count += 1;
        }
        Some((InputCommand::PointerMotion(agg), count))
    }

    pub fn submit_project_activation(
        &self,
        request: ProjectActivationRequest,
    ) -> Result<(), RenderServerPortError> {
        request
            .command
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.handoff_sealed {
            return Err(RenderServerPortError::SessionClosed);
        }
        if pending.project_activations.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        let controller_matches = pending.handoff_controller.as_ref() == Some(&request.session_id);
        if let Some(target) = pending.target_restoration.as_mut() {
            let matches = target.expected.as_ref().is_some_and(|expected| {
                expected.project_id == request.command.project_id
                    && expected.target == request.command.target
                    && expected.generation == request.command.generation
            });
            if !controller_matches || !matches || target.activation_admitted {
                return Err(RenderServerPortError::SessionClosed);
            }
            target.activation_admitted = true;
        }
        pending.project_activations.push_back(request);
        Ok(())
    }

    pub fn pop_project_activation(&self) -> Option<ProjectActivationRequest> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .project_activations
            .pop_front()
    }

    /// Check for a newer request received while the stage owner was busy opening USD.
    pub fn project_activation_is_latest(&self, request: &ProjectActivationRequest) -> bool {
        self.pending.lock().is_ok_and(|pending| {
            !pending.project_activations.iter().any(|queued| {
                queued.session_id == request.session_id
                    && queued.command.generation > request.command.generation
            })
        })
    }

    pub fn publish_project_activation_result(
        &self,
        result: ProjectActivationResult,
    ) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.project_activation_results.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.project_activation_results.push_back(result);
        Ok(())
    }

    pub fn take_project_activation_result(
        &self,
        session_id: &viewport_protocol::SessionId,
    ) -> Option<ProjectActivationResult> {
        let mut pending = self
            .pending
            .lock()
            .expect("render-server interface queue is not poisoned");
        let index = pending
            .project_activation_results
            .iter()
            .position(|result| &result.session_id == session_id)?;
        pending.project_activation_results.remove(index)
    }

    pub fn requeue_project_activation_result(
        &self,
        result: ProjectActivationResult,
    ) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.project_activation_results.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.project_activation_results.push_front(result);
        Ok(())
    }

    /// Assigns a server-monotonic generation and queues the newest validated viewport request.
    pub fn submit_stream_configuration(
        &self,
        mut metrics: ViewportMetrics,
    ) -> Result<ViewportMetrics, RenderServerPortError> {
        metrics
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.handoff_sealed {
            return Err(RenderServerPortError::SessionClosed);
        }
        let next_generation = pending.latest_stream_generation.saturating_add(1);
        metrics.generation = metrics.generation.max(next_generation);
        pending.latest_stream_generation = metrics.generation;
        pending.pending_stream_configuration = Some(metrics.clone());
        Ok(metrics)
    }

    /// Native uses the exact generation assigned by its sole controller.
    /// A competing configuration writer is rejected without changing the queue.
    pub fn submit_native_configuration(
        &self,
        metrics: ViewportMetrics,
    ) -> Result<(), RenderServerPortError> {
        metrics
            .validate()
            .map_err(|_| RenderServerPortError::InvalidPayload)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if metrics.generation <= pending.latest_stream_generation {
            return Err(RenderServerPortError::InvalidPayload);
        }
        pending.latest_stream_generation = metrics.generation;
        pending.pending_stream_configuration = Some(metrics);
        Ok(())
    }

    /// Consume the final neutral input reset after closing Native admission.
    pub fn clear_retired_native_input(&self) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        pending.input_commands.clear();
        pending.latest_pointer_motion = None;
        pending.input_reset = false;
        pending.input_release = false;
        Ok(())
    }

    /// Reject only commands still in the ingress queues after the sole Native
    /// controller has retired. Transfer each request to its correlated failure
    /// queue atomically; backpressure retains unprocessed requests in place.
    /// Never fabricate outcomes for commands already dequeued by the owner.
    pub fn reject_unstarted_native_work(&self, reason: &str) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if !pending.commands.is_empty() {
            return Err(RenderServerPortError::InvalidPayload);
        }
        while pending.viewport_events.len() < MAX_PENDING_MESSAGES {
            let Some(command) = pending.viewport_commands.pop_front() else {
                break;
            };
            let envelope = command.into_envelope();
            let request_id = envelope.request_id;
            pending.viewport_events.push_back(
                viewport_protocol::ViewportEventEnvelope::new(
                    Some(request_id.clone()),
                    viewport_protocol::ViewportEvent::CommandRejected {
                        request_id,
                        reason: reason.to_owned(),
                    },
                )
                .for_session_only(envelope.source_session.as_ref()),
            );
        }
        while pending.project_activation_results.len() < MAX_PENDING_MESSAGES {
            let Some(request) = pending.project_activations.pop_front() else {
                break;
            };
            pending
                .project_activation_results
                .push_back(ProjectActivationResult {
                    session_id: request.session_id,
                    reply: project_protocol::ProjectActivationReply::failed(
                        &request.command,
                        reason,
                    ),
                });
        }
        pending.pending_stream_configuration = None;
        pending.input_commands.clear();
        pending.latest_pointer_motion = None;
        pending.input_reset = false;
        pending.input_release = false;
        Ok(())
    }

    /// Abort a failed local handoff decision before owner teardown.
    pub fn cancel_idle_handoff(&self) -> Result<(), RenderServerPortError> {
        let _lifecycle = self.controller_lifecycle()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        pending.handoff_sealed = false;
        Ok(())
    }

    /// Atomically fence idle Remote application admission. The owner must
    /// independently establish empty ECS/document state before calling.
    pub fn try_seal_idle_handoff(&self) -> Result<bool, RenderServerPortError> {
        let _lifecycle = self.controller_lifecycle()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if !pending.commands.is_empty()
            || !pending.viewport_commands.is_empty()
            || !pending.project_activations.is_empty()
            || !pending.project_activation_results.is_empty()
            || !pending.semantic_sync_requests.is_empty()
            || !pending.semantic_sync_control_requests.is_empty()
            || !pending.viewport_events.is_empty()
        {
            return Ok(false);
        }
        pending.handoff_sealed = true;
        pending.input_commands.clear();
        pending.latest_pointer_motion = None;
        pending.pending_stream_configuration = None;
        pending.input_reset = false;
        pending.input_release = false;
        Ok(true)
    }

    /// Checks the application boundary without consuming commands or results.
    /// This does not certify ECS or document-owner quiescence. The native host
    /// must close admission first and separately inspect its application world.
    pub fn application_queues_empty(&self) -> Result<bool, RenderServerPortError> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        Ok(pending.commands.is_empty()
            && pending.viewport_commands.is_empty()
            && pending.viewport_events.is_empty()
            && pending.project_activations.is_empty()
            && pending.project_activation_results.is_empty()
            && pending.pending_stream_configuration.is_none()
            && pending.input_commands.is_empty()
            && pending.latest_pointer_motion.is_none()
            && !pending.input_reset
            && !pending.input_release)
    }

    pub fn take_stream_configuration(&self) -> Option<ViewportMetrics> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .pending_stream_configuration
            .take()
    }

    pub fn take_latest_pointer_motion(&self) -> Option<PointerMotion> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .latest_pointer_motion
            .take()
    }

    /// Clears all remote input when a peer/channel disappears.
    pub fn clear_remote_input(&self) {
        self.try_clear_remote_input()
            .expect("render-server interface queue is not poisoned");
    }

    /// Fallible reset for an owner that must remain fail-closed on shutdown.
    pub fn try_clear_remote_input(&self) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        pending.reset_input();
        Ok(())
    }

    /// Release a held input capture without retiring the authenticated stream.
    pub fn try_release_remote_input(&self) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        pending.release_input();
        Ok(())
    }

    pub fn take_input_release(&self) -> bool {
        let mut pending = self
            .pending
            .lock()
            .expect("render-server interface queue is not poisoned");
        std::mem::take(&mut pending.input_release)
    }

    pub fn take_input_reset(&self) -> bool {
        let mut pending = self
            .pending
            .lock()
            .expect("render-server interface queue is not poisoned");
        let reset = pending.input_reset;
        pending.input_reset = false;
        reset
    }

    pub fn publish_viewport_event(
        &self,
        mut event: ViewportEventEnvelope,
    ) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if let ViewportEvent::Snapshot { state } = &mut event.event {
            state.stage.display_name = safe_display_name(&state.stage.display_name);
            pending.latest_snapshot = Some(state.as_ref().clone());
        }
        // Interaction projections are replaceable state, not commands or
        // selection deltas. Coalesce only adjacent updates for the same owner.
        if let ViewportEvent::InteractionChanged { state } = &event.event {
            if pending.viewport_events.back().is_some_and(|previous| {
                matches!(&previous.event, ViewportEvent::InteractionChanged { state: previous_state }
                    if previous_state.session == state.session)
            }) {
                pending.viewport_events.pop_back();
            }
        }
        if pending.viewport_events.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.viewport_events.push_back(event);
        Ok(())
    }

    pub fn pop_viewport_event(&self) -> Option<ViewportEventEnvelope> {
        self.pending
            .lock()
            .expect("render-server interface queue is not poisoned")
            .viewport_events
            .pop_front()
    }

    pub fn requeue_viewport_event_front(
        &self,
        event: ViewportEventEnvelope,
    ) -> Result<(), RenderServerPortError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| RenderServerPortError::QueueClosed)?;
        if pending.viewport_events.len() >= MAX_PENDING_MESSAGES {
            return Err(RenderServerPortError::QueueFull);
        }
        pending.viewport_events.push_front(event);
        Ok(())
    }

    /// Returns the newest state without consuming events for other sessions.
    pub fn take_latest_snapshot(&self, fallback: ViewportReadModel) -> ViewportReadModel {
        let pending = self
            .pending
            .lock()
            .expect("render-server interface queue is not poisoned");
        pending.latest_snapshot.clone().unwrap_or(fallback)
    }
}
