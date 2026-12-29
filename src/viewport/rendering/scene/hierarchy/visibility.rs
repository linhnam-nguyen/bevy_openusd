use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use viewport_protocol::{
    HierarchyNodeId, HierarchyNodeKind, HierarchyNodeReadModel, HierarchyNodeVisibility,
    HierarchyReadModel, HierarchySource, HierarchyVisibilityState, SceneAnchor, ViewportEvent,
};

use super::super::index::SceneAnchorIndex;
use super::{CurrentHierarchyProjection, HierarchyPageIndex, HierarchyVisibilityTarget};

impl CurrentHierarchyProjection {
    pub(crate) fn visibility_targets(
        &self,
        node_id: &HierarchyNodeId,
    ) -> Option<&[HierarchyVisibilityTarget]> {
        self.visibility_index.targets_for(node_id)
    }

    /// Refreshes only the presentation visibility overlay. Semantic grouping
    /// and the private action index remain unchanged across visibility clicks.
    pub(crate) fn refresh_visibility<F>(&mut self, visibility_for: F)
    where
        F: Fn(&HierarchyVisibilityTarget) -> HierarchyVisibilityState,
    {
        let read_model = self.build_refreshed_read_model(visibility_for);
        self.install_read_model(read_model);
    }

    /// Refreshes the presentation visibility overlay from authoritative scene
    /// state and returns the bounded authoritative `HierarchyVisibilityChanged`
    /// events needed to synchronize clients across any active hierarchy source.
    pub(crate) fn refresh_visibility_with_events<F>(
        &mut self,
        prim_reconcile_anchors: &[SceneAnchor],
        visibility_for: F,
    ) -> Vec<ViewportEvent>
    where
        F: Fn(&HierarchyVisibilityTarget) -> HierarchyVisibilityState,
    {
        let previous: HashMap<HierarchyNodeId, HierarchyVisibilityState> = self
            .read_model
            .nodes
            .iter()
            .map(|node| (node.id.clone(), node.visibility))
            .collect();
        let read_model = self.build_refreshed_read_model(visibility_for);
        let events = diff_visibility_events(&previous, &read_model, prim_reconcile_anchors);
        self.install_read_model(read_model);
        events
    }

    fn build_refreshed_read_model<F>(&self, visibility_for: F) -> HierarchyReadModel
    where
        F: Fn(&HierarchyVisibilityTarget) -> HierarchyVisibilityState,
    {
        let mut read_model = (*self.read_model).clone();
        let mut states = HashMap::with_capacity(read_model.nodes.len());
        for node in &mut read_model.nodes {
            if node.kind == HierarchyNodeKind::Object
                && let Some(targets) = self.visibility_index.targets_for(&node.id)
            {
                let state =
                    aggregate_visibility(targets.iter().map(|target| visibility_for(target)));
                node.set_visibility(state);
                states.insert(node.id.clone(), state);
            } else {
                states.insert(node.id.clone(), node.visibility);
            }
        }
        recompute_group_visibility(&mut read_model.nodes, &mut states);
        read_model
    }

    /// Applies a provider-neutral visibility request to the projected rows and
    /// returns the bounded authoritative event payload for the client.
    pub(crate) fn apply_visibility(
        &mut self,
        target: &HierarchyNodeId,
        requested: bool,
    ) -> Option<ViewportEvent> {
        if !self.read_model.nodes.iter().any(|node| &node.id == target) {
            return None;
        }

        let affected = match self.source() {
            HierarchySource::Prim => descendant_ids(&self.read_model.nodes, target),
            HierarchySource::BimClassification => {
                let members = self.visibility_targets(target)?;
                let paths = members
                    .iter()
                    .filter_map(|member| match member {
                        HierarchyVisibilityTarget::PrimPath(path) => Some(path.as_str()),
                        HierarchyVisibilityTarget::SceneAnchor(_) => None,
                    })
                    .collect::<HashSet<_>>();
                self.visibility_index
                    .nodes_for_prim_paths(paths.into_iter())
                    .cloned()
                    .collect()
            }
        };
        let requested_state = HierarchyVisibilityState::from_visible(requested);
        let mut read_model = (*self.read_model).clone();
        let mut states = HashMap::with_capacity(read_model.nodes.len());
        for node in &mut read_model.nodes {
            if affected.contains(&node.id) && node.kind == HierarchyNodeKind::Object {
                node.set_visibility(requested_state);
            }
            states.insert(node.id.clone(), node.visibility);
        }
        recompute_group_visibility(&mut read_model.nodes, &mut states);
        let visibility = read_model
            .nodes
            .iter()
            .find(|node| &node.id == target)
            .map(|node| node.visibility)?;
        let mut ancestors = Vec::new();
        let mut parent = read_model
            .nodes
            .iter()
            .find(|node| &node.id == target)
            .and_then(|node| node.parent_id.clone());
        while let Some(parent_id) = parent {
            let node = read_model.nodes.iter().find(|node| node.id == parent_id)?;
            ancestors.push(HierarchyNodeVisibility {
                node_id: node.id.clone(),
                visibility: node.visibility,
            });
            parent = node.parent_id.clone();
        }
        self.install_read_model(read_model);
        Some(ViewportEvent::HierarchyVisibilityChanged {
            source: self.source(),
            target: target.clone(),
            visibility,
            ancestors,
        })
    }

