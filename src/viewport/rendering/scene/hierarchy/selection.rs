//! Selection navigation in the active immutable logical provider.
//!
//! The paging index remains the topology authority. Logical groups have
//! their own provider identity; only physical members become scene anchors.

use std::collections::{HashMap, HashSet};

use viewport_protocol::{
    HierarchyGroupCoverage, HierarchyGroupCoverageSnapshot, HierarchyGroupSelectionMode,
    HierarchyNodeId, HierarchyNodeKind, HierarchyReadModel, HierarchySource, MAX_SELECTION_TARGETS,
    SceneAnchor,
};

use super::CurrentHierarchyProjection;
use crate::viewport::rendering::scene::SceneAnchorIndex;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SelectionChainError {
    MissingAnchor,
    AmbiguousAnchor,
    BrokenTopology,
    NoSelectableNode,
    UnrepresentableNode,
    IncompleteGroup,
    Capacity,
}

/// A focused provider row is not necessarily a physical scene occurrence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum HierarchyFocusTarget {
    Physical(SceneAnchor),
    LogicalGroup(HierarchyNodeId),
}

/// Exact selectable provider rows in child-to-parent order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SelectableChain {
    pub(crate) targets: Vec<HierarchyFocusTarget>,
}

/// Coverage of a complete, validated, deduplicated physical population.
/// An empty/unresolved population is never a fully selected group.
pub(crate) fn coverage_of_complete_members(
    members: &[SceneAnchor],
    selected: &HashSet<&SceneAnchor>,
) -> HierarchyGroupCoverage {
    if members.is_empty() {
        return HierarchyGroupCoverage::Unavailable;
    }
    let count = members
        .iter()
        .filter(|member| selected.contains(*member))
        .count();
    match count {
        0 => HierarchyGroupCoverage::None,
        count if count == members.len() => HierarchyGroupCoverage::Full,
        _ => HierarchyGroupCoverage::Partial,
    }
}

/// Apply the hierarchy menu's visibility policy to an already complete population.
/// Unknown effective visibility aborts; a proved all-hidden group is a valid
/// empty Visible selection. Never use render residency or camera visibility here.
fn filter_members_by_visibility(
    members: Vec<SceneAnchor>,
    mode: HierarchyGroupSelectionMode,
    mut effective_visibility: impl FnMut(&SceneAnchor) -> Option<bool>,
) -> Result<Vec<SceneAnchor>, SelectionChainError> {
    if mode == HierarchyGroupSelectionMode::All {
        return Ok(members);
    }
    let mut visible = Vec::new();
    for member in members {
        if effective_visibility(&member).ok_or(SelectionChainError::IncompleteGroup)? {
            visible.push(member);
        }
    }
    Ok(visible)
}

/// Prim rows already have an exact occurrence key in the paging index. Only
/// other providers need a reverse index for their explicitly anchored rows.
/// Construct it with the immutable provider, never on a Tab key press.
pub(super) fn anchored_rows(model: &HierarchyReadModel) -> HashMap<SceneAnchor, Option<usize>> {
    let mut rows = HashMap::new();
    if model.source == HierarchySource::Prim {
        return rows;
    }
    for (index, node) in model.nodes.iter().enumerate() {
        if let Some(anchor) = node.anchor.as_ref() {
            rows.entry(anchor.clone())
                .and_modify(|previous| *previous = None)
                .or_insert(Some(index));
        }
    }
    rows
}

