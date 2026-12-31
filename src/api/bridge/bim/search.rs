use crate::api::CommandOrigin;
use bevy::prelude::*;
use viewport_protocol::{BimSearchQuery, BimSearchResult, ViewportEvent, ViewportEventEnvelope};

use super::super::helpers::reject_for_origin;
use super::super::state::{SceneSearchRequest, SceneSearchRequests};
use crate::api::ViewportEventOutbox;
use crate::api::query::SceneQueryService;
use crate::diagnostics::performance::RendererCounters;
use crate::semantic::viewport::SemanticSyncState;

pub(in crate::api::bridge) fn publish_result(
    request_id: String,
    origin: &CommandOrigin,
    result: Result<BimSearchResult, String>,
    outbox: &mut ViewportEventOutbox,
    counters: &mut Option<ResMut<RendererCounters>>,
) {
    match result {
        Ok(result) => outbox.push(ViewportEventEnvelope::new(
            Some(request_id),
            ViewportEvent::BimSearchResults { result },
        )),
        Err(error) => {
            if let Some(counters) = counters {
                counters.query_failures += 1;
            }
            reject_for_origin(outbox, origin, request_id, error);
        }
    }
}

pub(in crate::api::bridge) fn dispatch(
    request_id: String,
    origin: &CommandOrigin,
    query: BimSearchQuery,
    semantic: Option<&SemanticSyncState>,
    activation_generation: u64,
    scene_query: &SceneQueryService,
    search_requests: &mut SceneSearchRequests,
    outbox: &mut ViewportEventOutbox,
    counters: &mut Option<ResMut<RendererCounters>>,
) {
    if semantic.is_some_and(|state| state.activation_generation() != activation_generation) {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "BIM search semantic snapshot belongs to an inactive Project generation".to_owned(),
        );
        return;
    }
    let Some((snapshot, index)) =
        semantic.and_then(|state| Some((state.shared_snapshot()?, state.shared_bim_index()?)))
    else {
        let reason = if semantic.is_some_and(SemanticSyncState::is_initial_sync_pending) {
            "BIM search is pending initial semantic indexing; retry once BIM indexing completes"
        } else {
            "BIM search semantic snapshot is unavailable"
        };
        reject_for_origin(outbox, origin, request_id, reason.to_owned());
        return;
    };
    if scene_query.submit_bim_search(
        request_id.clone(),
        origin.clone(),
        query,
        snapshot,
        index,
        activation_generation,
    ) {
        search_requests.pending.clear();
        search_requests.pending.insert(
            request_id,
            SceneSearchRequest {
                origin: origin.clone(),
                query: "bim".to_owned(),
                offset: 0,
                submitted_at: std::time::Instant::now(),
            },
        );
        if let Some(counters) = counters {
            counters.query_requests += 1;
        }
    } else {
        if let Some(counters) = counters {
            counters.query_failures += 1;
        }
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "BIM search worker is unavailable".to_owned(),
        );
    }
}