    fn install_read_model(&mut self, read_model: HierarchyReadModel) {
        let read_model = Arc::new(read_model);
        self.page_index = HierarchyPageIndex::from_read_model(&read_model);
        self.read_model = read_model;
    }
}

pub(crate) fn refresh_projection_visibility(
    projection: &mut CurrentHierarchyProjection,
    scene_index: &SceneAnchorIndex,
) {
    projection.refresh_visibility(|target| match target {
        HierarchyVisibilityTarget::SceneAnchor(anchor) => scene_index.visibility_for_anchor(anchor),
        HierarchyVisibilityTarget::PrimPath(path) => scene_index.visibility_for_prim_path(path),
    });
}

pub(crate) fn refresh_projection_visibility_events(
    projection: &mut CurrentHierarchyProjection,
    scene_index: &SceneAnchorIndex,
    prim_reconcile_anchors: &[SceneAnchor],
) -> Vec<ViewportEvent> {
    projection.refresh_visibility_with_events(prim_reconcile_anchors, |target| match target {
        HierarchyVisibilityTarget::SceneAnchor(anchor) => scene_index.visibility_for_anchor(anchor),
        HierarchyVisibilityTarget::PrimPath(path) => scene_index.visibility_for_prim_path(path),
    })
}

fn diff_visibility_events(
    previous: &HashMap<HierarchyNodeId, HierarchyVisibilityState>,
    read_model: &HierarchyReadModel,
    prim_reconcile_anchors: &[SceneAnchor],
) -> Vec<ViewportEvent> {
    let nodes = &read_model.nodes;
    if nodes.is_empty() {
        return Vec::new();
    }
    let index_by_id: HashMap<&HierarchyNodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (&node.id, index))
        .collect();
    let parent_indices: Vec<Option<usize>> = nodes
        .iter()
        .map(|node| {
            node.parent_id
                .as_ref()
                .and_then(|parent_id| index_by_id.get(parent_id).copied())
        })
        .collect();
    let mut children_by_index = vec![Vec::new(); nodes.len()];
    let mut roots = Vec::new();
    for (index, parent_idx) in parent_indices.iter().copied().enumerate() {
        if let Some(parent_idx) = parent_idx {
            children_by_index[parent_idx].push(index);
        } else {
            roots.push(index);
        }
    }

    let depths = depths_from_parents(&parent_indices);
    let mut bottom_up: Vec<usize> = (0..nodes.len()).collect();
    bottom_up.sort_unstable_by_key(|&index| std::cmp::Reverse(depths[index]));

    let mut subtree_changed = vec![false; nodes.len()];
    let mut subtree_uniform = vec![false; nodes.len()];
    for &index in &bottom_up {
        let self_changed = previous.get(&nodes[index].id) != Some(&nodes[index].visibility);
        let child_changed = children_by_index[index]
            .iter()
            .any(|&child| subtree_changed[child]);
        subtree_changed[index] = self_changed || child_changed;

        let uniform_children = children_by_index[index].iter().all(|&child| {
            subtree_uniform[child] && nodes[child].visibility == nodes[index].visibility
        });
        subtree_uniform[index] =
            nodes[index].visibility != HierarchyVisibilityState::Mixed && uniform_children;
    }

    let mut emitted = Vec::new();
    let mut emitted_set = HashSet::new();
    let mut stack: Vec<usize> = roots.into_iter().rev().collect();
    while let Some(index) = stack.pop() {
        if !subtree_changed[index] {
            continue;
        }
        let any_child_changed = children_by_index[index]
            .iter()
            .any(|&child| subtree_changed[child]);
        if subtree_uniform[index] || children_by_index[index].is_empty() || !any_child_changed {
            if emitted_set.insert(index) {
                emitted.push(index);
            }
        } else {
            for &child in children_by_index[index].iter().rev() {
                stack.push(child);
            }
        }
    }

    if read_model.source == HierarchySource::Prim && !prim_reconcile_anchors.is_empty() {
        let mut covered_ancestors = HashSet::new();
        for &index in &emitted {
            record_self_and_ancestors(index, &parent_indices, &mut covered_ancestors);
        }
        // Visit most-specific touched scopes first so reconciling a leaf also
        // restores every ancestor (Mixed or Visible) clobbered by prior legacy
        // PrimVisibilityChanged events before evaluating outer root scopes.
        for anchor in prim_reconcile_anchors.iter().rev() {
            let node_id = HierarchyNodeId::for_scene_anchor(anchor);
            let Some(&index) = index_by_id.get(&node_id) else {
                continue;
            };
            if emitted_set.contains(&index)
                || covered_by_uniform_emission(
                    index,
                    &parent_indices,
                    &emitted_set,
                    &subtree_uniform,
                )
                || covered_ancestors.contains(&index)
            {
                continue;
            }
            if emitted_set.insert(index) {
                emitted.push(index);
                record_self_and_ancestors(index, &parent_indices, &mut covered_ancestors);
            }
        }
    }

    emitted
        .into_iter()
        .map(|index| ViewportEvent::HierarchyVisibilityChanged {
            source: read_model.source,
            target: nodes[index].id.clone(),
            visibility: nodes[index].visibility,
            ancestors: collect_ancestors(index, nodes, &parent_indices),
        })
        .collect()
}