impl CurrentHierarchyProjection {
    pub(crate) fn selectable_ancestor_chain(
        &self,
        raw: &SceneAnchor,
    ) -> Result<SelectableChain, SelectionChainError> {
        // Never reconstruct occurrence identity from a semantic prim path.
        let first = if self.source() == HierarchySource::Prim {
            let id = HierarchyNodeId::for_scene_anchor(raw);
            if self.page_index.ambiguous_selection_ids.contains(&id) {
                return Err(SelectionChainError::AmbiguousAnchor);
            }
            self.page_index
                .by_id
                .get(&id)
                .copied()
                .ok_or(SelectionChainError::MissingAnchor)?
        } else {
            self.page_index
                .selection_anchor_rows
                .get(raw)
                .copied()
                .ok_or(SelectionChainError::MissingAnchor)?
                .ok_or(SelectionChainError::AmbiguousAnchor)?
        };
        let node = self
            .read_model
            .nodes
            .get(first)
            .ok_or(SelectionChainError::BrokenTopology)?;
        if node.anchor.as_ref() != Some(raw) {
            return Err(SelectionChainError::AmbiguousAnchor);
        }

        let mut current = Some(first);
        let mut seen = HashSet::new();
        let mut seen_anchors = HashSet::new();
        let mut targets = Vec::new();
        while let Some(index) = current {
            if !seen.insert(index) {
                return Err(SelectionChainError::BrokenTopology);
            }
            let node = self
                .read_model
                .nodes
                .get(index)
                .ok_or(SelectionChainError::BrokenTopology)?;
            if self.page_index.ambiguous_selection_ids.contains(&node.id)
                || self.page_index.by_id.get(&node.id) != Some(&index)
            {
                return Err(SelectionChainError::BrokenTopology);
            }
            if node.selectable {
                if let Some(anchor) = node.anchor.as_ref() {
                    if anchor.validate().is_err() || !seen_anchors.insert(anchor.clone()) {
                        return Err(SelectionChainError::AmbiguousAnchor);
                    }
                    targets.push(HierarchyFocusTarget::Physical(anchor.clone()));
                } else if node.kind == HierarchyNodeKind::Group {
                    targets.push(HierarchyFocusTarget::LogicalGroup(node.id.clone()));
                } else {
                    return Err(SelectionChainError::UnrepresentableNode);
                }
            }
            current = node
                .parent_id
                .as_ref()
                .map(|parent| {
                    self.page_index
                        .by_id
                        .get(parent)
                        .copied()
                        .ok_or(SelectionChainError::BrokenTopology)
                })
                .transpose()?;
        }
        if targets.is_empty() {
            return Err(SelectionChainError::NoSelectableNode);
        }
        Ok(SelectableChain { targets })
    }

    /// A classification leaf can carry a semantic path without the physical
    /// occurrence context. Only the current scene authority may bridge this
    /// difference, and the first physical target remains the exact raw hit.
    pub(crate) fn selectable_ancestor_chain_for_occurrence(
        &self,
        raw: &SceneAnchor,
        scene: &SceneAnchorIndex,
    ) -> Result<SelectableChain, SelectionChainError> {
        match self.selectable_ancestor_chain(raw) {
            Err(SelectionChainError::MissingAnchor)
                if self.source() == HierarchySource::BimClassification
                    && raw.instance_context.is_some()
                    && !scene.is_point_target(raw)
                    && scene.contains_logical_anchor(raw) =>
            {
                let mut semantic = raw.clone();
                semantic.instance_context = None;
                let mut chain = self.selectable_ancestor_chain(&semantic)?;
                match chain.targets.first_mut() {
                    Some(HierarchyFocusTarget::Physical(anchor)) if *anchor == semantic => {
                        *anchor = raw.clone();
                    }
                    _ => return Err(SelectionChainError::AmbiguousAnchor),
                }
                Ok(chain)
            }
            result => result,
        }
    }

    /// Resolve a selection intent using the full current provider. A physical row
    /// represents its own occurrence; virtual groups represent all descendants.
    pub(crate) fn hierarchy_selection_members(
        &self,
        id: &HierarchyNodeId,
        scene: &SceneAnchorIndex,
        mode: HierarchyGroupSelectionMode,
    ) -> Result<Vec<SceneAnchor>, SelectionChainError> {
        if self.page_index.ambiguous_selection_ids.contains(id) {
            return Err(SelectionChainError::AmbiguousAnchor);
        }
        let row = self
            .page_index
            .by_id
            .get(id)
            .copied()
            .ok_or(SelectionChainError::BrokenTopology)?;
        let node = self
            .read_model
            .nodes
            .get(row)
            .ok_or(SelectionChainError::BrokenTopology)?;
        if !node.selectable {
            return Err(SelectionChainError::NoSelectableNode);
        }
        let members = if let Some(anchor) = node.anchor.as_ref() {
            if anchor.validate().is_err()
                || (!scene.contains_logical_anchor(anchor) && !scene.is_point_target(anchor))
            {
                return Err(SelectionChainError::IncompleteGroup);
            }
            vec![anchor.clone()]
        } else {
            self.aggregate_members(id, scene)?
        };
        filter_members_by_visibility(members, mode, |anchor| {
            scene.effective_selection_visibility(anchor)
        })
    }

    /// Resolve a virtual group's exact provider descendants, not visibility
    /// targets or currently resident ECS entities. The scene index expands
    /// path-only semantic leaves through its qualified logical population.
    pub(crate) fn aggregate_members(
        &self,
        group: &HierarchyNodeId,
        scene: &SceneAnchorIndex,
    ) -> Result<Vec<SceneAnchor>, SelectionChainError> {
        if self.source() == HierarchySource::BimClassification
            && !scene.qualified_group_membership()
        {
            return Err(SelectionChainError::IncompleteGroup);
        }
        let mut budget = MAX_SELECTION_TARGETS.saturating_mul(32);
        self.aggregate_members_qualified(group, scene, &mut budget)
    }

