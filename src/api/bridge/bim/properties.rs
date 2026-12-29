use super::super::helpers::reject_for_origin;
use crate::api::CommandOrigin;
use std::path::Path;
use std::sync::Arc;

use usd_model::SemanticSnapshot;
use viewport_protocol::{
    BimPropertiesReadModel, BimPropertyProvenanceReadModel, BimPropertyProvenanceStatus,
    SceneAnchor, SelectionReadModel, ViewportEvent, ViewportEventEnvelope,
};

use crate::api::ViewportEventOutbox;
use crate::bim::{BimProvenanceService, BimQueryError};
use crate::semantic::viewport::{SemanticDiffState, SemanticSyncState};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedTargets};

struct PropertyReadInputs<'a> {
    selection: Option<&'a SelectedTargets>,
    semantic: Option<&'a SemanticSyncState>,
    semantic_diff: Option<&'a SemanticDiffState>,
    scene_index: Option<&'a SceneAnchorIndex>,
}

pub(in crate::api::bridge) fn dispatch(
    request_id: String,
    origin: &CommandOrigin,
    selection: Option<&SelectedTargets>,
    semantic: Option<&SemanticSyncState>,
    semantic_diff: Option<&SemanticDiffState>,
    scene_index: Option<&SceneAnchorIndex>,
    outbox: &mut ViewportEventOutbox,
) {
    dispatch_with_policy(
        request_id,
        origin,
        PropertyReadInputs {
            selection,
            semantic,
            semantic_diff,
            scene_index,
        },
        true,
        outbox,
    );
}

pub(in crate::api::bridge) fn dispatch_read_only(
    request_id: String,
    origin: &CommandOrigin,
    selection: Option<&SelectedTargets>,
    semantic: Option<&SemanticSyncState>,
    scene_index: Option<&SceneAnchorIndex>,
    outbox: &mut ViewportEventOutbox,
) {
    dispatch_with_policy(
        request_id,
        origin,
        PropertyReadInputs {
            selection,
            semantic,
            semantic_diff: None,
            scene_index,
        },
        false,
        outbox,
    );
}

fn dispatch_with_policy(
    request_id: String,
    origin: &CommandOrigin,
    inputs: PropertyReadInputs<'_>,
    allow_value_edit: bool,
    outbox: &mut ViewportEventOutbox,
) {
    let PropertyReadInputs {
        selection,
        semantic,
        semantic_diff,
        scene_index,
    } = inputs;
    let Some(selection) = selection else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "BIM selection state is unavailable".to_owned(),
        );
        return;
    };
    let Some(snapshot) = semantic.and_then(|state| state.snapshot()) else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "BIM semantic snapshot is unavailable".to_owned(),
        );
        return;
    };
    let Some(index) = semantic.and_then(SemanticSyncState::shared_bim_index) else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "BIM semantic index is unavailable".to_owned(),
        );
        return;
    };

    let selection_model = &selection.0;
    let diff = semantic_diff.and_then(|state| state.bim_property_diff(&selection_model.targets));
    let properties = match read_properties(
        snapshot,
        Arc::clone(&index),
        selection_model,
        selection.revision(),
        allow_value_edit,
    ) {
        Ok(properties) => properties,
        Err(_error)
            if diff.as_ref().is_some_and(|value| {
                value.status == viewport_protocol::BimPropertyDiffStatus::Deleted
            }) =>
        {
            BimPropertiesReadModel {
                targets: selection_model.targets.clone(),
                selection_revision: selection.revision(),
                groups: Vec::new(),
                parent_bim_entity: None,
            }
        }
        Err(BimQueryError::TargetNotFound(_))
            if scene_index.is_some_and(|scene_index| {
                !selection_model.targets.is_empty()
                    && selection_model
                        .targets
                        .iter()
                        .all(|target| scene_index.contains_logical_anchor(target))
            }) =>
        {
            let parent_bim_entity = (selection_model.targets.len() == 1)
                .then(|| {
                    crate::bim::BimReadService::with_index(snapshot, index)
                        .parent_bim_entity_hint(&selection_model.targets[0])
                })
                .flatten();
            BimPropertiesReadModel {
                targets: selection_model.targets.clone(),
                selection_revision: selection.revision(),
                groups: Vec::new(),
                parent_bim_entity,
            }
        }
        Err(error) => {
            reject_for_origin(outbox, origin, request_id, error.to_string());
            return;
        }
    };

    outbox.push(ViewportEventEnvelope::new(
        Some(request_id),
        ViewportEvent::BimPropertiesRead { properties, diff },
    ));
}

fn read_properties(
    snapshot: &SemanticSnapshot,
    index: Arc<crate::bim::BimReadIndex>,
    selection: &SelectionReadModel,
    selection_revision: u64,
    allow_value_edit: bool,
) -> Result<BimPropertiesReadModel, BimQueryError> {
    crate::bim::BimReadService::with_index(snapshot, index).read_properties(
        selection,
        selection_revision,
        crate::bim::BimReadPolicy { allow_value_edit },
    )
}

pub(in crate::api::bridge) fn submit_provenance(
    request_id: String,
    origin: &CommandOrigin,
    target: SceneAnchor,
    property: String,
    history_head: String,
    semantic: Option<&SemanticSyncState>,
    semantic_diff: Option<&SemanticDiffState>,
    stage_path: &Path,
    activation_generation: u64,
    service: &BimProvenanceService,
    outbox: &mut ViewportEventOutbox,
) {
    let Some(snapshot) = semantic.and_then(SemanticSyncState::snapshot) else {
        emit_unavailable(request_id, target, property, history_head, outbox);
        return;
    };
    let Some(diff) =
        semantic_diff.and_then(|state| state.bim_property_diff(std::slice::from_ref(&target)))
    else {
        emit_unavailable(request_id, target, property, history_head, outbox);
        return;
    };
    if diff.base_git_oid != history_head {
        emit_unavailable(request_id, target, property, history_head, outbox);
        return;
    }
    if !diff.properties.iter().any(|row| row.key == property) {
        emit_unavailable(request_id, target, property, history_head, outbox);
        return;
    }
    let Some(entity) = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path == target.prim_path)
    else {
        emit_unavailable(request_id, target, property, history_head, outbox);
        return;
    };

    if service.submit(
        request_id.clone(),
        origin.clone(),
        target.clone(),
        property.clone(),
        entity.key.clone(),
        usd_git::RevisionId::new(history_head),
        stage_path.to_owned(),
        activation_generation,
    ) {
        return;
    }
    reject_for_origin(
        outbox,
        origin,
        request_id,
        "BIM property provenance worker is unavailable".to_owned(),
    );
}

pub(in crate::api::bridge) fn emit_unavailable(
    request_id: String,
    target: SceneAnchor,
    property: String,
    history_head: String,
    outbox: &mut ViewportEventOutbox,
) {
    outbox.push(ViewportEventEnvelope::new(
        Some(request_id),
        ViewportEvent::BimPropertyProvenanceRead {
            provenance: BimPropertyProvenanceReadModel {
                target,
                property,
                history_head,
                status: BimPropertyProvenanceStatus::Unavailable,
                commit_id: None,
                commit_message: None,
                author_name: None,
                author_email: None,
                authored_at_seconds: None,
                old_value: None,
                new_value: None,
            },
        },
    ));
}
