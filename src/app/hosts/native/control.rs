//! Single trusted local controller over the existing render-server application bus.

use super::{NativeError, NativeErrorKind};

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::diagnostics::performance::native_profile::NativeBenchmarkOverrides;
use project_protocol::{ProjectActivationCommand, ProjectActivationReply};
use viewport_protocol::native::{
    NativeConfigurationPhase, NativeConfigurationStatus, NativePresentationTelemetry,
    NativeViewportConfiguration,
};
use viewport_protocol::{
    ClientCommand, CommandFamily, HandshakeEvent, InputCommand, PROTOCOL_VERSION,
    ServerCapabilities, ServerEvent, ServerEventEnvelope, ServerHello, SessionCommand,
    SessionEvent, SessionId, SessionRole, StreamCommand, ViewportCommand, ViewportCommandEnvelope,
    ViewportEvent, ViewportReadModel,
};
use viewport_streaming::{ProjectActivationRequest, RenderServerInterface};

const MAX_RECENT_REQUESTS: usize = 512;
const MAX_POLL_ITEMS: usize = 32;

pub type NativeRequest = viewport_protocol::native::NativeRequest<ProjectActivationCommand>;
pub type NativeReply = viewport_protocol::native::NativeReply<ProjectActivationReply>;

struct State {
    session: SessionId,
    open: bool,
    retired: bool,
    decision_quiesced: bool,
    client_sequence: u64,
    server_sequence: u64,
    recent: VecDeque<String>,
    outstanding_activations: HashMap<String, ProjectActivationCommand>,
    pending: NativeViewportConfiguration,
    applied: Option<NativeViewportConfiguration>,
    // Keep the last successful configuration even when the visual must be hidden.
    last_successful: Option<NativeViewportConfiguration>,
    queued_generation: Option<u64>,
    last_motion_sequence: u64,
    last_input_sequence: u64,
    failure: Option<String>,
    configuration_phase: NativeConfigurationPhase,
    observed_target_fps: Option<Option<u32>>,
    rendered_frames: u64,
    submitted_presents: u64,
}

/// Thread-safe command endpoint; never holds a Bevy World or USD Stage.
#[derive(Clone)]
pub struct NativeControl {
    bus: RenderServerInterface,
    state: Arc<Mutex<State>>,
    abandoned: Arc<AtomicBool>,
    benchmark: NativeBenchmarkOverrides,
}

impl NativeControl {
    /// Hold the shared bus fence across the synchronous effect.
    pub(crate) fn controller_execution(
        &self,
        session: &SessionId,
    ) -> Result<
        viewport_streaming::application::ControllerExecutionPermit<'_>,
        viewport_streaming::RenderServerPortError,
    > {
        let permit = self.bus.controller_execution()?;
        if !self.authorizes_interaction(session) {
            return Err(viewport_streaming::RenderServerPortError::SessionClosed);
        }
        Ok(permit)
    }

