//! Viewport playback clock bridged to `usd_bevy::StageTime`.

use bevy::prelude::*;
use usd_bevy::{
    AnimatedPrims, LiveStage, ProgressiveProjectionState, ProjectionReadiness, StageTime,
};
use viewport_protocol::{
    TimelinePlaybackReadiness, TimelineReadModel, ViewportEvent, ViewportEventEnvelope,
};

use super::UsdStageTime;
use crate::api::ViewportEventOutbox;

const TIMELINE_EVENT_INTERVAL_SECONDS: f64 = 0.1;

#[derive(Default)]
pub(crate) struct TimelinePublicationState {
    elapsed_since_publish: f64,
    last: Option<TimelineReadModel>,
}

/// Advance the viewport clock and publish its current USD time code to the
/// live route system. `LiveStagePlugin` resamples animated routes when this
/// resource changes; the viewport no longer owns a second animation evaluator.
pub(crate) fn tick_stage_time(
    time: Res<Time>,
    mut clock: ResMut<UsdStageTime>,
    mut stage_time: ResMut<StageTime>,
    stage: Option<NonSend<LiveStage>>,
    animated: Res<AnimatedPrims>,
    projection: Option<Res<ProgressiveProjectionState>>,
    preview: Option<
        Res<crate::viewport::rendering::residency::activation_preview::WarmScenePreview>,
    >,
) {
    // Preserve the retained clock for rollback while the isolated preview owns
    // the active candidate playhead. The old Stage is never a cache writer.
    if preview.is_some() {
        return;
    }
    let stage_identity = stage.as_ref().map(|stage| stage.stage_identity());
    if clock.stage_identity() != stage_identity {
        clock.reset_for_stage(stage_identity);
    }
    let Some(stage) = stage else {
        stage_time.current = 0.0;
        return;
    };
    if let Some(projection) = projection.as_ref().filter(|state| {
        state.session_id() != Some(stage.session_id())
            || state.readiness() != ProjectionReadiness::Ready
    }) {
        clock.clear_observed_stage_range();
        if !clock.initialized {
            if !clock.preview_domain_prepared {
                // Authored range lookup is cheap; infer from composed samples
                // only when the canonical evaluator can qualify playback.
                let domain = crate::cache::scene::payload::SceneTimelineDomain::from_stage(
                    &stage.stage,
                    false,
                )
                .ok();
                clock.prepare_domain_preview(domain);
            }
            stage_time.current = clock.current_time_code();
        }
        clock.playback_readiness = if projection.session_id() == Some(stage.session_id())
            && projection.readiness() == ProjectionReadiness::Failed
        {
            TimelinePlaybackReadiness::Unavailable
        } else {
            TimelinePlaybackReadiness::Preparing
        };
        return;
    }
    let has_animated_prims = !animated.0.is_empty();
    let observed = (
        stage.stage.start_time_code().to_bits(),
        stage.stage.end_time_code().to_bits(),
        stage.stage.time_codes_per_second().to_bits(),
        has_animated_prims,
        stage.authoring_generation().0,
    );
    let first_canonical_sample = !clock.initialized;
    if first_canonical_sample || clock.observed_stage_range() != Some(observed) {
        let was_initialized = clock.initialized;
        let was_playable = clock.duration_seconds().is_finite() && clock.duration_seconds() > 0.0;
        let previous_time_code = clock.current_time_code();
        let domain =
            crate::document::stages::metadata::inspect_stage_time_metadata(&stage.stage, true);
        match domain {
            Ok(metadata) => {
                let (start, end) = metadata
                    .range
                    .map_or((0.0, 0.0), |range| (range.start, range.end));
                clock.start_time_code = start;
                clock.end_time_code = end;
                clock.time_codes_per_second = metadata.time_codes_per_second;
                let duration = clock.duration_seconds();
                let playable = has_animated_prims && duration.is_finite() && duration > 0.0;
                clock.playback_readiness = if playable {
                    TimelinePlaybackReadiness::CanonicalReady
                } else {
                    TimelinePlaybackReadiness::NoPlayableAnimation
                };
                if !playable {
                    clock.end_time_code = start;
                    clock.seconds = 0.0;
                    clock.playing = false;
                } else if !clock.cached_handoff && (!was_initialized || !was_playable) {
                    clock.seconds = 0.0;
                    clock.playing = true;
                } else {
                    clock.seconds = if previous_time_code.is_finite() {
                        ((previous_time_code - start) / metadata.time_codes_per_second)
                            .clamp(0.0, duration)
                    } else {
                        0.0
                    };
                }
            }
            Err(error) => {
                log::warn!("USD playback domain unavailable: {error:#}");
                clock.playback_readiness = TimelinePlaybackReadiness::Unavailable;
                clock.start_time_code = 0.0;
                clock.end_time_code = 0.0;
                clock.time_codes_per_second = 24.0;
                clock.seconds = 0.0;
                clock.playing = false;
            }
        }
        clock.cached_handoff = false;
        clock.initialized = true;
        clock.set_observed_stage_range(observed);
    }

    if clock.playback_readiness != TimelinePlaybackReadiness::CanonicalReady {
        clock.playing = false;
    }
    if !first_canonical_sample {
        advance_looping_playback(&mut clock, time.delta_secs_f64());
    }
    stage_time.current = clock.current_time_code();
}

