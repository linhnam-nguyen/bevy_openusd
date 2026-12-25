//! Local GPU presentation configuration and native bulk wire contracts.
//! No codec or transport-specific counters.

pub mod bulk;

use serde::{Deserialize, Serialize};

use crate::{
    ClientCommandEnvelope, InputCommand, ProtocolValidationError, ServerEventEnvelope, SessionId,
    StreamLimits, ViewportMetrics,
};

/// Trusted host launch intent, distinct from compositor availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeHostMode {
    RemoteRequested,
    NativeReady,
    /// A retired owner has an unacknowledged initial delivery; mount only to reconcile it.
    NativeRecoveryOnly,
    NativeUnavailable {
        reason: String,
    },
}

/// The physical content rectangle relative to the composition host's client area.
/// The trusted platform adapter must verify the rectangle against its HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSurfaceRect {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

/// Render output size and presentation geometry are intentionally independent.
/// A missing surface rectangle means hidden/minimized, not a 0x0 GPU texture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeViewportConfiguration {
    pub metrics: ViewportMetrics,
    pub surface: Option<NativeSurfaceRect>,
    pub vsync: bool,
}

impl NativeViewportConfiguration {
    /// Validates shared input and resource limits before normalizing the render size.
    /// The physical rectangle is not normalized to the render resolution.
    pub fn normalized(mut self) -> Result<Self, ProtocolValidationError> {
        self.metrics.validate()?;
        if self.metrics.generation == 0 {
            return Err(ProtocolValidationError::InvalidSequence);
        }
        if let Some(rect) = self.surface {
            if rect.width == 0
                || rect.height == 0
                || rect.left.checked_add(rect.width).is_none()
                || rect.top.checked_add(rect.height).is_none()
                || rect.width > 16_384
                || rect.height > 16_384
            {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "native.surface",
                });
            }
        }
        // Unlike a stream, an uncapped local render request must remain uncapped.
        let preferred_fps = self.metrics.preferred_fps;
        self.metrics = StreamLimits::default().normalize(&self.metrics);
        self.metrics.preferred_fps = preferred_fps;
        Ok(self)
    }

    /// Maps content-relative CSS coordinates to the output render target once.
    /// No extra DPR multiplication: the render dimensions already express pixels.
    pub fn render_position(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        self.surface?;
        let width = self.metrics.css_width as f32;
        let height = self.metrics.css_height as f32;
        if !x.is_finite()
            || !y.is_finite()
            || width <= 0.0
            || height <= 0.0
            || x < 0.0
            || y < 0.0
            || x >= width
            || y >= height
        {
            return None;
        }
        Some((
            x / width * self.metrics.requested_width as f32,
            y / height * self.metrics.requested_height as f32,
        ))
    }
}

/// Availability is reported by the host, never inferred from the OS or a client flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NativeViewportAvailability {
    Unavailable {
        reason: String,
    },
    Ready,
    /// Retained initial delivery is accessible, but rendering and authoring are not.
    RecoveryOnly,
}

/// Explicit presentation intent used by the shared desktop viewport controls.
/// Geometry observation is not a user settings intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSettingsIntent {
    AutoResolution,
    FixedResolution { width: u32, height: u32 },
    RendererFps(Option<u32>),
    Vsync(bool),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum NativeRequest<Activation> {
    Handshake(ClientCommandEnvelope),
    /// Trusted local host only: retrieve an unacknowledged initial delivery.
    /// An exact retained Opened may also be recovered from its retired owner.
    /// Cannot resume an already acknowledged authoring session.
    RecoverInitial,
    Command(ClientCommandEnvelope),
    Configure {
        session: SessionId,
        configuration: NativeViewportConfiguration,
    },
    Motion {
        session: SessionId,
        command: InputCommand,
    },
    /// Ordered local input, including button-position snapshots and reliable edges.
    Input {
        session: SessionId,
        command: InputCommand,
    },
    Activate {
        session: SessionId,
        command: Activation,
    },
    Poll {
        session: SessionId,
    },
    ReleaseInput {
        session: SessionId,
    },
    Suspend {
        session: SessionId,
    },
    /// Permanently retire admission for this session; the host retains document authority.
    Retire {
        session: SessionId,
    },
    /// Trusted main-window host only. Does not reopen command admission.
    RetirementPoll {
        session: SessionId,
    },
    /// Acknowledge a live or retired delivery only after authoritative reduction.
    /// Retains the existing wire name for compatibility.
    RetirementAck {
        session: SessionId,
        ticket: u64,
    },
}

/// Local presentation counters. Submitted present requests are distinct from
/// measured physical-display FPS; no codec or network counters are invented.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativePresentationTelemetry {
    /// Generation-qualified GPU image publications, not physical display refreshes.
    pub rendered_frames: u64,
    /// Successful present submissions, not measured displayed frames.
    pub submitted_presents: u64,
    /// Observed effective renderer target when available, otherwise initial target.
    pub target_fps: Option<u32>,
    pub vsync: bool,
}

/// Application progress for the configuration generation reported in a poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeConfigurationPhase {
    #[default]
    Preparing,
    Suspended,
    Applied,
    Failed,
    RecoveryBlocked,
    Diagnostic,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeConfigurationStatus {
    pub generation: u64,
    pub phase: NativeConfigurationPhase,
}

/// Native delivery uses the same event envelopes and project replies as WebRTC.
/// Presentation telemetry is separate; no invented codec or network numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum NativeReply<Activation> {
    Opened {
        session: SessionId,
        events: Vec<ServerEventEnvelope>,
        configuration: NativeViewportConfiguration,
        /// Immutable for the lifetime of this owner; never inferred from normalization.
        #[serde(default)]
        benchmark_resolution: Option<(u32, u32)>,
        #[serde(default)]
        benchmark_fps_locked: bool,
        #[serde(default)]
        benchmark_vsync_locked: bool,
    },
    /// Retained result delivery, used for both live and retired IPC batches.
    RetirementDelivery {
        ticket: u64,
        reply: Box<NativeReply<Activation>>,
    },
    RetirementIdle,
    Accepted,
    InputIgnored,
    ConfigurationAccepted(NativeViewportConfiguration),
    Polled {
        events: Vec<ServerEventEnvelope>,
        activations: Vec<Activation>,
        applied: Option<NativeViewportConfiguration>,
        failure: Option<String>,
        /// The phase and failure belong to this exact accepted generation.
        #[serde(default)]
        configuration_status: NativeConfigurationStatus,
        #[serde(default)]
        telemetry: NativePresentationTelemetry,
    },
}

/// A record of an admitted operation or an authoritative, acknowledged delivery.
/// Recovery consumers reduce these records; they must never resubmit commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum NativeRecoveryRecord<Command, Activation> {
    ActivationAdmitted(Command),
    CommandAdmitted {
        request_id: String,
        sequence: u64,
    },
    Delivery {
        ticket: u64,
        reply: NativeReply<Activation>,
    },
}

/// The host owns the logical session. Each new WebView gets a separately fenced
/// attachment, the exact acknowledged prefix and any pending delivery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeRecoveryAttachment<Command, Activation> {
    pub attachment: String,
    pub session: Option<SessionId>,
    pub configuration: NativeViewportConfiguration,
    pub client_sequence: u64,
    pub request_counter: u64,
    pub retired: bool,
    pub journal: Vec<NativeRecoveryRecord<Command, Activation>>,
    pub pending_ticket: Option<u64>,
    pub pending_reply: Option<NativeReply<Activation>>,
}