    fn aggregate_members_qualified(
        &self,
        group: &HierarchyNodeId,
        scene: &SceneAnchorIndex,
        budget: &mut usize,
    ) -> Result<Vec<SceneAnchor>, SelectionChainError> {
        self.aggregate_members_with_budget(group, budget, |anchor| {
            if self.source() == HierarchySource::BimClassification
                && anchor.instance_context.is_none()
            {
                scene
                    .logical_path_members_in_qualified_population(&anchor.prim_path)
                    .ok_or(SelectionChainError::IncompleteGroup)
            } else if (self.source() == HierarchySource::BimClassification
                && scene.group_member_in_qualified_population(anchor))
                || (self.source() != HierarchySource::BimClassification
                    && (scene.contains_logical_anchor(anchor) || scene.is_point_target(anchor)))
            {
                Ok(vec![anchor.clone()])
            } else {
                Err(SelectionChainError::IncompleteGroup)
            }
        })
    }

    fn aggregate_members_with_budget(
        &self,
        group: &HierarchyNodeId,
        budget: &mut usize,
        mut resolve: impl FnMut(&SceneAnchor) -> Result<Vec<SceneAnchor>, SelectionChainError>,
    ) -> Result<Vec<SceneAnchor>, SelectionChainError> {
        let root = *self
            .page_index
            .by_id
            .get(group)
            .ok_or(SelectionChainError::BrokenTopology)?;
        let root_node = self
            .read_model
            .nodes
            .get(root)
            .ok_or(SelectionChainError::BrokenTopology)?;
        if !root_node.selectable
            || root_node.anchor.is_some()
            || root_node.kind != HierarchyNodeKind::Group
        {
            return Err(SelectionChainError::UnrepresentableNode);
        }
        let mut visited = HashSet::new();
        let mut members = std::collections::BTreeSet::new();
        let mut pending = vec![root];
        // Bound provider traversal as well as output. This is a work limit,
        // never permission to truncate a group.
        let row_limit = MAX_SELECTION_TARGETS.saturating_mul(16);
        while let Some(row) = pending.pop() {
            *budget = budget.checked_sub(1).ok_or(SelectionChainError::Capacity)?;
            if visited.len() >= row_limit {
                return Err(SelectionChainError::Capacity);
            }
            if !visited.insert(row) {
                return Err(SelectionChainError::BrokenTopology);
            }
            let node = self
                .read_model
                .nodes
                .get(row)
                .ok_or(SelectionChainError::BrokenTopology)?;
            if self.page_index.ambiguous_selection_ids.contains(&node.id)
                || self.page_index.by_id.get(&node.id) != Some(&row)
            {
                return Err(SelectionChainError::BrokenTopology);
            }
            let children = self.page_index.child_indices(row + 1);
            if node.has_children == children.is_empty() {
                return Err(SelectionChainError::IncompleteGroup);
            }
            if node.selectable {
                if let Some(anchor) = node.anchor.as_ref() {
                    if anchor.validate().is_err() {
                        return Err(SelectionChainError::AmbiguousAnchor);
                    }
                    let resolved = resolve(anchor)?;
                    if resolved.is_empty() {
                        return Err(SelectionChainError::IncompleteGroup);
                    }
                    *budget = budget
                        .checked_sub(resolved.len())
                        .ok_or(SelectionChainError::Capacity)?;
                    for member in resolved {
                        if member.validate().is_err() {
                            return Err(SelectionChainError::AmbiguousAnchor);
                        }
                        members.insert(member);
                        if members.len() > MAX_SELECTION_TARGETS {
                            return Err(SelectionChainError::Capacity);
                        }
                    }
                } else if node.kind != HierarchyNodeKind::Group {
                    return Err(SelectionChainError::UnrepresentableNode);
                }
            }
            for &child in children {
                if self
                    .read_model
                    .nodes
                    .get(child)
                    .and_then(|child| child.parent_id.as_ref())
                    != Some(&node.id)
                {
                    return Err(SelectionChainError::BrokenTopology);
                }
                if pending.len().saturating_add(visited.len()) >= row_limit {
                    return Err(SelectionChainError::Capacity);
                }
                pending.push(child);
            }
        }
        if members.is_empty() {
            return Err(SelectionChainError::IncompleteGroup);
        }
        Ok(members.into_iter().collect())
    }