fn record_self_and_ancestors(
    start: usize,
    parent_indices: &[Option<usize>],
    visited: &mut HashSet<usize>,
) {
    let mut current = Some(start);
    let mut steps = 0usize;
    while let Some(index) = current {
        if steps > parent_indices.len() {
            break;
        }
        steps += 1;
        visited.insert(index);
        current = parent_indices[index];
    }
}

fn covered_by_uniform_emission(
    start: usize,
    parent_indices: &[Option<usize>],
    emitted_set: &HashSet<usize>,
    subtree_uniform: &[bool],
) -> bool {
    let mut current = parent_indices[start];
    let mut steps = 0usize;
    while let Some(index) = current {
        if steps > parent_indices.len() {
            break;
        }
        steps += 1;
        if emitted_set.contains(&index) && subtree_uniform[index] {
            return true;
        }
        current = parent_indices[index];
    }
    false
}

fn collect_ancestors(
    start: usize,
    nodes: &[HierarchyNodeReadModel],
    parent_indices: &[Option<usize>],
) -> Vec<HierarchyNodeVisibility> {
    let mut ancestors = Vec::new();
    let mut current = parent_indices[start];
    let mut steps = 0usize;
    while let Some(index) = current {
        if steps > nodes.len() {
            break;
        }
        steps += 1;
        ancestors.push(HierarchyNodeVisibility {
            node_id: nodes[index].id.clone(),
            visibility: nodes[index].visibility,
        });
        current = parent_indices[index];
    }
    ancestors
}

fn depths_from_parents(parent_indices: &[Option<usize>]) -> Vec<usize> {
    let mut depths = vec![0usize; parent_indices.len()];
    for start in 0..parent_indices.len() {
        let mut depth = 0usize;
        let mut current = parent_indices[start];
        while let Some(parent_idx) = current {
            depth += 1;
            if depth > parent_indices.len() {
                break;
            }
            current = parent_indices[parent_idx];
        }
        depths[start] = depth;
    }
    depths
}

fn aggregate_visibility(
    mut states: impl Iterator<Item = HierarchyVisibilityState>,
) -> HierarchyVisibilityState {
    let Some(first) = states.next() else {
        return HierarchyVisibilityState::Visible;
    };
    if states.all(|state| state == first) {
        first
    } else {
        HierarchyVisibilityState::Mixed
    }
}

fn descendant_ids(
    nodes: &[HierarchyNodeReadModel],
    target: &HierarchyNodeId,
) -> HashSet<HierarchyNodeId> {
    let mut affected = HashSet::from([target.clone()]);
    let mut pending = vec![target.clone()];
    while let Some(parent) = pending.pop() {
        for node in nodes {
            if node.parent_id.as_ref() == Some(&parent) && affected.insert(node.id.clone()) {
                pending.push(node.id.clone());
            }
        }
    }
    affected
}

fn recompute_group_visibility(
    nodes: &mut [HierarchyNodeReadModel],
    states: &mut HashMap<HierarchyNodeId, HierarchyVisibilityState>,
) {
    let index_by_id: HashMap<HierarchyNodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.clone(), index))
        .collect();
    let parent_indices: Vec<Option<usize>> = nodes
        .iter()
        .map(|node| {
            node.parent_id
                .as_ref()
                .and_then(|parent_id| index_by_id.get(parent_id).copied())
        })
        .collect();
    let mut children_by_index = vec![Vec::new(); nodes.len()];
    for (index, parent_idx) in parent_indices.iter().copied().enumerate() {
        if let Some(parent_idx) = parent_idx {
            children_by_index[parent_idx].push(index);
        }
    }
    let depths = depths_from_parents(&parent_indices);
    let mut ordered: Vec<usize> = (0..nodes.len()).collect();
    ordered.sort_unstable_by_key(|&index| std::cmp::Reverse(depths[index]));
    for index in ordered {
        if !nodes[index].has_children || children_by_index[index].is_empty() {
            continue;
        }
        let child_states = children_by_index[index]
            .iter()
            .filter_map(|&child_idx| states.get(&nodes[child_idx].id).copied());
        let state = aggregate_visibility(child_states);
        nodes[index].set_visibility(state);
        states.insert(nodes[index].id.clone(), state);
    }
}
