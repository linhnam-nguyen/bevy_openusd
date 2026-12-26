use viewport_protocol::{SceneAnchor, SelectionReadModel};

use super::super::helpers::{emit_selection_delta, reject_for_origin};
use crate::api::ViewportEventOutbox;
use crate::viewport::presentation::queues::CommandOrigin;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};

fn stale_point_target(index: &SceneAnchorIndex, anchor: &SceneAnchor) -> bool {
    anchor
        .instance_context
        .as_deref()
        .is_some_and(|key| key.starts_with("point:"))
        && !index.is_point_target(anchor)
}

pub(crate) fn select_target(
    request_id: String,
    origin: &CommandOrigin,
    target: Option<SceneAnchor>,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> bool {
    match target {
        None => {
            selected_prim.0 = None;
            selection
                .clear()
                .expect("empty selection must satisfy the protocol invariant");
        }
        Some(anchor) => {
            if let Err(error) = anchor.validate() {
                reject_for_origin(outbox, origin, request_id, error.to_string());
                return false;
            }
            if stale_point_target(scene_index, &anchor) {
                reject_for_origin(
                    outbox,
                    origin,
                    request_id,
                    "Point instance is no longer in the active scene".to_owned(),
                );
                return false;
            }
            selected_prim.0 = scene_index.resolve(&anchor);
            selection
                .replace(SelectionReadModel::from_legacy_target(Some(anchor)))
                .expect("validated selection must satisfy the protocol invariant");
        }
    }
    emit_selection_delta(request_id, selection, outbox);
    true
}

pub(crate) fn replace_selection(
    request_id: String,
    origin: &CommandOrigin,
    targets: Vec<SceneAnchor>,
    primary: Option<SceneAnchor>,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> bool {
    let mut next_selection = SelectionReadModel { targets, primary };
    if let Err(error) = next_selection.canonicalize() {
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return false;
    }
    if next_selection
        .targets
        .iter()
        .any(|target| stale_point_target(scene_index, target))
    {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Point instance is no longer in the active scene".to_owned(),
        );
        return false;
    }

    selected_prim.0 = next_selection
        .primary
        .as_ref()
        .and_then(|target| scene_index.resolve(target));
    selection
        .replace(next_selection)
        .expect("validated selection must satisfy the protocol invariant");
    emit_selection_delta(request_id, selection, outbox);
    true
}

pub(crate) fn add_selection_target(
    request_id: String,
    origin: &CommandOrigin,
    target: SceneAnchor,
    make_primary: bool,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> bool {
    add_selection_targets(
        request_id,
        origin,
        vec![target.clone()],
        make_primary.then_some(target),
        outbox,
        selected_prim,
        selection,
        scene_index,
    )
}

pub(crate) fn add_selection_targets(
    request_id: String,
    origin: &CommandOrigin,
    targets: Vec<SceneAnchor>,
    primary: Option<SceneAnchor>,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> bool {
    for target in &targets {
        if let Err(error) = target.validate() {
            reject_for_origin(outbox, origin, request_id, error.to_string());
            return false;
        }
        if stale_point_target(scene_index, target) {
            reject_for_origin(
                outbox,
                origin,
                request_id,
                "Point instance is no longer in the active scene".to_owned(),
            );
            return false;
        }
    }
    if let Err(error) = selection.add_many(targets, primary) {
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return false;
    }
    selected_prim.0 = selection
        .0
        .primary
        .as_ref()
        .and_then(|primary| scene_index.resolve(primary));
    emit_selection_delta(request_id, selection, outbox);
    true
}

pub(crate) fn remove_selection_target(
    request_id: String,
    origin: &CommandOrigin,
    target: SceneAnchor,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> bool {
    remove_selection_targets(
        request_id,
        origin,
        vec![target],
        outbox,
        selected_prim,
        selection,
        scene_index,
    )
}

pub(crate) fn remove_selection_targets(
    request_id: String,
    origin: &CommandOrigin,
    targets: Vec<SceneAnchor>,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
    _scene_index: &SceneAnchorIndex,
) -> bool {
    if let Err(error) = selection.remove_many(targets) {
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return false;
    }
    selected_prim.0 = selection
        .0
        .primary
        .as_ref()
        .and_then(|primary| _scene_index.resolve(primary));
    emit_selection_delta(request_id, selection, outbox);
    true
}

pub(crate) fn clear_selection(
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selection: &mut SelectedTargets,
) -> bool {
    if let Err(error) = selection.clear() {
        reject_for_origin(outbox, origin, request_id, error.to_string());
        return false;
    }
    selected_prim.0 = None;
    emit_selection_delta(request_id, selection, outbox);
    true
}
