//! Per-view closed-loop frame-budget governor and demand-driven render scheduler.
//!
//! The governor defaults to [`QualityPolicy::Fixed`] and never overrides an
//! explicit fixed-quality user selection. In [`QualityPolicy::Adaptive`] mode
//! it applies EWMA smoothing, hysteretic slow/fast sample thresholds, a minimum
//! settle interval, and explicit bottleneck classification that never guesses
//! GPU-bound when hardware GPU timestamps are unavailable and never guesses
//! pixel-bound when render-world draw/triangle provenance is incomplete.

use std::time::{Duration, Instant};

use bevy::prelude::Resource;
use viewport_protocol::{QualityFloor, QualityPolicy};

const EWMA_ALPHA: f64 = 0.25;
const SLOW_RATIO: f64 = 1.15;
const FAST_RATIO: f64 = 0.80;
const SLOW_STREAK_THRESHOLD: u32 = 6;
const FAST_STREAK_THRESHOLD: u32 = 12;
const SETTLE_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const GEOMETRY_PRESSURE_TRIANGLES: u64 = 500_000;
const GEOMETRY_PRESSURE_DRAW_CALLS: u64 = 2_000;

const RETAINED_FIXED_RESOLUTION_REASON: &str =
    "offscreen_frame_size_lock_and_msaa_pipeline_invariants";

/// Explicit frame bottleneck classification.
///
/// GPU bottlenecks are only classified when real hardware GPU timestamps are
/// available; missing timestamps never produce speculative GPU attribution,
/// and incomplete, stale, capped, or GPU-indirect-culled draw counters report
/// [`BottleneckKind::GpuUnknown`] rather than guessing pixel-bound work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BottleneckKind {
    CpuSubmit,
    GpuGeometry,
    GpuPixel,
    GpuUnknown,
    Upload,
    #[default]
    Unknown,
}

/// Ordered quality steps bounded by [`QualityFloor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum AdaptiveQualityLevel {
    #[default]
    Full,
    High,
    Medium,
    Low,
}

impl AdaptiveQualityLevel {
    fn from_floor(floor: QualityFloor) -> Self {
        match floor {
            QualityFloor::High => Self::High,
            QualityFloor::Medium => Self::Medium,
            QualityFloor::Low => Self::Low,
        }
    }

    fn step_down(self, floor: QualityFloor) -> Self {
        let lowest = Self::from_floor(floor);
        let next = match self {
            Self::Full => Self::High,
            Self::High => Self::Medium,
            Self::Medium | Self::Low => Self::Low,
        };
        if next > lowest { lowest } else { next }
    }

    fn step_up(self) -> Self {
        match self {
            Self::Full | Self::High => Self::Full,
            Self::Medium => Self::High,
            Self::Low => Self::Medium,
        }
    }

    fn edge_budget_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 0.85,
            Self::Medium => 0.65,
            Self::Low => 0.45,
        }
    }

    fn lod_threshold_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 1.25,
            Self::Medium => 1.60,
            Self::Low => 2.20,
        }
    }

    fn shadow_cascade_cap(self) -> usize {
        match self {
            Self::Full => 4,
            Self::High => 3,
            Self::Medium => 2,
            Self::Low => 1,
        }
    }

    fn shadow_distance_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 0.85,
            Self::Medium => 0.65,
            Self::Low => 0.50,
        }
    }

    fn shadow_map_size_scale(self) -> f32 {
        match self {
            Self::Full | Self::High => 1.0,
            Self::Medium => 0.5,
            Self::Low => 0.25,
        }
    }

    fn upload_budget_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 0.75,
            Self::Medium => 0.50,
            Self::Low => 0.25,
        }
    }

    fn mild_upload_budget_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 0.90,
            Self::Medium => 0.75,
            Self::Low => 0.60,
        }
    }
}

/// Explicit resolution and sampling adaptation posture reported by the
/// governor.
///
/// Arbitrary dynamic `OffscreenTarget` scaling breaks native presentation
/// frame-size matching (`OffscreenTarget` dimensions must match the host
/// compositor's requested physical surface size), and dynamic `Msaa` toggling
/// triggers pipeline re-specialization hitches while violating occlusion,
/// OIT, and selection-coverage invariants. Resolution and MSAA therefore remain
/// fixed at host/user configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolutionSamplingAdaptation {
    RetainedFixed { reason: &'static str },
}

