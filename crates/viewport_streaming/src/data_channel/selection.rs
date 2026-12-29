use log::warn;
use viewport_protocol::{
    MAX_SELECTION_CHUNKS, SceneAnchor, SelectionChunk, SelectionChunkKind, SelectionReadModel,
    ServerEvent, ServerEventEnvelope, ViewportEvent,
};

use super::constants::MAX_APPLICATION_MESSAGE_BYTES;
use super::dispatch::{encoded_size, next_server_envelope};
use super::events::queue_bounded_event;
use super::session::ApplicationSessionState;

/// Exact JSON overhead added when an omitted empty `added` vector becomes non-empty (`,"added":[]`).
const ADDED_FIELD_OVERHEAD_BYTES: usize = 11;
/// Exact JSON overhead added when an omitted empty `removed` vector becomes non-empty (`,"removed":[]`).
const REMOVED_FIELD_OVERHEAD_BYTES: usize = 13;

pub(super) fn queue_selection_changed(
    state: &mut ApplicationSessionState,
    request_id: Option<&str>,
    selection: SelectionReadModel,
) {
    let event = ServerEvent::Viewport(ViewportEvent::SelectionChanged {
        selection: selection.clone(),
    });
    if queue_bounded_event(state, request_id, event).is_ok() {
        return;
    }

    queue_chunked_selection_replace(state, request_id, None, selection);
}

pub(super) fn queue_selection_delta(
    state: &mut ApplicationSessionState,
    request_id: Option<&str>,
    revision: u64,
    added: Vec<SceneAnchor>,
    removed: Vec<SceneAnchor>,
    primary: Option<SceneAnchor>,
    count: u32,
) {
    let event = ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied {
        revision,
        added: added.clone(),
        removed: removed.clone(),
        primary: primary.clone(),
        count,
    });
    if queue_bounded_event(state, request_id, event).is_ok() {
        return;
    }

    // A full clear carries no surviving targets and fits in one compact
    // replacement chunk instead of streaming every removed path.
    if added.is_empty() && primary.is_none() && count == 0 {
        let clear_chunk = SelectionChunk {
            transfer_id: next_selection_transfer_id(state, Some(revision)),
            kind: SelectionChunkKind::Replace,
            revision: Some(revision),
            chunk_index: 0,
            chunk_count: 1,
            added: Vec::new(),
            removed: Vec::new(),
            primary: None,
            count: 0,
        };
        if queue_bounded_event(
            state,
            request_id,
            ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk: clear_chunk }),
        )
        .is_ok()
        {
            return;
        }
    }

    queue_chunked_selection(
        state,
        request_id,
        SelectionChunkKind::Delta,
        Some(revision),
        added,
        removed,
        primary,
        count,
    );
}

pub(super) fn queue_chunked_selection_replace(
    state: &mut ApplicationSessionState,
    request_id: Option<&str>,
    revision: Option<u64>,
    selection: SelectionReadModel,
) {
    let count = selection.targets.len() as u32;
    if selection.targets.is_empty() {
        let chunk = SelectionChunk {
            transfer_id: next_selection_transfer_id(state, revision),
            kind: SelectionChunkKind::Replace,
            revision,
            chunk_index: 0,
            chunk_count: 1,
            added: Vec::new(),
            removed: Vec::new(),
            primary: None,
            count: 0,
        };
        if let Err(encoded_bytes) = queue_bounded_event(
            state,
            request_id,
            ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }),
        ) {
            warn!(
                "[viewport-data-channel] dropping empty selection replacement chunk: encoded_bytes={encoded_bytes:?}, limit_bytes={MAX_APPLICATION_MESSAGE_BYTES}"
            );
        }
        return;
    }

    queue_chunked_selection(
        state,
        request_id,
        SelectionChunkKind::Replace,
        revision,
        selection.targets,
        Vec::new(),
        selection.primary,
        count,
    );
}

#[derive(Clone, Copy)]
enum DeltaSide {
    Added,
    Removed,
}