    /// Check the live attachment, not the identity saved in a queued command.
    pub(crate) fn authorizes_interaction(&self, session: &SessionId) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| self.interaction_is_open(&state) && &state.session == session)
    }

    /// Capture the input batch's identity while its shared bus fence is held.
    pub(crate) fn input_controller(&self) -> Option<SessionId> {
        let state = self.state.lock().ok()?;
        self.interaction_is_open(&state)
            .then(|| state.session.clone())
    }

    fn interaction_is_open(&self, state: &State) -> bool {
        !self.abandoned.load(Ordering::Acquire)
            && state.open
            && !state.retired
            && !state.decision_quiesced
    }

    pub(super) fn new(
        bus: RenderServerInterface,
        configuration: NativeViewportConfiguration,
    ) -> Self {
        Self::new_with_benchmark(bus, configuration, NativeBenchmarkOverrides::default())
    }

    pub(super) fn new_with_benchmark(
        bus: RenderServerInterface,
        configuration: NativeViewportConfiguration,
        benchmark: NativeBenchmarkOverrides,
    ) -> Self {
        Self {
            bus,
            benchmark,
            abandoned: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State {
                session: SessionId::new(uuid::Uuid::new_v4().to_string()),
                open: false,
                retired: false,
                decision_quiesced: false,
                client_sequence: 0,
                server_sequence: 0,
                recent: VecDeque::new(),
                outstanding_activations: HashMap::new(),
                configuration_phase: if configuration.surface.is_some() {
                    NativeConfigurationPhase::Preparing
                } else {
                    NativeConfigurationPhase::Suspended
                },
                pending: configuration,
                applied: None,
                failure: None,
                last_successful: None,
                queued_generation: None,
                last_motion_sequence: 0,
                last_input_sequence: 0,
                observed_target_fps: None,
                rendered_frames: 0,
                submitted_presents: 0,
            })),
        }
    }

    pub(super) fn pending(&self) -> Result<NativeViewportConfiguration, NativeError> {
        self.state
            .lock()
            .map(|s| s.pending.clone())
            .map_err(|_| "Native session poisoned".into())
    }

    /// A retired controller must never be advertised as a new available owner.
    pub fn is_retired(&self) -> bool {
        self.abandoned.load(Ordering::Acquire) || self.state.lock().map_or(true, |s| s.retired)
    }

    /// Authorizes only read-only delivery and acknowledgment from the original
    /// retired session. A poisoned or unopened session is never accepted.
    pub fn authorizes_retirement_delivery(&self, session: &SessionId) -> bool {
        !self.abandoned.load(Ordering::Acquire)
            && self
                .state
                .lock()
                .is_ok_and(|s| s.open && s.retired && &s.session == session)
    }

    /// Live or retired session may acknowledge the host-retained result.
    pub fn authorizes_result_delivery(&self, session: &SessionId) -> bool {
        !self.abandoned.load(Ordering::Acquire)
            && self
                .state
                .lock()
                .is_ok_and(|s| s.open && &s.session == session)
    }

    /// Trusted host attachment reset. The original session and authoring
    /// sequence survive; only transient input from the old WebView is cleared.
    pub fn reset_attachment(
        &self,
    ) -> Result<(Option<SessionId>, NativeViewportConfiguration, u64, bool), NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if self.abandoned.load(Ordering::Acquire) {
            return Err(NativeError::new(
                NativeErrorKind::RecoveryBlocked,
                "Native owner is quarantined",
            ));
        }
        if !state.retired {
            self.bus.try_clear_remote_input().map_err(queue_error)?;
            state.last_input_sequence = 0;
            state.last_motion_sequence = 0;
            if state.pending.surface.is_some() {
                let mut config = state.pending.clone();
                config.surface = None;
                config.metrics.generation = config
                    .metrics
                    .generation
                    .checked_add(1)
                    .ok_or("Native configuration generation exhausted")?;
                self.configure(&mut state, config)?;
            }
        }
        Ok((
            state.open.then(|| state.session.clone()),
            state.pending.clone(),
            state.client_sequence,
            state.retired,
        ))
    }

    pub(super) fn current_applied(&self) -> Option<NativeViewportConfiguration> {
        self.state.lock().ok()?.applied.clone()
    }

    /// Only the renderer owner calls this after presenter preflight succeeds.
    /// A stale candidate is never queued after a newer IPC configuration.
    pub(super) fn queue_configuration(
        &self,
        config: &NativeViewportConfiguration,
    ) -> Result<bool, NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut s = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if s.retired || s.pending != *config {
            return Ok(false);
        }
        if s.queued_generation == Some(config.metrics.generation) {
            return Ok(true);
        }
        if let Err(error) = self.bus.submit_native_configuration(config.metrics.clone()) {
            // Native generation identity is exact: never enqueue a remapped
            // generation or acknowledge a different renderer configuration.
            s.retired = true;
            s.applied = None;
            let reason = format!(
                "Native configuration authority rejected candidate; restart owner: {error:?}"
            );
            s.failure = Some(reason.clone());
            if let Err(reset) = self.bus.try_clear_remote_input() {
                let reason = format!("{reason}; input reset failed: {reset:?}");
                s.failure = Some(reason.clone());
                return Err(NativeError::new(NativeErrorKind::AdmissionFailed, reason));
            }
            return Err(NativeError::new(NativeErrorKind::AdmissionFailed, reason));
        }
        s.queued_generation = Some(config.metrics.generation);
        Ok(true)
    }

    pub(super) fn note_renderer_cadence(&self, target_fps: Option<u32>) {
        if let Ok(mut s) = self.state.lock() {
            s.observed_target_fps = Some(target_fps);
        }
    }

    /// Counts generation-qualified GPU image publications, not display refreshes.
    pub(super) fn note_rendered(&self) {
        if let Ok(mut s) = self.state.lock() {
            if !s.retired {
                s.rendered_frames = s.rendered_frames.saturating_add(1);
            }
        }
    }

    pub(super) fn presented(&self, config: &NativeViewportConfiguration) -> bool {
        if let Ok(mut s) = self.state.lock() {
            if !s.retired
                && s.pending == *config
                && config.surface.is_some()
                && s.queued_generation == Some(config.metrics.generation)
            {
                s.applied = Some(config.clone());
                s.last_successful = Some(config.clone());
                s.failure = None;
                s.configuration_phase = NativeConfigurationPhase::Applied;
                s.submitted_presents = s.submitted_presents.saturating_add(1);
                return true;
            }
        }
        false
    }

    pub(super) fn unavailable(&self, reason: String) {
        self.record_unavailable(None, NativeConfigurationPhase::RecoveryBlocked, reason);
    }

    pub(super) fn unavailable_for(
        &self,
        config: &NativeViewportConfiguration,
        phase: NativeConfigurationPhase,
        reason: String,
    ) {
        self.record_unavailable(Some(config), phase, reason);
    }

    fn record_unavailable(
        &self,
        config: Option<&NativeViewportConfiguration>,
        phase: NativeConfigurationPhase,
        reason: String,
    ) {
        let Ok(_lifecycle) = self.bus.controller_lifecycle() else {
            return;
        };
        if let Ok(mut s) = self.state.lock() {
            if config.is_some_and(|candidate| candidate != &s.pending) {
                return;
            }
            let reset_input = s.applied.take().is_some() || s.failure.as_ref() != Some(&reason);
            s.failure = Some(reason);
            s.configuration_phase = phase;
            if reset_input && self.bus.try_release_remote_input().is_err() {
                s.retired = true;
                s.failure = Some("Native input queue unavailable; restart owner".into());
            }
        }
    }

    /// Trusted owner-only reconciliation after IPC admission is closed.
    /// A retired WebView session still cannot poll or submit commands.
    pub(super) fn drain_retired_results(&self) -> Result<NativeReply, NativeError> {
        let mut s = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if !s.retired {
            return Err("Retire native admission before owner reconciliation".into());
        }
        self.poll_results(&mut s)
    }

    /// Read-only check used before showing a revision-bound document decision.
    /// A later decision must still atomically retire admission before applying.
    pub(super) fn idle_for_document_decision(&self) -> bool {
        !self.abandoned.load(Ordering::Acquire)
            && self.state.lock().is_ok_and(|s| {
                s.outstanding_activations.is_empty()
                    && self.bus.application_queues_empty().unwrap_or(false)
            })
    }

    pub(super) fn clear_retired_input_reset(&self) -> Result<(), NativeError> {
        if !self.is_retired() {
            return Err("Native admission is still open".into());
        }
        self.bus.clear_retired_native_input().map_err(queue_error)
    }

    /// Conservative admission/bus gate, not a document-owner shutdown proof.
    pub fn retired_and_drained(&self) -> bool {
        if self.abandoned.load(Ordering::Acquire) {
            return false;
        }
        self.state.lock().is_ok_and(|s| {
            s.retired
                && s.outstanding_activations.is_empty()
                && self.bus.application_queues_empty().unwrap_or(false)
        })
    }

    /// Temporarily fence a healthy idle session without consuming its identity,
    /// input configuration, or ability to resume after a failed Save.
    /// The original owner must explicitly finish this synchronous decision.
    pub(super) fn try_begin_document_decision(&self) -> Result<bool, NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if self.abandoned.load(Ordering::Acquire)
            || state.retired
            || state.decision_quiesced
            || !state.outstanding_activations.is_empty()
            || !self.bus.application_queues_empty().map_err(queue_error)?
        {
            return Ok(false);
        }
        state.decision_quiesced = true;
        Ok(true)
    }

    /// Release only the temporary fence. Never reopen a retired or abandoned
    /// owner, even if a concurrent trusted retirement occurred.
    pub(super) fn finish_document_decision(&self) -> Result<(), NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        state.decision_quiesced = false;
        Ok(())
    }

    /// Consume the temporary fence after a successful Save or confirmed Discard.
    /// No new writer can slip between the decision and permanent retirement.
    pub(super) fn retire_after_document_decision(&self) -> Result<(), NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if !state.decision_quiesced {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "No qualified document decision fence",
            ));
        }
        state.decision_quiesced = false;
        // If retirement happened concurrently, never reopen that owner.
        if state.retired {
            return Ok(());
        }
        let idle = state.outstanding_activations.is_empty()
            && self.bus.application_queues_empty().map_err(queue_error)?;
        if !idle {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "New work arrived during document resolution",
            ));
        }
        // The applied generation, not an ordinary release, owns fence reset.
        self.bus.try_release_remote_input().map_err(queue_error)?;
        state.retired = true;
        state.applied = None;
        Ok(())
    }

    /// Only close a live session when accepted commands/results are drained.
    /// A busy session stays open so its existing frontend can reconcile it.
    /// An already-retired controller must still prove that all outstanding
    /// activations and application queues are empty before quiescence.
    pub(super) fn try_retire_if_idle(&self) -> Result<bool, NativeError> {
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        let mut s = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if s.decision_quiesced
            || !s.outstanding_activations.is_empty()
            || !self.bus.application_queues_empty().map_err(queue_error)?
        {
            return Ok(false);
        }
        if !s.retired {
            self.bus.try_clear_remote_input().map_err(queue_error)?;
            s.retired = true;
            s.applied = None;
        }
        Ok(true)
    }

    /// Nonblocking admission invalidation for exceptional owner Drop. The
    /// world-owning thread calls this only after taking its renderer state;
    /// the world and workspace lease are then quarantined, never reused by a
    /// successor. Ordinary retirement must use the exclusive lifecycle fence.
    pub(super) fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    pub(super) fn retire(&self) {
        let Ok(_lifecycle) = self.bus.controller_lifecycle() else {
            return;
        };
        if let Ok(mut s) = self.state.lock() {
            s.retired = true;
            s.applied = None;
            if self.bus.try_clear_remote_input().is_err() {
                s.failure = Some("Native input queue unavailable; restart owner".into());
            }
        }
    }

    /// All calls are serialized at the session boundary; only validated owned DTOs
    /// reach the existing ECS queues. The host chooses which window may call this.
    pub fn dispatch(&self, request: NativeRequest) -> Result<NativeReply, NativeError> {
        // The helper branches configure/admit_input/poll_results already hold
        // Native state. They use only the pending mutex, never reacquire this
        // fence. A Poll builds a DTO; delivery occurs after dispatch returns.
        let _lifecycle = self.bus.controller_lifecycle().map_err(queue_error)?;
        if self.abandoned.load(Ordering::Acquire) {
            return Err(NativeError::new(
                NativeErrorKind::RecoveryBlocked,
                "Native owner is quarantined",
            ));
        }
        let mut s = self
            .state
            .lock()
            .map_err(|_| NativeError::new(NativeErrorKind::Internal, "Native session poisoned"))?;
        if self.abandoned.load(Ordering::Acquire) {
            return Err(NativeError::new(
                NativeErrorKind::RecoveryBlocked,
                "Native owner is quarantined",
            ));
        }
        if s.decision_quiesced {
            return Err(NativeError::new(
                NativeErrorKind::AdmissionFailed,
                "Native document decision is in progress",
            ));
        }
        if s.retired {
            // Cleanup may be retried after a lost acknowledgment; no other
            // operation is admitted and an old ID cannot open a new session.
            return match request {
                NativeRequest::Retire { session } if session == s.session => {
                    Ok(NativeReply::Accepted)
                }
                _ => Err(NativeError::new(
                    NativeErrorKind::SessionRejected,
                    "Native session retired; the host must establish a new owner",
                )),
            };
        }
        match request {
            NativeRequest::Handshake(envelope) => {
                envelope.validate().map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::SessionRejected,
                        "Invalid Native request",
                        e,
                    )
                })?;
                if s.open || envelope.session_id.is_some() || envelope.sequence != 1 {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Invalid or repeated native handshake",
                    ));
                }
                let ClientCommand::Handshake(hello) = envelope.command else {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Expected native handshake",
                    ));
                };
                if hello.requested_role != SessionRole::Controller
                    || hello.requested_session_id.is_some()
                    || hello.resume.is_some()
                    || !hello
                        .capabilities
                        .protocol_versions
                        .contains(&PROTOCOL_VERSION)
                    || !hello
                        .capabilities
                        .command_families
                        .contains(&CommandFamily::Session)
                {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Unsupported native session capabilities",
                    ));
                }
                // No network-delivery/codec negotiation in a local GPU session.
                let caps = ServerCapabilities {
                    codecs: Vec::new(),
                    supports_initial_gpu_projection: true,
                    supports_interaction_state: true,
                    supports_comparison_presentation: true,
                    ..Default::default()
                };
                let session = s.session.clone();
                let snapshot = self
                    .bus
                    .take_latest_snapshot(ViewportReadModel::unloaded("Local viewport"));
                s.open = true;
                s.client_sequence = 1;
                remember(&mut s, envelope.request_id);
                let events = vec![
                    next_event(
                        &mut s,
                        None,
                        ServerEvent::Handshake(HandshakeEvent::ServerHello(ServerHello::new(
                            session.clone(),
                            SessionRole::Controller,
                            caps,
                        ))),
                    )?,
                    next_event(
                        &mut s,
                        None,
                        ServerEvent::Session(SessionEvent::Ready {
                            snapshot_required: true,
                        }),
                    )?,
                    next_event(
                        &mut s,
                        None,
                        ServerEvent::Session(SessionEvent::Snapshot { state: snapshot }),
                    )?,
                ];
                Ok(NativeReply::Opened {
                    session,
                    events,
                    configuration: s.pending.clone(),
                    benchmark_resolution: self.benchmark.resolution_override(),
                    benchmark_fps_locked: self.benchmark.fps_locked(),
                    benchmark_vsync_locked: self.benchmark.vsync_locked(),
                })
            }
            NativeRequest::Command(envelope) => {
                envelope.validate().map_err(|e| {
                    NativeError::caused_by(
                        NativeErrorKind::SessionRejected,
                        "Invalid Native request",
                        e,
                    )
                })?;
                require_session(&s, envelope.session_id.as_ref())?;
                if envelope.sequence <= s.client_sequence || s.recent.contains(&envelope.request_id)
                {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Stale sequence or duplicate request",
                    ));
                }
                let request_id = envelope.request_id;
                let reply = match envelope.command {
                    ClientCommand::Viewport(command) => {
                        self.bus
                            .submit_authenticated_viewport_command(ViewportCommandEnvelope {
                                protocol_version: envelope.protocol_version,
                                request_id: request_id.clone(),
                                stage_generation: envelope.stage_generation,
                                source_session: Some(s.session.clone()),
                                command,
                            })
                            .map_err(queue_error)?;
                        NativeReply::Accepted
                    }
                    ClientCommand::Session(SessionCommand::RequestSnapshot) => {
                        self.bus
                            .submit_authenticated_viewport_command(ViewportCommandEnvelope {
                                protocol_version: PROTOCOL_VERSION,
                                request_id: request_id.clone(),
                                stage_generation: None,
                                source_session: Some(s.session.clone()),
                                command: ViewportCommand::RequestSnapshot,
                            })
                            .map_err(queue_error)?;
                        NativeReply::Accepted
                    }
                    ClientCommand::Input(command) => self.admit_input(&mut s, command)?,
                    ClientCommand::Stream(StreamCommand::ConfigureViewport { metrics }) => {
                        // Shared resolution/FPS intents and DOM measurement use
                        // one server generation. The DOM remains authoritative
                        // for CSS/physical geometry and must remeasure an aspect
                        // change before any new-size frame is presented.
                        let mut config = s.pending.clone();
                        if config.metrics.requested_width != metrics.requested_width
                            || config.metrics.requested_height != metrics.requested_height
                        {
                            config.surface = None;
                        }
                        config.metrics.requested_width = metrics.requested_width;
                        config.metrics.requested_height = metrics.requested_height;
                        config.metrics.preferred_fps = metrics.preferred_fps;
                        config.metrics.generation = config
                            .metrics
                            .generation
                            .checked_add(1)
                            .ok_or("Native generation exhausted")?
                            .max(metrics.generation);
                        self.configure(&mut s, config)?
                    }
                    _ => {
                        return Err(NativeError::new(
                            NativeErrorKind::SessionRejected,
                            "Command family unavailable in native presentation",
                        ));
                    }
                };
                s.client_sequence = envelope.sequence;
                remember(&mut s, request_id);
                Ok(reply)
            }
            NativeRequest::Configure {
                session,
                configuration,
            } => {
                require_session(&s, Some(&session))?;
                self.configure(&mut s, configuration)
            }
            NativeRequest::Motion { session, command } => {
                require_session(&s, Some(&session))?;
                if !matches!(&command, InputCommand::PointerMotion(_)) {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Only pointer motion may use the motion endpoint",
                    ));
                }
                self.admit_input(&mut s, command)
            }
            NativeRequest::Input { session, command } => {
                require_session(&s, Some(&session))?;
                self.admit_input(&mut s, command)
            }
            NativeRequest::Activate { session, command } => {
                require_session(&s, Some(&session))?;
                if s.recent.contains(&command.request_id)
                    || s.outstanding_activations.contains_key(&command.request_id)
                {
                    return Err(NativeError::new(
                        NativeErrorKind::SessionRejected,
                        "Duplicate activation",
                    ));
                }
                if s.outstanding_activations.len() >= MAX_RECENT_REQUESTS {
                    return Err(NativeError::new(
                        NativeErrorKind::AdmissionFailed,
                        "Native activation reconciliation queue is full",
                    ));
                }
                let request_id = command.request_id.clone();
                self.bus
                    .submit_project_activation(ProjectActivationRequest {
                        session_id: session,
                        command: command.clone(),
                    })
                    .map_err(queue_error)?;
                let _ = s
                    .outstanding_activations
                    .insert(request_id.clone(), command);
                remember(&mut s, request_id);
                Ok(NativeReply::Accepted)
            }
            NativeRequest::RecoverInitial
            | NativeRequest::RetirementPoll { .. }
            | NativeRequest::RetirementAck { .. } => Err(NativeError::new(
                NativeErrorKind::SessionRejected,
                "Retirement delivery must use the trusted host mailbox",
            )),
            NativeRequest::Poll { session } => {
                require_session(&s, Some(&session))?;
                self.poll_results(&mut s)
            }
            NativeRequest::Suspend { session } => {
                require_session(&s, Some(&session))?;
                let mut config = s.pending.clone();
                config.surface = None;
                config.metrics.generation = config
                    .metrics
                    .generation
                    .checked_add(1)
                    .ok_or("Native generation exhausted")?;
                self.configure(&mut s, config)
            }
            NativeRequest::Retire { session } => {
                require_session(&s, Some(&session))?;
                // Do not discard accepted authoring work or release the renderer's
                // workspace lease. Retirement closes admission, not the document.
                s.retired = true;
                s.applied = None;
                self.bus.try_clear_remote_input().map_err(queue_error)?;
                Ok(NativeReply::Accepted)
            }
            NativeRequest::ReleaseInput { session } => {
                require_session(&s, Some(&session))?;
                self.bus.try_release_remote_input().map_err(queue_error)?;
                Ok(NativeReply::Accepted)
            }
        }
    }

    fn poll_results(&self, s: &mut State) -> Result<NativeReply, NativeError> {
        let mut events = Vec::new();
        let mut activations = Vec::new();
        for _ in 0..MAX_POLL_ITEMS {
            let Some(event) = self.bus.pop_viewport_event() else {
                break;
            };
            if !event.admits_delivery_to(&s.session) {
                continue;
            }
            let event_body = match event.event {
                ViewportEvent::InteractionChanged { ref state }
                    if state.session.as_ref() != Some(&s.session) =>
                {
                    continue;
                }
                ViewportEvent::Snapshot { state } => {
                    ServerEvent::Session(SessionEvent::Snapshot { state: *state })
                }
                event => ServerEvent::Viewport(event),
            };
            events.push(next_event(s, event.request_id, event_body)?);
        }
        for _ in 0..MAX_POLL_ITEMS {
            let Some(result) = self.bus.take_project_activation_result(&s.session) else {
                break;
            };
            if s.outstanding_activations
                .get(&result.reply.request_id)
                .is_some_and(|command| result.reply.matches_command(command))
            {
                let _ = s.outstanding_activations.remove(&result.reply.request_id);
            }
            activations.push(result.reply);
        }
        let telemetry = NativePresentationTelemetry {
            rendered_frames: s.rendered_frames,
            submitted_presents: s.submitted_presents,
            target_fps: s.observed_target_fps.unwrap_or_else(|| {
                s.last_successful
                    .as_ref()
                    .unwrap_or(&s.pending)
                    .metrics
                    .preferred_fps
            }),
            vsync: s.last_successful.as_ref().unwrap_or(&s.pending).vsync,
        };
        Ok(NativeReply::Polled {
            events,
            activations,
            applied: s.applied.clone(),
            failure: s.failure.clone(),
            configuration_status: NativeConfigurationStatus {
                generation: s.pending.metrics.generation,
                phase: if s.retired {
                    NativeConfigurationPhase::RecoveryBlocked
                } else {
                    s.configuration_phase
                },
            },
            telemetry,
        })
    }

    fn configure(
        &self,
        s: &mut State,
        configuration: NativeViewportConfiguration,
    ) -> Result<NativeReply, NativeError> {
        let config = self.benchmark.normalize(configuration)?;
        if config.metrics.generation <= s.pending.metrics.generation {
            return Err(NativeError::new(
                NativeErrorKind::InvalidConfiguration,
                "Stale native configuration generation",
            ));
        }
        // Acceptance is admission, not application. The owner performs GPU
        // preflight before queuing the renderer resize. Keep last_successful.
        self.bus.try_release_remote_input().map_err(queue_error)?;
        s.pending = config.clone();
        s.applied = None;
        s.failure = None;
        s.configuration_phase = if config.surface.is_some() {
            NativeConfigurationPhase::Preparing
        } else {
            NativeConfigurationPhase::Suspended
        };
        Ok(NativeReply::ConfigurationAccepted(config))
    }

    fn admit_input(
        &self,
        s: &mut State,
        command: InputCommand,
    ) -> Result<NativeReply, NativeError> {
        command.validate().map_err(|e| {
            NativeError::caused_by(
                NativeErrorKind::SessionRejected,
                "Invalid Native request",
                e,
            )
        })?;
        let (motion_sequence, input_sequence) = match &command {
            InputCommand::PointerMotion(value) => (Some(value.sequence), None),
            InputCommand::ButtonState(value) => (None, Some(value.sequence)),
            InputCommand::Keyboard(value) => (None, Some(value.sequence)),
            InputCommand::FocusChanged(value) => (None, Some(value.sequence)),
            InputCommand::ReleaseAll(value) => (None, Some(value.sequence)),
            InputCommand::PresentationExtent { sequence, .. } => (None, Some(*sequence)),
            InputCommand::SetModifiers(_) => (None, None),
        };
        if motion_sequence.is_some_and(|seq| seq <= s.last_motion_sequence)
            || input_sequence.is_some_and(|seq| seq <= s.last_input_sequence)
        {
            return Ok(NativeReply::InputIgnored);
        }
        let reset = matches!(&command, InputCommand::ReleaseAll(_));
        if reset {
            self.bus.try_release_remote_input().map_err(queue_error)?;
        } else {
            if require_input(s, &command).is_err() {
                return Ok(NativeReply::InputIgnored);
            }
            // Native motion is coalesced at the DOM boundary, then shares the
            // reliable FIFO with edges. Never enter the unordered latest slot.
            // Transient QueueFull backpressure (e.g. while Bevy projects a large
            // stage) resets local input capture instead of killing the session.
            if let Err(error) = self.bus.submit_reliable_input(command) {
                if let Err(reset_error) = self.bus.try_release_remote_input() {
                    s.retired = true;
                    s.applied = None;
                    let reason =
                        format!("Native input reset failed after queue rejection: {reset_error:?}");
                    s.failure = Some(reason.clone());
                    return Err(NativeError::new(NativeErrorKind::AdmissionFailed, reason));
                }
                if matches!(error, viewport_streaming::RenderServerPortError::QueueFull) {
                    return Ok(NativeReply::InputIgnored);
                }
                return Err(queue_error(error));
            }
        }
        if let Some(seq) = motion_sequence {
            s.last_motion_sequence = seq;
        }
        if let Some(seq) = input_sequence {
            s.last_input_sequence = seq;
        }
        Ok(NativeReply::Accepted)
    }
}