/// Bottleneck-directed adaptation directives exposed by
/// [`ViewQualityGovernor`].
///
/// Always equals [`AdaptiveQualityDirectives::baseline`] whenever
/// [`QualityPolicy::Fixed`] is configured or the active tier is
/// [`AdaptiveQualityLevel::Full`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AdaptiveQualityDirectives {
    pub(crate) edge_budget_scale: f32,
    pub(crate) lod_threshold_scale: f32,
    pub(crate) shadow_cascade_cap: usize,
    pub(crate) shadow_distance_scale: f32,
    pub(crate) shadow_map_size_scale: f32,
    pub(crate) upload_budget_scale: f32,
    pub(crate) visual_streaming_rate_scale: f32,
    pub(crate) resolution_sampling: ResolutionSamplingAdaptation,
}

impl AdaptiveQualityDirectives {
    #[must_use]
    pub(crate) const fn baseline() -> Self {
        Self {
            edge_budget_scale: 1.0,
            lod_threshold_scale: 1.0,
            shadow_cascade_cap: 4,
            shadow_distance_scale: 1.0,
            shadow_map_size_scale: 1.0,
            upload_budget_scale: 1.0,
            visual_streaming_rate_scale: 1.0,
            resolution_sampling: ResolutionSamplingAdaptation::RetainedFixed {
                reason: RETAINED_FIXED_RESOLUTION_REASON,
            },
        }
    }
}

/// Validity state of an incoming frame timing observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameSampleCondition {
    SteadyState,
    Warmup,
    ResizeTransition,
    VsyncClamped,
}

/// Single frame timing observation fed into [`ViewQualityGovernor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GovernorFrameSample {
    pub(crate) epoch: u64,
    pub(crate) target_frame_ms: f64,
    pub(crate) cpu_duration_ms: f64,
    pub(crate) gpu_duration_ms: Option<f64>,
    pub(crate) gpu_timing_available: bool,
    pub(crate) upload_duration_ms: Option<f64>,
    pub(crate) submitted_draw_batches: Option<u64>,
    pub(crate) submitted_triangles: Option<u64>,
    pub(crate) draw_counters_complete: bool,
    pub(crate) includes_gpu_indirect_culling: bool,
    pub(crate) condition: FrameSampleCondition,
}

/// Outcome of observing one frame timing sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GovernorStepOutcome {
    Ignored,
    FixedUnchanged,
    Steady,
    Downgraded(AdaptiveQualityLevel),
    Upgraded(AdaptiveQualityLevel),
}

/// Per-view closed-loop quality governor.
#[derive(Resource, Debug, Clone)]
pub(crate) struct ViewQualityGovernor {
    policy: QualityPolicy,
    floor: QualityFloor,
    level: AdaptiveQualityLevel,
    epoch: u64,
    ewma_frame_ms: Option<f64>,
    slow_streak: u32,
    fast_streak: u32,
    last_transition_at: Option<Instant>,
    bottleneck: BottleneckKind,
    ignored_samples: u64,
}

impl Default for ViewQualityGovernor {
    fn default() -> Self {
        Self {
            policy: QualityPolicy::Fixed,
            floor: QualityFloor::Medium,
            level: AdaptiveQualityLevel::Full,
            epoch: 0,
            ewma_frame_ms: None,
            slow_streak: 0,
            fast_streak: 0,
            last_transition_at: None,
            bottleneck: BottleneckKind::Unknown,
            ignored_samples: 0,
        }
    }
}

impl ViewQualityGovernor {
    /// Synchronizes user-authored policy and floor settings, resetting streaks
    /// and restoring [`AdaptiveQualityLevel::Full`] whenever policy is `Fixed`.
    pub(crate) fn sync_configuration(&mut self, policy: QualityPolicy, floor: QualityFloor) {
        if self.policy == policy && self.floor == floor {
            return;
        }
        self.policy = policy;
        self.floor = floor;
        self.reset_window();
        match policy {
            QualityPolicy::Fixed => {
                self.level = AdaptiveQualityLevel::Full;
            }
            QualityPolicy::Adaptive => {
                let lowest = AdaptiveQualityLevel::from_floor(floor);
                if self.level > lowest {
                    self.level = lowest;
                }
            }
        }
    }

