//! Hover-only navigation over one qualified logical selection chain.
//!
//! The raw GeometricHit remains with the pick owner. This cache contains only
//! the occurrence identity and logical focus; it never edits selection.

use std::sync::Arc;
use viewport_protocol::{HierarchyNodeId, HierarchySource, SceneAnchor, SessionId};

use crate::viewport::rendering::scene::hierarchy::selection::{
    HierarchyFocusTarget, SelectableChain, SelectionChainError,
};
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FocusScope {
    pub(super) session: Option<SessionId>,
    pub(super) stage_generation: u64,
    pub(super) scene_revision: u64,
    pub(super) stream_generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FocusKey {
    scope: FocusScope,
    source: HierarchySource,
    provider_revision: u64,
    raw_anchor: SceneAnchor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FocusDirection {
    Parent,
    Child,
}

#[derive(Clone, Debug, Default)]
pub(super) struct HierarchyHoverFocus {
    key: Option<FocusKey>,
    chain: Option<Result<SelectableChain, SelectionChainError>>,
    level: usize,
    group: Option<(
        HierarchyNodeId,
        Result<Arc<[SceneAnchor]>, SelectionChainError>,
    )>,
}

impl HierarchyHoverFocus {
    pub(super) fn clear(&mut self) {
        self.key = None;
        self.chain = None;
        self.level = 0;
        self.group = None;
    }

    /// Preserve promotion while moving across the same physical occurrence.
    /// A changed provider, scene, stage, stream, controller or raw occurrence
    /// retires the old chain. Unavailable picks must pass None.
    pub(super) fn synchronize_point(
        &mut self,
        scope: &FocusScope,
        raw: Option<&SceneAnchor>,
        provider: &CurrentHierarchyProjection,
        point_occurrence: bool,
    ) -> Result<Option<&SceneAnchor>, SelectionChainError> {
        self.synchronize_qualified_point(scope, raw, provider, point_occurrence, None)
    }

    pub(super) fn synchronize_qualified_point(
        &mut self,
        scope: &FocusScope,
        raw: Option<&SceneAnchor>,
        provider: &CurrentHierarchyProjection,
        point_occurrence: bool,
        scene: Option<&SceneAnchorIndex>,
    ) -> Result<Option<&SceneAnchor>, SelectionChainError> {
        let Some(raw) = raw else {
            self.clear();
            return Ok(None);
        };
        if !self.matches(scope, raw, provider) {
            let resolved = match scene {
                Some(scene) => provider.selectable_ancestor_chain_for_occurrence(raw, scene),
                None => provider.selectable_ancestor_chain(raw),
            };
            let chain = resolved.or_else(|error| {
                if point_occurrence && error == SelectionChainError::MissingAnchor {
                    let mut instancer = raw.clone();
                    instancer.instance_context = None;
                    // The point index proves this is a physical row of the
                    // instancer. Only use ancestors proved by the active provider.
                    match provider.selectable_ancestor_chain(&instancer) {
                        Ok(mut chain) => {
                            chain
                                .targets
                                .insert(0, HierarchyFocusTarget::Physical(raw.clone()));
                            Ok(chain)
                        }
                        Err(SelectionChainError::MissingAnchor) => Ok(SelectableChain {
                            targets: vec![HierarchyFocusTarget::Physical(raw.clone())],
                        }),
                        Err(error) => Err(error),
                    }
                } else {
                    Err(error)
                }
            });
            self.chain = Some(chain);
            self.key = Some(FocusKey {
                scope: scope.clone(),
                source: provider.source(),
                provider_revision: provider.revision(),
                raw_anchor: raw.clone(),
            });
            self.level = 0;
            self.group = None;
        }
        self.current()
    }

    /// Admit only an edge targeting the current qualified hover. A stale Tab
    /// must not promote a newly observed object in the same update.
    pub(super) fn step_point(
        &mut self,
        scope: &FocusScope,
        raw: Option<&SceneAnchor>,
        provider: &CurrentHierarchyProjection,
        direction: FocusDirection,
        point_occurrence: bool,
    ) -> Result<Option<&SceneAnchor>, SelectionChainError> {
        self.step_qualified_point(scope, raw, provider, direction, point_occurrence, None)
    }

    pub(super) fn step_qualified_point(
        &mut self,
        scope: &FocusScope,
        raw: Option<&SceneAnchor>,
        provider: &CurrentHierarchyProjection,
        direction: FocusDirection,
        point_occurrence: bool,
        scene: Option<&SceneAnchorIndex>,
    ) -> Result<Option<&SceneAnchor>, SelectionChainError> {
        if !raw.is_some_and(|raw| self.matches(scope, raw, provider)) {
            return self.synchronize_qualified_point(scope, raw, provider, point_occurrence, scene);
        }
        if let Some(Ok(chain)) = self.chain.as_ref() {
            let next_level = match direction {
                FocusDirection::Parent => self
                    .level
                    .saturating_add(1)
                    .min(chain.targets.len().saturating_sub(1)),
                FocusDirection::Child => self.level.saturating_sub(1),
            };
            if next_level != self.level {
                self.level = next_level;
                self.group = None;
            }
        }
        self.current()
    }

    pub(super) fn matches(
        &self,
        scope: &FocusScope,
        raw: &SceneAnchor,
        provider: &CurrentHierarchyProjection,
    ) -> bool {
        self.key.as_ref().is_some_and(|key| {
            &key.raw_anchor == raw
                && &key.scope == scope
                && key.source == provider.source()
                && key.provider_revision == provider.revision()
        })
    }

    fn current(&self) -> Result<Option<&SceneAnchor>, SelectionChainError> {
        match self.chain.as_ref() {
            Some(Ok(chain)) => Ok(match chain.targets.get(self.level) {
                Some(HierarchyFocusTarget::Physical(anchor)) => Some(anchor),
                _ => None,
            }),
            Some(Err(error)) => Err(*error),
            None => Ok(None),
        }
    }

    pub(super) fn group_id(&self) -> Option<&HierarchyNodeId> {
        let chain = self.chain.as_ref()?.as_ref().ok()?;
        match chain.targets.get(self.level)? {
            HierarchyFocusTarget::LogicalGroup(id) => Some(id),
            HierarchyFocusTarget::Physical(_) => None,
        }
    }

    /// Cache only the current aggregate; nested group membership is not
    /// duplicated in the focus chain or reconstructed on every hover frame.
    pub(super) fn resolve_group(
        &mut self,
        provider: &CurrentHierarchyProjection,
        scene: &SceneAnchorIndex,
    ) {
        if !self.key.as_ref().is_some_and(|key| {
            key.scope.scene_revision == scene.revision()
                && key.source == provider.source()
                && key.provider_revision == provider.revision()
        }) {
            self.clear();
            return;
        }
        let Some(id) = self.group_id().cloned() else {
            self.group = None;
            return;
        };
        if self
            .group
            .as_ref()
            .is_none_or(|(previous, _)| previous != &id)
        {
            let members = provider.aggregate_members(&id, scene).map(Arc::from);
            self.group = Some((id, members));
        }
    }

    pub(super) fn group_members(
        &self,
        scene_revision: u64,
        raw: &SceneAnchor,
        provider: &CurrentHierarchyProjection,
    ) -> Option<Result<&[SceneAnchor], SelectionChainError>> {
        let key = self.key.as_ref()?;
        if key.scope.scene_revision != scene_revision
            || &key.raw_anchor != raw
            || key.source != provider.source()
            || key.provider_revision != provider.revision()
        {
            return None;
        }
        let id = self.group_id()?;
        let (cached, members) = self.group.as_ref()?;
        if cached != id {
            return None;
        }
        Some(members.as_deref().map_err(|error| *error))
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/hierarchy_focus_tests.rs"]
mod tests;
