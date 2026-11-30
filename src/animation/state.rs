use bevy::prelude::Resource;
use viewport_protocol::{TimelinePlaybackReadiness, TimelineReadModel};

use crate::cache::scene::payload::SceneTimelineDomain;

/// Animation playback clock. Time is held in seconds and translated into USD
/// time codes by the evaluator.
#[derive(Resource, Debug, Clone, Copy)]
pub struct UsdStageTime {
    pub seconds: f64,
    pub playing: bool,
    pub start_time_code: f64,
    pub end_time_code: f64,
    pub time_codes_per_second: f64,
    /// Prevents a loaded stage from overwriting a user scrub every frame.
    pub initialized: bool,
    stage_identity: Option<(u64, u64)>,
    observed_stage_range: Option<(u64, u64, u64, bool, u64)>,
    pub(super) preview_domain_prepared: bool,
    pub(super) cached_handoff: bool,
    pub playback_readiness: TimelinePlaybackReadiness,
}

impl Default for UsdStageTime {
    fn default() -> Self {
        Self {
            seconds: 0.0,
            playing: false,
            start_time_code: 0.0,
            end_time_code: 0.0,
            time_codes_per_second: 24.0,
            initialized: false,
            stage_identity: None,
            observed_stage_range: None,
            preview_domain_prepared: false,
            cached_handoff: false,
            playback_readiness: TimelinePlaybackReadiness::Preparing,
        }
    }
}

impl UsdStageTime {
    pub(crate) fn stage_identity(&self) -> Option<(u64, u64)> {
        self.stage_identity
    }

    pub(crate) fn observed_stage_range(&self) -> Option<(u64, u64, u64, bool, u64)> {
        self.observed_stage_range
    }

    pub(crate) fn set_observed_stage_range(&mut self, range: (u64, u64, u64, bool, u64)) {
        self.observed_stage_range = Some(range);
    }

    pub(crate) fn clear_observed_stage_range(&mut self) {
        self.observed_stage_range = None;
    }

    pub(crate) fn reset_for_stage(&mut self, stage_identity: Option<(u64, u64)>) {
        *self = Self {
            stage_identity,
            ..Self::default()
        };
    }

    /// Install read-only timing metadata without declaring playback ready.
    /// The canonical evaluator still qualifies the actual domain and bindings.
    pub(crate) fn prepare_domain_preview(&mut self, domain: Option<SceneTimelineDomain>) {
        let domain = domain.filter(|domain| domain.validate().is_ok());
        self.start_time_code = domain.map_or(0.0, |domain| domain.start_time_code);
        self.end_time_code = domain.map_or(0.0, |domain| domain.end_time_code);
        self.time_codes_per_second = domain.map_or(24.0, |domain| domain.time_codes_per_second);
        self.seconds = 0.0;
        self.playing = false;
        self.initialized = false;
        self.preview_domain_prepared = true;
        self.cached_handoff = false;
        self.playback_readiness = TimelinePlaybackReadiness::Preparing;
    }

    pub(crate) fn read_model(&self) -> TimelineReadModel {
        TimelineReadModel {
            seconds: self.seconds,
            playing: self.playing
                && matches!(
                    self.playback_readiness,
                    TimelinePlaybackReadiness::CanonicalReady
                        | TimelinePlaybackReadiness::CachedReady
                ),
            start_time_code: self.start_time_code,
            end_time_code: self.end_time_code,
            time_codes_per_second: self.time_codes_per_second,
            playback_readiness: self.playback_readiness,
        }
    }

    /// Transfer the single candidate playhead to canonical projection. The
    /// first canonical evaluator tick must sample it before advancing again.
    pub(crate) fn prepare_cached_handoff(&mut self, candidate: Self, identity: Option<(u64, u64)>) {
        self.reset_for_stage(identity);
        self.prepare_domain_preview(Some(SceneTimelineDomain {
            start_time_code: candidate.start_time_code,
            end_time_code: candidate.end_time_code,
            time_codes_per_second: candidate.time_codes_per_second,
        }));
        self.seconds = candidate.seconds.clamp(0.0, self.duration_seconds());
        self.playing = candidate.playing;
        // Retain the handoff marker internally; the public
        // readiness is Preparing until canonical projection is actually ready.
        self.cached_handoff = true;
    }

    /// Returns the current playback position in USD time-code units.
    pub fn current_time_code(&self) -> f64 {
        self.start_time_code + self.seconds * self.time_codes_per_second
    }

    /// Returns the authored playback range expressed in seconds.
    pub fn duration_seconds(&self) -> f64 {
        (self.end_time_code - self.start_time_code).max(0.0) / self.time_codes_per_second
    }
}