    /// Resets transient EWMA and streak state when the view epoch changes
    /// (scene activation, camera mode switch, or viewport resize).
    pub(crate) fn reset_for_epoch(&mut self, epoch: u64) {
        if self.epoch == epoch {
            return;
        }
        self.epoch = epoch;
        self.reset_window();
    }

    /// Clears transient EWMA, hysteresis streaks, and bottleneck classification
    /// without altering the configured policy, floor, or current quality tier.
    pub(crate) fn reset_window(&mut self) {
        self.ewma_frame_ms = None;
        self.slow_streak = 0;
        self.fast_streak = 0;
        self.last_transition_at = None;
        self.bottleneck = BottleneckKind::Unknown;
    }

    #[must_use]
    fn current_level(&self) -> AdaptiveQualityLevel {
        match self.policy {
            QualityPolicy::Fixed => AdaptiveQualityLevel::Full,
            QualityPolicy::Adaptive => self.level,
        }
    }

    #[must_use]
    pub(crate) fn bottleneck(&self) -> BottleneckKind {
        self.bottleneck
    }

    /// Computes bottleneck-directed adaptation targets for qualified renderer
    /// owners. Always returns neutral baseline values when policy is `Fixed`
    /// or the governor is at [`AdaptiveQualityLevel::Full`].
    #[must_use]
    pub(crate) fn directives(&self) -> AdaptiveQualityDirectives {
        let level = self.current_level();
        if self.policy == QualityPolicy::Fixed || level == AdaptiveQualityLevel::Full {
            return AdaptiveQualityDirectives::baseline();
        }

        let baseline = AdaptiveQualityDirectives::baseline();
        let edge_budget_scale = match self.bottleneck {
            BottleneckKind::CpuSubmit
            | BottleneckKind::GpuGeometry
            | BottleneckKind::GpuUnknown
            | BottleneckKind::Unknown => level.edge_budget_scale(),
            BottleneckKind::Upload | BottleneckKind::GpuPixel => baseline.edge_budget_scale,
        };
        let lod_threshold_scale = match self.bottleneck {
            BottleneckKind::GpuGeometry
            | BottleneckKind::CpuSubmit
            | BottleneckKind::GpuUnknown
            | BottleneckKind::Unknown => level.lod_threshold_scale(),
            BottleneckKind::Upload | BottleneckKind::GpuPixel => baseline.lod_threshold_scale,
        };
        let (shadow_cascade_cap, shadow_distance_scale, shadow_map_size_scale) =
            match self.bottleneck {
                BottleneckKind::GpuPixel
                | BottleneckKind::GpuGeometry
                | BottleneckKind::GpuUnknown
                | BottleneckKind::CpuSubmit
                | BottleneckKind::Unknown => (
                    level.shadow_cascade_cap(),
                    level.shadow_distance_scale(),
                    level.shadow_map_size_scale(),
                ),
                BottleneckKind::Upload => (
                    baseline.shadow_cascade_cap,
                    baseline.shadow_distance_scale,
                    baseline.shadow_map_size_scale,
                ),
            };
        let (upload_budget_scale, visual_streaming_rate_scale) = match self.bottleneck {
            BottleneckKind::Upload | BottleneckKind::CpuSubmit => {
                (level.upload_budget_scale(), level.upload_budget_scale())
            }
            BottleneckKind::Unknown => (
                level.mild_upload_budget_scale(),
                level.mild_upload_budget_scale(),
            ),
            BottleneckKind::GpuPixel | BottleneckKind::GpuGeometry | BottleneckKind::GpuUnknown => {
                (
                    baseline.upload_budget_scale,
                    baseline.visual_streaming_rate_scale,
                )
            }
        };

        AdaptiveQualityDirectives {
            edge_budget_scale,
            lod_threshold_scale,
            shadow_cascade_cap,
            shadow_distance_scale,
            shadow_map_size_scale,
            upload_budget_scale,
            visual_streaming_rate_scale,
            resolution_sampling: baseline.resolution_sampling,
        }
    }