fn queue_error(error: viewport_streaming::RenderServerPortError) -> NativeError {
    // The pinned queue enum does not implement std::error::Error. Preserve
    // its exact variant in the diagnostic and semantic admission category.
    NativeError::new(
        NativeErrorKind::AdmissionFailed,
        format!("Native application queue rejected request: {error:?}"),
    )
}

fn require_session(s: &State, session: Option<&SessionId>) -> Result<(), NativeError> {
    if s.open && !s.retired && session == Some(&s.session) {
        Ok(())
    } else {
        Err(NativeError::new(
            NativeErrorKind::SessionRejected,
            "Native session is not current",
        ))
    }
}

fn require_input(s: &State, input: &InputCommand) -> Result<(), NativeError> {
    let generation = match input {
        InputCommand::PointerMotion(value) => Some(value.stream_generation),
        InputCommand::ButtonState(value) => Some(value.stream_generation),
        InputCommand::Keyboard(value) => Some(value.stream_generation),
        InputCommand::PresentationExtent {
            stream_generation, ..
        } => Some(*stream_generation),
        _ => None,
    };
    let Some(applied) = s.applied.as_ref().filter(|a| a.surface.is_some()) else {
        return Err("Native surface is not currently presented".into());
    };
    if generation.is_some_and(|generation| generation != applied.metrics.generation) {
        return Err("Input belongs to an obsolete native surface".into());
    }
    Ok(())
}

fn remember(s: &mut State, id: String) {
    if s.recent.len() == MAX_RECENT_REQUESTS {
        s.recent.pop_front();
    }
    s.recent.push_back(id);
}

fn next_event(
    s: &mut State,
    request: Option<String>,
    event: ServerEvent,
) -> Result<ServerEventEnvelope, NativeError> {
    s.server_sequence = s
        .server_sequence
        .checked_add(1)
        .ok_or("Native sequence exhausted")?;
    Ok(match request {
        Some(id) => {
            ServerEventEnvelope::for_request(s.session.clone(), s.server_sequence, id, event)
        }
        None => ServerEventEnvelope::new(s.session.clone(), s.server_sequence, event),
    })
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_control_tests.rs"]
mod tests;
