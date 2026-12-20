use bevy::prelude::Entity;
use viewport_protocol::{HierarchyVisibilityState, SceneAnchor};

use super::SceneAnchorIndex;

impl SceneAnchorIndex {
    pub(crate) fn point_presentation_key(&self, anchor: &SceneAnchor) -> Option<(i64, u64)> {
        if !self.accepts_logical_prim_path(&anchor.prim_path) {
            return None;
        }
        self.point_occurrences.presentation_key(anchor)
    }

    pub(crate) fn is_point_target(&self, anchor: &SceneAnchor) -> bool {
        self.accepts_logical_prim_path(&anchor.prim_path)
            && self.point_occurrences.resolve(anchor).is_some()
    }

    pub(crate) fn point_anchor(&self, instancer: &str, logical_id: i64) -> Option<SceneAnchor> {
        if !self.accepts_logical_prim_path(instancer) {
            return None;
        }
        self.point_occurrences
            .anchor_for_logical_id(instancer, logical_id)
    }

    pub(crate) fn resolve(&self, anchor: &SceneAnchor) -> Option<Entity> {
        if self.has_logical_authority()
            && (!self.logical_hierarchy_available()
                || (!self.logical_occurrences.occurrences.contains_key(anchor)
                    && !self.is_point_target(anchor)))
        {
            return None;
        }
        self.dense
            .by_anchor
            .get(anchor)
            .and_then(|index| self.dense.node(*index))
            .and_then(|node| node.entity)
            .or_else(|| self.by_anchor.get(anchor).copied())
            .or_else(|| self.point_occurrences.resolve(anchor))
    }

    /// Resolves every current scene occurrence for a semantic prim path.
    /// Semantic classification entries intentionally carry path identity only;
    /// native-instance projection may expose the same path under multiple
    /// scene-local instance contexts.
    pub(crate) fn resolve_all_by_prim_path(&self, prim_path: &str) -> &[Entity] {
        if !self.accepts_logical_prim_path(prim_path) {
            return &[];
        }
        self.occurrence_index.resolve(prim_path)
    }

    /// Until the semantic provider can certify its population independently,
    /// retain the conservative completeness gate for classification groups.
    pub(crate) fn qualified_group_membership(&self) -> bool {
        self.logical_authority
            && self.logical_available
            && self.logical_occurrences.canonical
            && !self
                .logical_occurrences
                .occurrences
                .values()
                .any(|row| row.children_unknown)
    }

    /// Exact physical membership, independent of renderer residency. A
    /// semantic leaf naming an unresolved row is not a complete member.
    /// Only call inside a transaction that checked qualified_group_membership
    /// on this same immutable index. Avoid O(scene size) per physical member.
    pub(crate) fn group_member_in_qualified_population(&self, anchor: &SceneAnchor) -> bool {
        self.contains_logical_anchor(anchor)
            && (self.is_point_target(anchor)
                || self
                    .logical_occurrences
                    .occurrences
                    .get(anchor)
                    .is_some_and(|row| !row.children_unknown))
    }

    /// Path-only classification leaves need the logical occurrence population,
    /// not the reverse index of render-resident entities.
    pub(crate) fn logical_path_members_in_qualified_population(
        &self,
        path: &str,
    ) -> Option<Vec<SceneAnchor>> {
        let members = self.dense.anchors_for_prim_path(path);
        if members.is_empty()
            || members.len() > viewport_protocol::MAX_SELECTION_TARGETS
            || members
                .iter()
                .any(|anchor| !self.group_member_in_qualified_population(anchor))
        {
            return None;
        }
        Some(members)
    }

    /// Effective scene visibility, without a guessed Visible fallback.
    /// Logical members remain queryable even when their renderer is unloaded.
    pub(crate) fn effective_selection_visibility(&self, anchor: &SceneAnchor) -> Option<bool> {
        if let Some(visible) = self.logical_visibility(anchor) {
            return Some(visible);
        }
        if self.is_point_target(anchor) {
            return match self.point_occurrences.visibility(anchor)? {
                HierarchyVisibilityState::Visible => Some(true),
                HierarchyVisibilityState::Hidden => Some(false),
                HierarchyVisibilityState::Mixed => None,
            };
        }
        if self.has_logical_authority() {
            return None;
        }
        self.dense
            .by_anchor
            .get(anchor)
            .and_then(|index| self.dense.node(*index))
            .map(|node| node.visible)
    }

    pub(crate) fn visibility_for_anchor(&self, anchor: &SceneAnchor) -> HierarchyVisibilityState {
        if let Some(visible) = self.logical_visibility(anchor) {
            return HierarchyVisibilityState::from_visible(visible);
        }
        if self.is_point_target(anchor)
            && let Some(visibility) = self.point_occurrences.visibility(anchor)
        {
            return visibility;
        }
        self.dense
            .by_anchor
            .get(anchor)
            .and_then(|index| self.dense.node(*index))
            .map_or(HierarchyVisibilityState::Visible, |node| {
                HierarchyVisibilityState::from_visible(node.visible)
            })
    }

    pub(crate) fn visibility_for_prim_path(&self, prim_path: &str) -> HierarchyVisibilityState {
        let mut states = self
            .dense
            .by_path
            .get(prim_path)
            .into_iter()
            .flat_map(|indices| indices.iter())
            .filter_map(|index| self.dense.node(*index))
            .map(|node| HierarchyVisibilityState::from_visible(node.visible));
        let Some(first) = states.next() else {
            return self
                .logical_visibility(&SceneAnchor::active_session(prim_path))
                .map_or(
                    HierarchyVisibilityState::Visible,
                    HierarchyVisibilityState::from_visible,
                );
        };
        if states.all(|state| state == first) {
            first
        } else {
            HierarchyVisibilityState::Mixed
        }
    }

    pub(crate) fn anchor_for(&self, entity: Entity) -> Option<SceneAnchor> {
        self.dense
            .by_entity
            .get(&entity)
            .and_then(|index| self.dense.node(*index))
            .map(|node| node.anchor.clone())
            .or_else(|| self.by_entity.get(&entity).cloned())
            .or_else(|| self.point_occurrences.anchor_for(entity))
            .filter(|anchor| {
                !self.has_logical_authority()
                    || (self.logical_hierarchy_available()
                        && (self.logical_occurrences.occurrences.contains_key(anchor)
                            || self.is_point_target(anchor)))
            })
    }

    /// Synchronous logical visibility intent revision for canonical geometry proofs.
    pub(crate) fn selection_visibility_revision(&self) -> u64 {
        self.visibility_sequence
    }

    pub(crate) fn revision(&self) -> u64 {
        self.published_revision
            .saturating_add(self.point_occurrences.revision)
    }

    /// Invalidates renderer-side resolutions independently of the logical tree.
    pub(crate) fn resident_binding_revision(&self) -> u64 {
        self.resident_binding_revision
    }

    pub(crate) fn has_pending_initial_publication(&self, activation_generation: u64) -> bool {
        self.published_activation_generation != Some(activation_generation)
            && (self.derived_dirty
                || !self.pending_additions.is_empty()
                || self.reconcile.is_pending())
    }
}