    #[must_use]
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    #[must_use]
    pub(crate) fn ignored_samples(&self) -> u64 {
        self.ignored_samples
    }

    /// Consumes one frame sample and updates the adaptive quality tier when
    /// running under [`QualityPolicy::Adaptive`].
    pub(crate) fn observe(
        &mut self,
        sample: GovernorFrameSample,
        now: Instant,
    ) -> GovernorStepOutcome {
        if sample.condition == FrameSampleCondition::ResizeTransition && sample.epoch == self.epoch
        {
            self.reset_window();
            self.ignored_samples = self.ignored_samples.saturating_add(1);
            return GovernorStepOutcome::Ignored;
        }
        if !self.is_sample_valid(&sample) {
            self.ignored_samples = self.ignored_samples.saturating_add(1);
            return GovernorStepOutcome::Ignored;
        }

        self.bottleneck = classify_bottleneck(&sample);

        if self.policy == QualityPolicy::Fixed {
            self.level = AdaptiveQualityLevel::Full;
            return GovernorStepOutcome::FixedUnchanged;
        }

        let measured_ms = match sample
            .gpu_duration_ms
            .filter(|_| sample.gpu_timing_available)
        {
            Some(gpu_ms) => sample.cpu_duration_ms.max(gpu_ms),
            None => sample.cpu_duration_ms,
        };
        let ewma = match self.ewma_frame_ms {
            Some(previous) => EWMA_ALPHA * measured_ms + (1.0 - EWMA_ALPHA) * previous,
            None => measured_ms,
        };
        self.ewma_frame_ms = Some(ewma);

        let slow_cutoff = sample.target_frame_ms * SLOW_RATIO;
        let fast_cutoff = sample.target_frame_ms * FAST_RATIO;

        if ewma > slow_cutoff {
            self.slow_streak = self.slow_streak.saturating_add(1);
            self.fast_streak = 0;
        } else if ewma < fast_cutoff {
            self.fast_streak = self.fast_streak.saturating_add(1);
            self.slow_streak = 0;
        } else {
            self.slow_streak = 0;
            self.fast_streak = 0;
            return GovernorStepOutcome::Steady;
        }

        let settled = self
            .last_transition_at
            .is_none_or(|previous| now.saturating_duration_since(previous) >= SETTLE_INTERVAL);
        if !settled {
            return GovernorStepOutcome::Steady;
        }

        if self.slow_streak >= SLOW_STREAK_THRESHOLD {
            let next = self.level.step_down(self.floor);
            if next != self.level {
                self.level = next;
                self.slow_streak = 0;
                self.fast_streak = 0;
                self.last_transition_at = Some(now);
                return GovernorStepOutcome::Downgraded(next);
            }
        } else if self.fast_streak >= FAST_STREAK_THRESHOLD {
            let next = self.level.step_up();
            if next != self.level {
                self.level = next;
                self.slow_streak = 0;
                self.fast_streak = 0;
                self.last_transition_at = Some(now);
                return GovernorStepOutcome::Upgraded(next);
            }
        }

        GovernorStepOutcome::Steady
    }

    fn is_sample_valid(&self, sample: &GovernorFrameSample) -> bool {
        if sample.epoch != self.epoch {
            return false;
        }
        if sample.condition != FrameSampleCondition::SteadyState {
            return false;
        }
        if !sample.target_frame_ms.is_finite() || sample.target_frame_ms <= 0.0 {
            return false;
        }
        if !sample.cpu_duration_ms.is_finite() || sample.cpu_duration_ms < 0.0 {
            return false;
        }
        if let Some(gpu_ms) = sample.gpu_duration_ms
            && (!gpu_ms.is_finite() || gpu_ms < 0.0)
        {
            return false;
        }
        if let Some(upload_ms) = sample.upload_duration_ms
            && (!upload_ms.is_finite() || upload_ms < 0.0)
        {
            return false;
        }
        true
    }
}