/// Synchronizes `StageTime` and resamples live animation on the same frame when
/// `ViewportBridgeSet::ApplyCommands` updates `UsdStageTime` (for example via a
/// paused or playing `ViewportCommand::Seek`) after `LiveStageSet::Animation`.
pub(crate) fn sync_stage_time_after_commands(world: &mut World) {
    if world
        .contains_resource::<crate::viewport::rendering::residency::activation_preview::WarmScenePreview>()
    {
        return;
    }
    let Some((stage_identity, session_id)) = world
        .get_non_send::<LiveStage>()
        .map(|stage| (stage.stage_identity(), stage.session_id()))
    else {
        return;
    };
    if world
        .get_resource::<ProgressiveProjectionState>()
        .is_some_and(|state| {
            state.session_id() != Some(session_id)
                || state.readiness() != ProjectionReadiness::Ready
        })
    {
        return;
    }
    let Some(desired_time_code) = world.get_resource::<UsdStageTime>().and_then(|clock| {
        (clock.initialized
            && clock.stage_identity() == Some(stage_identity)
            && clock.playback_readiness == TimelinePlaybackReadiness::CanonicalReady)
            .then(|| clock.current_time_code())
            .filter(|time_code| time_code.is_finite())
    }) else {
        return;
    };
    let needs_resample = world
        .get_resource::<StageTime>()
        .is_some_and(|stage_time| stage_time.current != desired_time_code);
    if !needs_resample {
        return;
    }
    if let Some(mut stage_time) = world.get_resource_mut::<StageTime>() {
        stage_time.current = desired_time_code;
    }
    usd_bevy::live::resample_animation_system(world);
}

pub(crate) fn advance_looping_playback(clock: &mut UsdStageTime, delta_seconds: f64) {
    if !clock.playing || !delta_seconds.is_finite() || delta_seconds < 0.0 {
        return;
    }

    let duration = clock.duration_seconds();
    if !duration.is_finite() || duration <= 0.0 {
        return;
    }

    let current = if clock.seconds.is_finite() {
        clock.seconds
    } else {
        0.0
    };
    clock.seconds = (current + delta_seconds).rem_euclid(duration);
}

/// Publishes authoritative timeline progress after the Ready snapshot.
///
/// The rendered animation remains entirely server-side. This event only keeps
/// the remote playhead and Play/Pause label synchronized without sending one
/// reliable DataChannel message per render frame.
pub(crate) fn publish_timeline_state(
    time: Res<Time>,
    clock: Res<UsdStageTime>,
    candidate: Option<Res<crate::viewport::stage::CandidateReadModel>>,
    input_lock: Option<Res<crate::viewport::stage::StageActivationInputLock>>,
    mut publication: Local<TimelinePublicationState>,
    mut outbox: ResMut<ViewportEventOutbox>,
) {
    // Never publish the previous Stage clock while a candidate owns the screen.
    // The preview clock is generation-local and exists only after all bindings
    // and mesh resources have been installed.
    let timeline = if let Some(candidate) = candidate.as_deref() {
        if let Some(clock) = candidate
            .cached_clock()
            .filter(|_| candidate.cached_playback_ready())
        {
            clock.read_model()
        } else {
            publication.elapsed_since_publish = 0.0;
            publication.last = None;
            return;
        }
    } else if input_lock.is_some() || !clock.initialized {
        publication.elapsed_since_publish = 0.0;
        publication.last = None;
        return;
    } else {
        clock.read_model()
    };

    publication.elapsed_since_publish += time.delta_secs_f64().max(0.0);
    let state_changed = publication.last.as_ref().is_none_or(|last| {
        last.playing != timeline.playing
            || last.playback_readiness != timeline.playback_readiness
            || last.start_time_code != timeline.start_time_code
            || last.end_time_code != timeline.end_time_code
            || last.time_codes_per_second != timeline.time_codes_per_second
    });
    let wrapped = publication
        .last
        .as_ref()
        .is_some_and(|last| timeline.playing && timeline.seconds < last.seconds);
    let periodic_update =
        timeline.playing && publication.elapsed_since_publish >= TIMELINE_EVENT_INTERVAL_SECONDS;
    if !state_changed && !wrapped && !periodic_update {
        return;
    }

    outbox.push(ViewportEventEnvelope::new(
        None,
        ViewportEvent::TimelineChanged {
            timeline: timeline.clone(),
        },
    ));
    publication.elapsed_since_publish = 0.0;
    publication.last = Some(timeline);
}
