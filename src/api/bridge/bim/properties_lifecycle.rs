use std::mem;

use bevy::prelude::*;
use viewport_protocol::{ViewportEvent, ViewportEventEnvelope};

use super::properties;
use crate::api::{CommandOrigin, ViewportEventOutbox};
use crate::bim::BimClassificationFieldCatalogueState;
use crate::semantic::viewport::{SemanticDiffState, SemanticSyncState};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedTargets};
use crate::viewport::stage::{CandidateReadModel, StageInfo};

/// One property request retained until the current generation is readable.
/// The latest request replaces an older one because the frontend read model is
/// request-scoped and only the newest readiness result is authoritative.
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::api::bridge) struct PendingBimProperties {
    request: Option<(String, CommandOrigin)>,
    generation: u64,
}

impl PendingBimProperties {
    pub(in crate::api::bridge) fn replace(
        &mut self,
        request_id: String,
        origin: CommandOrigin,
        generation: u64,
    ) {
        self.request = Some((request_id, origin));
        self.generation = generation;
    }

    pub(in crate::api::bridge) fn take_for(
        &mut self,
        generation: u64,
    ) -> Option<(String, CommandOrigin)> {
        if self.generation != generation {
            return None;
        }
        self.request.take()
    }

    pub(in crate::api::bridge) fn discard_stale(&mut self, generation: u64) {
        if self.generation < generation {
            self.request = None;
        }
    }
}

/// Classification field catalogue requests retained until the active stage
/// publishes an authoritative catalogue for the current activation generation.
/// At most one latest request is kept per command origin session.
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::api::bridge) struct PendingBimCatalogueRequests {
    requests: Vec<(String, CommandOrigin)>,
    generation: u64,
}

impl PendingBimCatalogueRequests {
    pub(in crate::api::bridge) fn replace(
        &mut self,
        request_id: String,
        origin: CommandOrigin,
        generation: u64,
    ) {
        if self.generation != generation {
            self.requests.clear();
            self.generation = generation;
        }
        self.requests
            .retain(|(_, existing)| existing.session() != origin.session());
        self.requests.push((request_id, origin));
    }

    pub(in crate::api::bridge) fn take_for(
        &mut self,
        generation: u64,
    ) -> Vec<(String, CommandOrigin)> {
        if self.generation != generation {
            return Vec::new();
        }
        mem::take(&mut self.requests)
    }

    pub(in crate::api::bridge) fn discard_stale(&mut self, generation: u64) {
        if self.generation < generation {
            self.requests.clear();
        }
    }

    pub(in crate::api::bridge) fn clear(&mut self) {
        self.requests.clear();
    }
}

/// Returns `true` when live USD authoring, undo, or redo changes have not yet
/// been absorbed into `SemanticSyncState`.
pub(in crate::api::bridge) fn semantic_snapshot_is_stale(
    stage: Option<&usd_bevy::LiveStage>,
    pending_changes: Option<&usd_bevy::PendingStageChanges>,
    semantic: Option<&SemanticSyncState>,
) -> bool {
    let semantic_revision = semantic.and_then(SemanticSyncState::revision);
    if stage.is_some_and(usd_bevy::LiveStage::has_changes) {
        return true;
    }
    if pending_changes
        .and_then(usd_bevy::PendingStageChanges::batch)
        .is_some_and(|batch| semantic_revision.is_none_or(|rev| batch.revision > rev))
    {
        return true;
    }
    stage.is_some_and(|live| {
        let current = live.current_revision();
        current.0 > 0 && semantic_revision.is_none_or(|rev| current > rev)
    })
}

#[allow(clippy::too_many_arguments)]
pub(in crate::api::bridge) fn replay_pending_bim_properties(
    mut pending: ResMut<PendingBimProperties>,
    stage_info: Res<crate::viewport::stage::StageInfo>,
    selection: Option<Res<SelectedTargets>>,
    semantic: Option<Res<SemanticSyncState>>,
    semantic_diff: Option<Res<SemanticDiffState>>,
    stage: Option<NonSend<usd_bevy::LiveStage>>,
    pending_changes: Option<Res<usd_bevy::PendingStageChanges>>,
    scene_index: Option<Res<SceneAnchorIndex>>,
    candidate: Option<Res<crate::viewport::stage::CandidateReadModel>>,
    mut outbox: ResMut<ViewportEventOutbox>,
) {
    if candidate.is_some() {
        return;
    }
    pending.discard_stale(stage_info.activation_generation);
    let Some(selection) = selection else {
        return;
    };
    let Some(semantic) = semantic else {
        return;
    };
    if selection.0.targets.is_empty()
        || semantic.snapshot().is_none()
        || semantic.shared_bim_index().is_none()
        || semantic_snapshot_is_stale(
            stage.as_deref(),
            pending_changes.as_deref(),
            Some(semantic.as_ref()),
        )
    {
        return;
    }
    let Some((request_id, origin)) = pending.take_for(stage_info.activation_generation) else {
        return;
    };
    properties::dispatch(
        request_id,
        &origin,
        Some(&selection),
        Some(&semantic),
        semantic_diff.as_deref(),
        scene_index.as_deref(),
        &mut outbox,
    );
}

pub(in crate::api::bridge) fn replay_pending_bim_catalogue(
    mut pending: ResMut<PendingBimCatalogueRequests>,
    stage_info: Res<StageInfo>,
    catalogue: Option<Res<BimClassificationFieldCatalogueState>>,
    candidate: Option<Res<CandidateReadModel>>,
    mut outbox: ResMut<ViewportEventOutbox>,
) {
    if candidate.is_some() {
        return;
    }
    pending.discard_stale(stage_info.activation_generation);
    let Some(catalogue) = catalogue.filter(|state| state.is_ready()) else {
        return;
    };
    for (request_id, origin) in pending.take_for(stage_info.activation_generation) {
        outbox.push(
            ViewportEventEnvelope::new(
                Some(request_id),
                ViewportEvent::BimClassificationFieldCatalogueChanged {
                    catalogue: catalogue.current().clone(),
                },
            )
            .for_session_only(origin.session()),
        );
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/api/bridge/bim/properties_lifecycle_test_support.rs"]
mod test_support;
