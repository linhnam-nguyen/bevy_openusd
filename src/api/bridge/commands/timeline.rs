use crate::viewport::presentation::queues::CommandOrigin;
use viewport_protocol::{TimelinePlaybackReadiness, ViewportEvent, ViewportEventEnvelope};

use crate::animation::UsdStageTime;
use crate::api::ViewportEventOutbox;

pub(super) fn set_playback(
    request_id: String,
    origin: &CommandOrigin,
    playing: bool,
    outbox: &mut ViewportEventOutbox,
    clock: &mut UsdStageTime,
) {
    if !matches!(
        clock.playback_readiness,
        TimelinePlaybackReadiness::CanonicalReady | TimelinePlaybackReadiness::CachedReady
    ) {
        super::super::helpers::reject_for_origin(
            outbox,
            origin,
            request_id,
            "playback requires a ready evaluator".to_owned(),
        );
        return;
    }
    clock.playing = playing;
    emit_timeline_changed(request_id, outbox, clock);
}

pub(super) fn seek(
    request_id: String,
    origin: &CommandOrigin,
    seconds: f64,
    outbox: &mut ViewportEventOutbox,
    clock: &mut UsdStageTime,
) {
    let duration = clock.duration_seconds();
    if !matches!(
        clock.playback_readiness,
        TimelinePlaybackReadiness::CanonicalReady | TimelinePlaybackReadiness::CachedReady
    ) || !seconds.is_finite()
        || !duration.is_finite()
        || duration <= 0.0
    {
        super::super::helpers::reject_for_origin(
            outbox,
            origin,
            request_id,
            "seek requires a finite time and a ready playback evaluator".to_owned(),
        );
        return;
    }
    clock.seconds = seconds.clamp(0.0, duration);
    emit_timeline_changed(request_id, outbox, clock);
}

fn emit_timeline_changed(
    request_id: String,
    outbox: &mut ViewportEventOutbox,
    clock: &UsdStageTime,
) {
    outbox.push(ViewportEventEnvelope::new(
        Some(request_id),
        ViewportEvent::TimelineChanged {
            timeline: clock.read_model(),
        },
    ));
}