fn classify_bottleneck(sample: &GovernorFrameSample) -> BottleneckKind {
    if let Some(upload_ms) = sample.upload_duration_ms
        && upload_ms > sample.target_frame_ms * 0.40
        && upload_ms >= sample.cpu_duration_ms * 0.50
    {
        return BottleneckKind::Upload;
    }

    let valid_gpu_ms = sample
        .gpu_duration_ms
        .filter(|_| sample.gpu_timing_available);
    match valid_gpu_ms {
        Some(gpu_ms) if gpu_ms > sample.target_frame_ms && gpu_ms >= sample.cpu_duration_ms => {
            let high_draws = sample
                .submitted_draw_batches
                .is_some_and(|batches| batches >= GEOMETRY_PRESSURE_DRAW_CALLS);
            let high_triangles = sample
                .submitted_triangles
                .is_some_and(|triangles| triangles >= GEOMETRY_PRESSURE_TRIANGLES);
            if sample.draw_counters_complete && (high_draws || high_triangles) {
                BottleneckKind::GpuGeometry
            } else if sample.draw_counters_complete
                && !sample.includes_gpu_indirect_culling
                && sample.submitted_draw_batches.is_some()
                && sample.submitted_triangles.is_some()
            {
                BottleneckKind::GpuPixel
            } else {
                BottleneckKind::GpuUnknown
            }
        }
        Some(_) if sample.cpu_duration_ms > sample.target_frame_ms => BottleneckKind::CpuSubmit,
        None if sample.cpu_duration_ms > sample.target_frame_ms => BottleneckKind::CpuSubmit,
        _ => BottleneckKind::Unknown,
    }
}

/// Dirty-reason categories for demand-driven rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub(crate) enum DirtyReason {
    CameraOrInput = 1 << 0,
    TimelineOrAnimation = 1 << 1,
    StageOrProjection = 1 << 2,
    SettingsOrSelection = 1 << 3,
    Resize = 1 << 4,
    PendingResourceOrAck = 1 << 5,
    RemoteSubscriber = 1 << 6,
    TemporalAccumulation = 1 << 7,
    HostRedraw = 1 << 8,
}

/// Explicit cadence mode. Defaults to [`SchedulerMode::Continuous`] so existing
/// continuous cadence, acknowledgement, and streaming behavior stay unchanged
/// unless demand-driven scheduling is explicitly opted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SchedulerMode {
    #[default]
    Continuous,
    DemandDriven,
}

impl SchedulerMode {
    #[must_use]
    pub(crate) fn from_env() -> Self {
        if std::env::var_os("NEMETON_DEMAND_RENDER").is_some_and(|value| value == "1") {
            Self::DemandDriven
        } else {
            Self::Continuous
        }
    }
}

/// Accumulates frame dirty reasons and computes demand-driven sleep windows.
#[derive(Debug, Clone)]
pub(crate) struct DemandRenderScheduler {
    mode: SchedulerMode,
    dirty_mask: u16,
    idle_poll_interval: Duration,
}

impl Default for DemandRenderScheduler {
    fn default() -> Self {
        Self::new(SchedulerMode::Continuous)
    }
}

impl DemandRenderScheduler {
    #[must_use]
    pub(crate) fn new(mode: SchedulerMode) -> Self {
        Self {
            mode,
            dirty_mask: 0,
            idle_poll_interval: DEFAULT_IDLE_POLL_INTERVAL,
        }
    }

    pub(crate) fn mark_dirty(&mut self, reason: DirtyReason) {
        self.dirty_mask |= reason as u16;
    }

    /// Consumes accumulated dirty reasons after a rendered frame.
    pub(crate) fn record_rendered(&mut self) {
        self.dirty_mask = 0;
    }

    /// Returns the target frame interval before the next tick. Callers
    /// subtract the current frame's elapsed duration before sleeping. In
    /// [`SchedulerMode::Continuous`] mode, `configured_wait` is returned
    /// unchanged.
    #[must_use]
    pub(crate) fn next_wait(&self, configured_wait: Option<Duration>) -> Option<Duration> {
        match self.mode {
            SchedulerMode::Continuous => configured_wait,
            SchedulerMode::DemandDriven => {
                if self.dirty_mask != 0 {
                    configured_wait
                } else {
                    Some(self.idle_poll_interval)
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/governor_tests.rs"]
mod tests;
