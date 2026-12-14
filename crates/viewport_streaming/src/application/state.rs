use std::collections::{HashMap, HashSet, VecDeque};
use viewport_protocol::{
    AuthorizationPolicy, ClientCommandEnvelope, InputCommand, PointerMotion, RuntimeManifest,
    SemanticSyncStatus, SessionId, ViewportEventEnvelope, ViewportMetrics, ViewportReadModel,
};

use super::types::{ProjectActivationRequest, ProjectActivationResult, SemanticSyncRequest};

#[derive(Debug, Default)]
pub(super) struct PendingMessages {
    pub(super) handoff_sealed: bool,
    pub(super) handoff_controller: Option<SessionId>,
    pub(super) target_restoration: Option<super::interface::TargetRestorationAdmission>,
    pub(super) commands: VecDeque<ClientCommandEnvelope>,
    pub(super) viewport_commands: VecDeque<super::interface::ViewportCommandIngress>,
    pub(super) input_commands: VecDeque<InputCommand>,
    pub(super) latest_pointer_motion: Option<PointerMotion>,
    pub(super) last_pointer_sequence: u64,
    pub(super) input_reset: bool,
    pub(super) input_release: bool,
    pub(super) viewport_events: VecDeque<ViewportEventEnvelope>,
    pub(super) semantic_sync_requests: VecDeque<SemanticSyncRequest>,
    pub(super) semantic_sync_control_requests: HashMap<SessionId, SemanticSyncRequest>,
    pub(super) closed_sessions: HashSet<SessionId>,
    pub(super) latest_snapshot: Option<ViewportReadModel>,
    pub(super) authorization: AuthorizationPolicy,
    pub(super) semantic_sync_statuses: HashMap<SessionId, SemanticSyncStatus>,
    pub(super) project_activations: VecDeque<ProjectActivationRequest>,
    pub(super) project_activation_results: VecDeque<ProjectActivationResult>,
    pub(super) runtime_manifest: Option<RuntimeManifest>,
    pub(super) runtime_blobs: HashMap<String, Vec<u8>>,
    pub(super) pending_stream_configuration: Option<ViewportMetrics>,
    // A stream configuration can originate from a newly connected WebView,
    // whose local generation counter starts over at one. Keep this sequence
    // with the long-lived server interface rather than in a WebRTC session so
    // a reconnect cannot make the Bevy target and frame router disagree.
    pub(super) latest_stream_generation: u64,
}

impl PendingMessages {
    /// Capture loss preserves ordering and cannot weaken a pending reset.
    pub(super) fn release_input(&mut self) {
        self.input_commands.clear();
        self.latest_pointer_motion = None;
        if !self.input_reset {
            self.input_release = true;
        }
    }

    pub(super) fn reset_input(&mut self) {
        self.input_commands.clear();
        self.latest_pointer_motion = None;
        self.last_pointer_sequence = 0;
        self.input_reset = true;
        self.input_release = false;
    }
}
