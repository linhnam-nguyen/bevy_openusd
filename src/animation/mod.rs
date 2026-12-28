//! Animation playback state and systems.

mod state;
mod systems;

use bevy::app::{App, Update};
use bevy::ecs::schedule::IntoScheduleConfigs;
use usd_bevy::LiveStageSet;

use crate::api::ViewportBridgeSet;

pub(crate) use state::UsdStageTime;
pub(crate) use systems::advance_looping_playback;

pub(crate) fn configure(app: &mut App) {
    app.add_systems(
        Update,
        (
            systems::tick_stage_time
                .after(LiveStageSet::Reconcile)
                .before(LiveStageSet::Animation)
                .before(ViewportBridgeSet::PublishStageLoadState),
            systems::sync_stage_time_after_commands
                .after(ViewportBridgeSet::ApplyCommands)
                .before(ViewportBridgeSet::PublishStageLoadState),
            crate::viewport::rendering::residency::activation_preview::WarmScenePreview::update_cached_playback
                .after(ViewportBridgeSet::ApplyCommands)
                .before(ViewportBridgeSet::PublishStageLoadState),
            systems::publish_timeline_state
                .after(ViewportBridgeSet::PublishStageLoadState)
                .before(ViewportBridgeSet::ReduceEvents),
        ),
    );
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/animation/tests.rs"]
pub(crate) mod tests;
