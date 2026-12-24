//! Per-view closed-loop frame-budget governor and demand-driven render scheduler.
//!
//! The governor defaults to [`QualityPolicy::Fixed`] and never overrides an
//! explicit fixed-quality user selection. In [`QualityPolicy::Adaptive`] mode
//! it applies EWMA smoothing, hysteretic slow/fast sample thresholds, a minimum
//! settle interval, and explicit bottleneck classification that never guesses
//! GPU-bound when hardware GPU timestamps are unavailable.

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

/// Explicit frame bottleneck classification.
///
/// GPU bottlenecks are only classified when real hardware GPU timestamps are
/// available; missing timestamps never produce speculative GPU attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BottleneckKind {
    CpuSubmit,
    GpuGeometry,
    GpuPixel,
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

    /// Relative edge-segment budget multiplier applied when adaptive quality
    /// scales down under sustained frame-budget pressure.
    #[must_use]
    fn edge_budget_scale(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::High => 0.85,
            Self::Medium => 0.65,
            Self::Low => 0.45,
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
    pub(crate) upload_duration_ms: Option<f64>,
    pub(crate) rendered_triangles: u64,
    pub(crate) draw_calls: u64,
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

    #[must_use]
    pub(crate) fn edge_budget_scale(&self) -> f32 {
        self.current_level().edge_budget_scale()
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

        let measured_ms = match sample.gpu_duration_ms {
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

    match sample.gpu_duration_ms {
        Some(gpu_ms) if gpu_ms > sample.target_frame_ms && gpu_ms >= sample.cpu_duration_ms => {
            if sample.rendered_triangles >= GEOMETRY_PRESSURE_TRIANGLES
                || sample.draw_calls >= GEOMETRY_PRESSURE_DRAW_CALLS
            {
                BottleneckKind::GpuGeometry
            } else {
                BottleneckKind::GpuPixel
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

/// Accumulates frame dirty reasons and computes demand-driven sleep windows.
#[derive(Debug, Clone)]
pub(crate) struct DemandRenderScheduler {
    mode: SchedulerMode,
    dirty_mask: u16,
    idle_poll_interval: Duration,
    last_render_at: Option<Instant>,
}

impl Default for DemandRenderScheduler {
    fn default() -> Self {
        Self {
            mode: SchedulerMode::Continuous,
            dirty_mask: 0,
            idle_poll_interval: DEFAULT_IDLE_POLL_INTERVAL,
            last_render_at: None,
        }
    }
}

impl DemandRenderScheduler {
    #[must_use]
    pub(crate) fn from_env() -> Self {
        let mode = if std::env::var_os("NEMETON_DEMAND_RENDER").is_some_and(|value| value == "1") {
            SchedulerMode::DemandDriven
        } else {
            SchedulerMode::Continuous
        };
        Self {
            mode,
            ..Self::default()
        }
    }

    pub(crate) fn mark_dirty(&mut self, reason: DirtyReason) {
        self.dirty_mask |= reason as u16;
    }

    /// Consumes accumulated dirty reasons after a rendered frame.
    pub(crate) fn record_rendered(&mut self, now: Instant) -> u16 {
        let consumed = self.dirty_mask;
        self.dirty_mask = 0;
        self.last_render_at = Some(now);
        consumed
    }

    /// Returns the wait duration before the next frame tick. In
    /// [`SchedulerMode::Continuous`] mode, `configured_wait` is returned
    /// unchanged.
    #[must_use]
    pub(crate) fn next_wait(
        &self,
        configured_wait: Option<Duration>,
        now: Instant,
    ) -> Option<Duration> {
        match self.mode {
            SchedulerMode::Continuous => configured_wait,
            SchedulerMode::DemandDriven => {
                if self.dirty_mask != 0 {
                    configured_wait
                } else {
                    let remaining = match self.last_render_at {
                        Some(last) => self
                            .idle_poll_interval
                            .saturating_sub(now.saturating_duration_since(last)),
                        None => Duration::ZERO,
                    };
                    Some(remaining)
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/governor_tests.rs"]
mod tests;
