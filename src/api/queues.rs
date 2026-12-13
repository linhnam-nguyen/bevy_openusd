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
}

impl ViewportTreeCommand {
    pub(crate) fn request_id(&self) -> &RequestId {
        match self {
            Self::Focus { request_id, .. }
            | Self::SetSubtreeVisibility { request_id, .. }
            | Self::SetHierarchyNodeVisibility { request_id, .. } => request_id,
        }
    }
}

/// Carries the originating authority and stage through every deferred retry.
pub(crate) struct ViewportTreeWork {
    pub(crate) command: ViewportTreeCommand,
    pub(crate) origin: CommandOrigin,
    pub(crate) stage_generation: Option<u64>,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportTreeCommandInbox {
    pending: VecDeque<ViewportTreeWork>,
    pending_focus: Option<ViewportTreeWork>,
    next_focus_generation: u64,
}

impl ViewportTreeCommandInbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.pending_focus.is_none()
    }

    pub(crate) fn push_qualified(
        &mut self,
        mut work: ViewportTreeWork,
    ) -> Option<ViewportTreeWork> {
        if let ViewportTreeCommand::Focus { generation, .. } = &mut work.command {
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
        let stale = self.pending_focus.as_ref().is_some_and(|command| {
            let ViewportTreeCommand::Focus {
                selection_revision: expected_selection,
                scene_revision: expected_scene,
                ..
            } = &command.command
            else {
                return false;
            };
            *expected_selection != selection_revision || *expected_scene != scene_revision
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
