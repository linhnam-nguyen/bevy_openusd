use std::collections::HashSet;

use crate::viewport::rendering::scene::hierarchy::selection::coverage_of_complete_members;
use viewport_protocol::{
    HierarchyGroupCoverage, HierarchyGroupSelectionIntent, HierarchyGroupSelectionMode,
    ViewportCommand,
};

use super::selection;
use crate::api::ViewportEventOutbox;
use crate::viewport::presentation::queues::CommandOrigin;
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};

/// Convert a revision-bound tree intent into the same atomic selection route
/// used by point and rectangle selection. Resolve membership only on the
/// current backend provider, never from client-supplied descendant anchors.
pub(super) fn resolve_group_command(
    intent: &HierarchyGroupSelectionIntent,
    provider: Option<&CurrentHierarchyProjection>,
    scene: &SceneAnchorIndex,
    selection: &SelectedTargets,
) -> Result<ViewportCommand, String> {
    let provider = provider.ok_or("Hierarchy provider unavailable")?;
    if provider.source() != intent.source || provider.revision() != intent.hierarchy_revision {
        return Err("Hierarchy group selection was superseded".to_owned());
    }
    let targets = provider
        .hierarchy_selection_members(&intent.node_id, scene, intent.mode)
        .map_err(|error| format!("Hierarchy group unavailable: {error:?}"))?;
    if (intent.frame && intent.additive)
        || (intent.mode == HierarchyGroupSelectionMode::Visible
            && (intent.frame || intent.additive))
    {
        return Err("Invalid hierarchy selection mode or framing operation".to_owned());
    }
    if selection.revision() != intent.selection_revision {
        return Err("Hierarchy group selection was superseded".to_owned());
    }
    if intent.mode == HierarchyGroupSelectionMode::Visible && targets.is_empty() {
        // Complete membership + known hidden state is a successful empty replacement.
        return Ok(ViewportCommand::ReplaceSelection {
            targets,
            primary: None,
        });
    }
    if intent.frame && selection.0.targets == targets {
        return Ok(ViewportCommand::ReplaceSelection {
            targets,
            primary: selection.0.primary.clone(),
        });
    }
    group_selection_operation(targets, &selection.0.targets, intent.additive)
}

fn group_selection_operation(
    mut targets: Vec<viewport_protocol::SceneAnchor>,
    current: &[viewport_protocol::SceneAnchor],
    additive: bool,
) -> Result<ViewportCommand, String> {
    targets.sort();
    targets.dedup();
    if targets.is_empty() || targets.len() > viewport_protocol::MAX_SELECTION_TARGETS {
        return Err("Hierarchy group membership is empty or exceeds capacity".to_owned());
    }
    let primary = targets.first().cloned();
    if !additive {
        return Ok(ViewportCommand::ReplaceSelection { targets, primary });
    }
    let selected = current.iter().collect::<HashSet<_>>();
    if coverage_of_complete_members(&targets, &selected) == HierarchyGroupCoverage::Full {
        Ok(ViewportCommand::RemoveSelectionTargets { targets })
    } else {
        // Check the final union, not just the group size. Reject before dispatch
        // so an oversized additive gesture cannot partially mutate selection.
        check_group_union_capacity(current, &targets)?;
        Ok(ViewportCommand::AddSelectionTargets { targets, primary })
    }
}

fn check_group_union_capacity(
    current: &[viewport_protocol::SceneAnchor],
    group: &[viewport_protocol::SceneAnchor],
) -> Result<(), String> {
    let count = current
        .iter()
        .chain(group)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if count > viewport_protocol::MAX_SELECTION_TARGETS {
        return Err("Hierarchy group selection exceeds capacity".to_owned());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/api/bridge/tests/selection/group_capacity_tests.rs"]
mod group_capacity_tests;

pub(super) enum SelectionDispatchOutcome {
    Handled { accepted: bool },
    Unhandled(ViewportCommand, String),
}

pub(super) fn apply_selection_command(
    command: ViewportCommand,
    request_id: String,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    selected_prim: &mut SelectedPrim,
    selected_targets: &mut SelectedTargets,
    scene_index: &SceneAnchorIndex,
) -> SelectionDispatchOutcome {
    match command {
        ViewportCommand::SelectTarget { target } => SelectionDispatchOutcome::Handled {
            accepted: selection::select_target(
                request_id,
                origin,
                target,
                outbox,
                selected_prim,
                selected_targets,
                scene_index,
            ),
        },
        ViewportCommand::ReplaceSelection { targets, primary } => {
            SelectionDispatchOutcome::Handled {
                accepted: selection::replace_selection(
                    request_id,
                    origin,
                    targets,
                    primary,
                    outbox,
                    selected_prim,
                    selected_targets,
                    scene_index,
                ),
            }
        }
        ViewportCommand::AddSelectionTarget {
            target,
            make_primary,
        } => SelectionDispatchOutcome::Handled {
            accepted: selection::add_selection_target(
                request_id,
                origin,
                target,
                make_primary,
                outbox,
                selected_prim,
                selected_targets,
                scene_index,
            ),
        },
        ViewportCommand::AddSelectionTargets { targets, primary } => {
            SelectionDispatchOutcome::Handled {
                accepted: selection::add_selection_targets(
                    request_id,
                    origin,
                    targets,
                    primary,
                    outbox,
                    selected_prim,
                    selected_targets,
                    scene_index,
                ),
            }
        }
        ViewportCommand::RemoveSelectionTarget { target } => SelectionDispatchOutcome::Handled {
            accepted: selection::remove_selection_target(
                request_id,
                origin,
                target,
                outbox,
                selected_prim,
                selected_targets,
                scene_index,
            ),
        },
        ViewportCommand::RemoveSelectionTargets { targets } => SelectionDispatchOutcome::Handled {
            accepted: selection::remove_selection_targets(
                request_id,
                origin,
                targets,
                outbox,
                selected_prim,
                selected_targets,
                scene_index,
            ),
        },
        ViewportCommand::ClearSelection => SelectionDispatchOutcome::Handled {
            accepted: selection::clear_selection(
                request_id,
                origin,
                outbox,
                selected_prim,
                selected_targets,
            ),
        },
        command => SelectionDispatchOutcome::Unhandled(command, request_id),
    }
}
