use std::collections::VecDeque;

use bevy::prelude::Resource;
use viewport_protocol::{FocusMode, HierarchyNodeId, HierarchySource, RequestId, SceneAnchor};

pub(crate) use crate::viewport::presentation::{ViewportCommandInbox, ViewportEventOutbox};

pub(crate) use crate::viewport::presentation::queues::{CommandOrigin, ViewportCommandWork};

/// Tree-specific commands are applied after the scene-anchor index refreshes.
pub(crate) enum ViewportTreeCommand {
    Focus {
        request_id: RequestId,
        target: SceneAnchor,
        mode: FocusMode,
        selection_revision: u64,
        scene_revision: u64,
        generation: u64,
    },
    FocusGroup {
        request_id: RequestId,
        target: SceneAnchor,
        intent: viewport_protocol::HierarchyGroupSelectionIntent,
        scene_revision: u64,
        generation: u64,
    },
    SetSubtreeVisibility {
        request_id: RequestId,
        target: SceneAnchor,
        visible: bool,
    },
    SetHierarchyNodeVisibility {
        request_id: RequestId,
        source: HierarchySource,
        node_id: HierarchyNodeId,
        visible: bool,
    },
    ScopedVisibility {
        request_id: RequestId,
        mode: crate::viewport::navigation::interaction::VisibilityAction,
        targets: Vec<SceneAnchor>,
        selection_revision: u64,
        scene_revision: u64,
        stage_generation: u64,
        source_session: Option<viewport_protocol::SessionId>,
        stream_generation: u64,
        gesture_revision: u64,
    },
}

impl ViewportTreeCommand {
    pub(crate) fn request_id(&self) -> &RequestId {
        match self {
            Self::Focus { request_id, .. }
            | Self::FocusGroup { request_id, .. }
            | Self::SetSubtreeVisibility { request_id, .. }
            | Self::SetHierarchyNodeVisibility { request_id, .. }
            | Self::ScopedVisibility { request_id, .. } => request_id,
        }
    }
}

/// Carries the originating authority and stage through every deferred retry.
pub(crate) struct ViewportTreeWork {
    pub(crate) command: ViewportTreeCommand,
    pub(crate) origin: CommandOrigin,
    pub(crate) stage_generation: Option<u64>,
}

/// A short-lived receipt for the first click of a browser double click.
/// It is issued only after the actual group replacement succeeds.
struct GroupClickReceipt {
    origin: CommandOrigin,
    intent: viewport_protocol::HierarchyGroupSelectionIntent,
    stage_generation: u64,
    scene_revision: u64,
    confirmed_revision: u64,
    recorded: std::time::Instant,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportTreeCommandInbox {
    pending: VecDeque<ViewportTreeWork>,
    pending_focus: Option<ViewportTreeWork>,
    next_focus_generation: u64,
    group_click: Option<GroupClickReceipt>,
}

impl ViewportTreeCommandInbox {
    pub(crate) fn remember_group_click(
        &mut self,
        origin: CommandOrigin,
        intent: viewport_protocol::HierarchyGroupSelectionIntent,
        stage_generation: u64,
        scene_revision: u64,
        confirmed_revision: u64,
    ) {
        self.group_click = Some(GroupClickReceipt {
            origin,
            intent,
            stage_generation,
            scene_revision,
            confirmed_revision,
            recorded: std::time::Instant::now(),
        });
    }

    pub(crate) fn consume_group_click(
        &mut self,
        origin: &CommandOrigin,
        intent: &viewport_protocol::HierarchyGroupSelectionIntent,
        stage_generation: u64,
        scene_revision: u64,
        selection_revision: u64,
    ) -> bool {
        let matched = self.group_click.as_ref().is_some_and(|receipt| {
            intent.frame
                && !intent.additive
                && !receipt.intent.frame
                && !receipt.intent.additive
                && &receipt.origin == origin
                && receipt.intent.source == intent.source
                && receipt.intent.mode == intent.mode
                && receipt.intent.node_id == intent.node_id
                && receipt.intent.hierarchy_revision == intent.hierarchy_revision
                && receipt.intent.selection_revision == intent.selection_revision
                && receipt.stage_generation == stage_generation
                && receipt.scene_revision == scene_revision
                && receipt.confirmed_revision == selection_revision
                && intent.selection_revision.checked_add(1) == Some(selection_revision)
                && receipt.recorded.elapsed() <= std::time::Duration::from_secs(2)
        });
        if matched {
            self.group_click = None;
        }
        matched
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.pending_focus.is_none()
    }

    pub(crate) fn push_qualified(
        &mut self,
        mut work: ViewportTreeWork,
    ) -> Option<ViewportTreeWork> {
        if let ViewportTreeCommand::Focus { generation, .. }
        | ViewportTreeCommand::FocusGroup { generation, .. } = &mut work.command
        {
            self.next_focus_generation = self.next_focus_generation.saturating_add(1);
            *generation = self.next_focus_generation;
            let different_origin = self
                .pending_focus
                .as_ref()
                .is_some_and(|prior| prior.origin != work.origin);
            let prior = self.pending_focus.replace(work);
            if different_origin { prior } else { None }
        } else {
            self.pending.push_back(work);
            None
        }
    }

    pub(crate) fn defer_focus(&mut self, work: ViewportTreeWork) {
        debug_assert!(matches!(work.command, ViewportTreeCommand::Focus { .. }));
        debug_assert!(
            self.pending_focus.is_none(),
            "retry cannot displace newer focus"
        );
        if self.pending_focus.is_none() {
            self.pending_focus = Some(work);
        }
    }

    pub(crate) fn pop_qualified(&mut self) -> Option<ViewportTreeWork> {
        self.pending
            .pop_front()
            .or_else(|| self.pending_focus.take())
    }

    /// Drops focus work captured against an older selection or scene.
    pub(crate) fn cancel_focus_if_stale(
        &mut self,
        selection_revision: u64,
        scene_revision: u64,
    ) -> Option<ViewportTreeWork> {
        let stale = self
            .pending_focus
            .as_ref()
            .is_some_and(|command| match &command.command {
                ViewportTreeCommand::Focus {
                    selection_revision: expected_selection,
                    scene_revision: expected_scene,
                    ..
                } => *expected_selection != selection_revision || *expected_scene != scene_revision,
                ViewportTreeCommand::FocusGroup {
                    intent,
                    scene_revision: expected_scene,
                    ..
                } => {
                    intent.selection_revision != selection_revision
                        || *expected_scene != scene_revision
                }
                _ => false,
            });
        if stale {
            self.pending_focus.take()
        } else {
            None
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/api/queues_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/viewport/api/queues_test_support.rs"]
mod test_support;