#[allow(clippy::too_many_arguments)]
fn queue_chunked_selection(
    state: &mut ApplicationSessionState,
    request_id: Option<&str>,
    kind: SelectionChunkKind,
    revision: Option<u64>,
    added: Vec<SceneAnchor>,
    removed: Vec<SceneAnchor>,
    primary: Option<SceneAnchor>,
    count: u32,
) {
    let transfer_id = next_selection_transfer_id(state, revision);
    let Some(base_first) = probe_chunk_size(
        state,
        request_id,
        SelectionChunk {
            transfer_id: transfer_id.clone(),
            kind,
            revision,
            chunk_index: MAX_SELECTION_CHUNKS - 1,
            chunk_count: MAX_SELECTION_CHUNKS,
            added: Vec::new(),
            removed: Vec::new(),
            primary: primary.clone(),
            count,
        },
    ) else {
        warn!("[viewport-data-channel] failed to size selection chunk header");
        return;
    };
    let Some(base_other) = probe_chunk_size(
        state,
        request_id,
        SelectionChunk {
            transfer_id: transfer_id.clone(),
            kind,
            revision,
            chunk_index: MAX_SELECTION_CHUNKS - 1,
            chunk_count: MAX_SELECTION_CHUNKS,
            added: Vec::new(),
            removed: Vec::new(),
            primary: None,
            count,
        },
    ) else {
        warn!("[viewport-data-channel] failed to size continuation selection chunk header");
        return;
    };

    if base_first > MAX_APPLICATION_MESSAGE_BYTES || base_other > MAX_APPLICATION_MESSAGE_BYTES {
        warn!(
            "[viewport-data-channel] dropping selection update because chunk metadata exceeds the application message limit: base_first={base_first}, base_other={base_other}, limit_bytes={MAX_APPLICATION_MESSAGE_BYTES}"
        );
        return;
    }

    let mut packed: Vec<(Vec<SceneAnchor>, Vec<SceneAnchor>)> = Vec::new();
    let mut cur_added: Vec<SceneAnchor> = Vec::new();
    let mut cur_removed: Vec<SceneAnchor> = Vec::new();
    let mut cur_bytes = base_first;

    let mut push_anchor = |side: DeltaSide, anchor: SceneAnchor| -> bool {
        let Ok(encoded_anchor) = serde_json::to_vec(&anchor) else {
            return false;
        };
        let item_bytes = encoded_anchor.len();
        loop {
            let side_empty = match side {
                DeltaSide::Added => cur_added.is_empty(),
                DeltaSide::Removed => cur_removed.is_empty(),
            };
            let delta = if side_empty {
                let overhead = match side {
                    DeltaSide::Added => ADDED_FIELD_OVERHEAD_BYTES,
                    DeltaSide::Removed => REMOVED_FIELD_OVERHEAD_BYTES,
                };
                overhead.saturating_add(item_bytes)
            } else {
                1usize.saturating_add(item_bytes)
            };

            if cur_bytes.saturating_add(delta) <= MAX_APPLICATION_MESSAGE_BYTES {
                cur_bytes = cur_bytes.saturating_add(delta);
                match side {
                    DeltaSide::Added => cur_added.push(anchor),
                    DeltaSide::Removed => cur_removed.push(anchor),
                }
                return true;
            }

            if cur_added.is_empty() && cur_removed.is_empty() {
                return false;
            }

            packed.push((
                std::mem::take(&mut cur_added),
                std::mem::take(&mut cur_removed),
            ));
            cur_bytes = base_other;
        }
    };

    for anchor in added {
        if !push_anchor(DeltaSide::Added, anchor) {
            warn!(
                "[viewport-data-channel] dropping selection update because a single added target exceeds the application message limit"
            );
            return;
        }
    }
    for anchor in removed {
        if !push_anchor(DeltaSide::Removed, anchor) {
            warn!(
                "[viewport-data-channel] dropping selection update because a single removed target exceeds the application message limit"
            );
            return;
        }
    }
    if !cur_added.is_empty() || !cur_removed.is_empty() || packed.is_empty() {
        packed.push((cur_added, cur_removed));
    }

    if packed.len() > MAX_SELECTION_CHUNKS as usize {
        warn!(
            "[viewport-data-channel] dropping selection update because chunk count {} exceeds limit {}",
            packed.len(),
            MAX_SELECTION_CHUNKS
        );
        return;
    }

    let chunk_count = packed.len() as u32;
    let starting_sequence = state.server_sequence;
    let mut envelopes = Vec::with_capacity(packed.len());
    for (chunk_index, (chunk_added, chunk_removed)) in packed.into_iter().enumerate() {
        let chunk = SelectionChunk {
            transfer_id: transfer_id.clone(),
            kind,
            revision,
            chunk_index: chunk_index as u32,
            chunk_count,
            added: chunk_added,
            removed: chunk_removed,
            primary: if chunk_index == 0 {
                primary.clone()
            } else {
                None
            },
            count,
        };
        if let Err(error) = chunk.validate() {
            state.server_sequence = starting_sequence;
            warn!(
                "[viewport-data-channel] dropping invalid selection chunk {chunk_index}/{chunk_count}: {error}"
            );
            return;
        }
        let envelope = next_server_envelope(
            state,
            request_id,
            ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk }),
        );
        if !encoded_size(&envelope).is_some_and(|size| size <= MAX_APPLICATION_MESSAGE_BYTES) {
            state.server_sequence = starting_sequence;
            warn!(
                "[viewport-data-channel] dropping selection chunk {chunk_index}/{chunk_count} because final envelope exceeded {MAX_APPLICATION_MESSAGE_BYTES} bytes"
            );
            return;
        }
        envelopes.push(envelope);
    }

    state.pending_server_events.extend(envelopes);
}

fn next_selection_transfer_id(state: &ApplicationSessionState, revision: Option<u64>) -> String {
    match revision {
        Some(revision) => format!("sel-r{revision}-s{}", state.server_sequence),
        None => format!("sel-s{}", state.server_sequence),
    }
}

fn probe_chunk_size(
    state: &ApplicationSessionState,
    request_id: Option<&str>,
    chunk: SelectionChunk,
) -> Option<usize> {
    let probe_sequence = state
        .server_sequence
        .saturating_add(u64::from(MAX_SELECTION_CHUNKS));
    let event = ServerEvent::Viewport(ViewportEvent::SelectionChunk { chunk });
    let envelope = match request_id {
        Some(request_id) => {
            let mut envelope = ServerEventEnvelope::for_request(
                state.session_id.clone(),
                probe_sequence,
                request_id,
                event,
            );
            envelope.causation_id = Some(request_id.to_owned());
            envelope
        }
        None => ServerEventEnvelope::new(state.session_id.clone(), probe_sequence, event),
    };
    encoded_size(&envelope)
}