    /// Find exactly the groups that could contain a selected physical anchor.
    /// A classification provider may expose both an occurrence row and its
    /// semantic path row. Check both reverse keys, never just the first one.
    fn selected_group_candidates(
        &self,
        selected: &[SceneAnchor],
        budget: &mut usize,
    ) -> Result<std::collections::BTreeSet<HierarchyNodeId>, SelectionChainError> {
        let mut groups = std::collections::BTreeSet::new();
        for anchor in selected {
            let mut keys = vec![anchor.clone()];
            if self.source() == HierarchySource::BimClassification
                && anchor.instance_context.is_some()
            {
                let mut semantic = anchor.clone();
                semantic.instance_context = None;
                keys.push(semantic);
            }
            for key in keys {
                let first = if self.source() == HierarchySource::Prim {
                    let id = HierarchyNodeId::for_scene_anchor(&key);
                    if self.page_index.ambiguous_selection_ids.contains(&id) {
                        return Err(SelectionChainError::AmbiguousAnchor);
                    }
                    self.page_index.by_id.get(&id).copied()
                } else {
                    self.page_index
                        .selection_anchor_rows
                        .get(&key)
                        .copied()
                        .map(|row| row.ok_or(SelectionChainError::AmbiguousAnchor))
                        .transpose()?
                };
                let Some(first) = first else {
                    continue;
                };
                let leaf = self
                    .read_model
                    .nodes
                    .get(first)
                    .ok_or(SelectionChainError::BrokenTopology)?;
                if leaf.anchor.as_ref() != Some(&key) {
                    return Err(SelectionChainError::AmbiguousAnchor);
                }
                if !leaf.selectable {
                    continue;
                }
                let mut current = Some(first);
                let mut seen = HashSet::new();
                while let Some(row) = current {
                    *budget = budget.checked_sub(1).ok_or(SelectionChainError::Capacity)?;
                    if !seen.insert(row) {
                        return Err(SelectionChainError::BrokenTopology);
                    }
                    let node = self
                        .read_model
                        .nodes
                        .get(row)
                        .ok_or(SelectionChainError::BrokenTopology)?;
                    if self.page_index.ambiguous_selection_ids.contains(&node.id)
                        || self.page_index.by_id.get(&node.id) != Some(&row)
                    {
                        return Err(SelectionChainError::BrokenTopology);
                    }
                    if node.selectable
                        && node.anchor.is_none()
                        && node.kind == HierarchyNodeKind::Group
                    {
                        groups.insert(node.id.clone());
                        // Bound the wire projection even if a provider is deep.
                        if groups.len() > 4096 {
                            return Err(SelectionChainError::Capacity);
                        }
                    }
                    current = node
                        .parent_id
                        .as_ref()
                        .map(|id| {
                            self.page_index
                                .by_id
                                .get(id)
                                .copied()
                                .ok_or(SelectionChainError::BrokenTopology)
                        })
                        .transpose()?;
                }
            }
        }
        Ok(groups)
    }

    /// Sparse, authoritative confirmed group coverage. No dependence on
    /// camera, render residency or frontend pages. Work is capped for the
    /// whole projection; an unavailable row remains unavailable.
    pub(crate) fn group_coverage_snapshot(
        &self,
        scene: &SceneAnchorIndex,
        selection: &viewport_protocol::SelectionReadModel,
        selection_revision: u64,
    ) -> HierarchyGroupCoverageSnapshot {
        let mut snapshot = HierarchyGroupCoverageSnapshot {
            source: self.source(),
            hierarchy_revision: self.revision(),
            selection_revision,
            complete: false,
            groups: Default::default(),
        };
        if self.source() == HierarchySource::BimClassification
            && !scene.qualified_group_membership()
        {
            return snapshot;
        }
        let mut budget = MAX_SELECTION_TARGETS.saturating_mul(32).min(1_000_000);
        let Ok(groups) = self.selected_group_candidates(&selection.targets, &mut budget) else {
            return snapshot;
        };
        let selected = selection.targets.iter().collect::<HashSet<_>>();
        for group in groups {
            let coverage = match self.aggregate_members_qualified(&group, scene, &mut budget) {
                Ok(members) => coverage_of_complete_members(&members, &selected),
                Err(SelectionChainError::Capacity) => return snapshot,
                Err(_) => HierarchyGroupCoverage::Unavailable,
            };
            snapshot.groups.insert(group, coverage);
        }
        snapshot.complete = true;
        snapshot
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/provider_chain_tests.rs"]
mod tests;
