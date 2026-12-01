use bevy::prelude::*;

mod proxy;
pub(crate) use proxy::{
    CoarseSelectionProxyState, draw_coarse_selection_proxy, sync_coarse_selection_proxy,
};

/// Renderer policy for presenting a logical selection.
///
/// A coarse limit is opt-in. The grouped mask accepts large selections by default.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionPresentationPolicy {
    pub(crate) coarse: bool,
    pub(crate) automatic_renderable_limit: Option<usize>,
}

impl Default for SelectionPresentationPolicy {
    fn default() -> Self {
        Self {
            coarse: false,
            automatic_renderable_limit: None,
        }
    }
}

impl SelectionPresentationPolicy {
    pub(crate) fn uses_coarse(&self, renderable_count: usize) -> bool {
        self.coarse
            || self
                .automatic_renderable_limit
                .is_some_and(|limit| renderable_count >= limit)
    }
}

/// Renderer-owned marker for a coarse logical-selection presentation.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CoarseSelectionPresentation;
