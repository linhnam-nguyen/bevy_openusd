use std::collections::{HashMap, HashSet};

use bevy::prelude::Entity;
use viewport_protocol::{
    DEFAULT_SCENE_PAGE_SIZE, MAX_SCENE_PAGE_SIZE, SceneAnchor, SceneChildrenPage,
    ScenePageReference, SceneReadModel, SceneSearchMatch,
};

use super::super::hierarchy::CurrentHierarchyProjection;
use super::{DenseSceneIndex, SceneAnchorIndex};
use crate::cache::scene::hierarchy::LogicalHierarchyCandidate;
use crate::viewport::stage::StagePresentationContext;

/// Logical occurrence entry in a complete subtree scope query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogicalScopeOccurrence {
    pub(crate) anchor: SceneAnchor,
    pub(crate) has_logical_children: bool,
    pub(crate) requires_geometry: bool,
}

/// Upper bound on logical occurrences inspected in a single subtree scope query.
const MAX_COMPLETE_SCOPE_OCCURRENCES: usize = 500_000;

pub(super) struct CanonicalHierarchyStamp {
    activation_generation: u64,
    stage_identity: (u64, u64),
    revision: usd_bevy::LiveRevision,
    authoring_generation: usd_bevy::LiveRevision,
    presentation: Option<StagePresentationContext>,
}

impl CanonicalHierarchyStamp {
    fn new(
        live: &usd_bevy::LiveStage,
        activation_generation: u64,
        presentation: Option<StagePresentationContext>,
    ) -> Self {
        Self {
            activation_generation,
            stage_identity: live.stage_identity(),
            revision: live.current_revision(),
            authoring_generation: live.authoring_generation(),
            presentation,
        }
    }

    pub(super) fn matches(
        &self,
        live: &usd_bevy::LiveStage,
        activation_generation: u64,
        presentation: Option<&StagePresentationContext>,
    ) -> bool {
        self.activation_generation == activation_generation
            && self.stage_identity == live.stage_identity()
            && self.revision == live.current_revision()
            && self.authoring_generation == live.authoring_generation()
            && self.presentation.as_ref() == presentation
    }

    /// Advances the canonical hierarchy stamp without re-traversing the stage
    /// when the exact consecutive drained batch contains only non-structural
    /// transform attribute edits (`xformOp:*` / `xformOpOrder`), which cannot
    /// change logical hierarchy rows, visibility, display names, or membership.
    pub(super) fn try_advance_for_transform_batch(
        &mut self,
        live: &usd_bevy::LiveStage,
        activation_generation: u64,
        presentation: Option<&StagePresentationContext>,
        batch: Option<&usd_bevy::StageChangeBatch>,
    ) -> bool {
        let Some(batch) = batch else {
            return false;
        };
        if self.activation_generation != activation_generation
            || self.stage_identity != live.stage_identity()
            || self.presentation.as_ref() != presentation
            || live.has_changes()
            || batch.has_resync()
            || batch.changes.is_empty()
            || batch.revision != live.current_revision()
            || self.revision.0.checked_add(1) != Some(live.current_revision().0)
            || self
                .authoring_generation
                .0
                .checked_add(batch.changes.len() as u64)
                != Some(live.authoring_generation().0)
        {
            return false;
        }
        let pure_transform_only = batch.changes.iter().all(|change| {
            change.resynced.is_empty()
                && !change.changed_info.is_empty()
                && change.changed_info.iter().all(|raw| {
                    let Some(prop_name) = usd_bevy::property_of(raw) else {
                        return false;
                    };
                    let prim = usd_bevy::prim_of(raw);
                    prim != "/"
                        && !prim.is_empty()
                        && (prop_name == "xformOpOrder" || prop_name.starts_with("xformOp:"))
                })
        });
        if !pure_transform_only {
            return false;
        }
        self.revision = live.current_revision();
        self.authoring_generation = live.authoring_generation();
        true
    }
}

impl SceneAnchorIndex {
    pub(super) fn try_advance_canonical_hierarchy_for_transform_batch(
        &mut self,
        live: &usd_bevy::LiveStage,
        activation_generation: u64,
        presentation: Option<&StagePresentationContext>,
        batch: Option<&usd_bevy::StageChangeBatch>,
    ) -> bool {
        self.logical_hierarchy_available()
            && self
                .canonical_hierarchy_stamp
                .as_mut()
                .is_some_and(|stamp| {
                    stamp.try_advance_for_transform_batch(
                        live,
                        activation_generation,
                        presentation,
                        batch,
                    )
                })
    }
    pub(crate) fn install_canonical_logical_hierarchy(
        &mut self,
        candidate: LogicalHierarchyCandidate,
        activation_generation: u64,
        live: &usd_bevy::LiveStage,
        presentation: Option<StagePresentationContext>,
    ) -> CurrentHierarchyProjection {
        let projection = self.install_logical_hierarchy(candidate, activation_generation);
        self.canonical_hierarchy_stamp = Some(CanonicalHierarchyStamp::new(
            live,
            activation_generation,
            presentation,
        ));
        self.canonical_hierarchy_needs_reconciliation = true;
        projection
    }

    pub(crate) fn has_logical_authority(&self) -> bool {
        self.logical_authority
    }

    pub(crate) fn logical_hierarchy_available(&self) -> bool {
        self.logical_authority && self.logical_available
    }

    /// Only the canonical hierarchy owner can certify occurrence membership.
    /// A matching cached descriptor or a complete resident ECS list is not
    /// equivalent. Authoring generations change synchronously before notices.
    pub(crate) fn canonical_spatial_membership_current(&self, live: &usd_bevy::LiveStage) -> bool {
        self.logical_hierarchy_available()
            && self.logical_occurrences.canonical
            && self
                .canonical_hierarchy_stamp
                .as_ref()
                .is_some_and(|stamp| {
                    self.active_activation_generation == Some(stamp.activation_generation)
                        && stamp.stage_identity == live.stage_identity()
                        && stamp.revision == live.current_revision()
                        && stamp.authoring_generation == live.authoring_generation()
                })
    }

    /// Include collapsed geometry sources and unresolved branches, not just
    /// displayed rows or resident bindings. A support part maps to its closest
    /// selectable physical ancestor; failure to map is explicit at query time.
    pub(crate) fn canonical_spatial_membership(
        &self,
        live: &usd_bevy::LiveStage,
    ) -> Option<Vec<(SceneAnchor, Option<SceneAnchor>, bool)>> {
        if !self.canonical_spatial_membership_current(live) {
            return None;
        }
        let mut result = Vec::with_capacity(self.logical_occurrences.occurrences.len());
        for (source, row) in &self.logical_occurrences.occurrences {
            let mut cursor = Some(source);
            let mut target = None;
            for _ in 0..1024 {
                let Some(anchor) = cursor else {
                    break;
                };
                if self.logical_index_by_anchor.contains_key(anchor) {
                    target = Some(anchor.clone());
                    break;
                }
                cursor = self
                    .logical_occurrences
                    .occurrences
                    .get(anchor)
                    .and_then(|occurrence| occurrence.parent.as_ref());
            }
            result.push((source.clone(), target, row.children_unknown));
        }
        result.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Some(result)
    }

    fn clear_logical_projection(&mut self) {
        if self.logical_authority {
            self.nodes.clear();
            self.node_index_by_anchor.clear();
            self.dense = DenseSceneIndex::default();
            if !self.by_anchor.is_empty() {
                self.resident_binding_revision = self.resident_binding_revision.wrapping_add(1);
            }
            self.by_anchor.clear();
            self.by_entity.clear();
            self.occurrence_index = Default::default();
            self.parent_by_entity.clear();
            self.transparent_by_entity.clear();
            self.visual_unload_rows.clear();
            self.reconcile = Default::default();
        }
        self.logical_available = false;
        self.canonical_hierarchy_stamp = None;
        self.canonical_hierarchy_needs_reconciliation = false;
        self.logical_records.clear();
        self.logical_index_by_anchor.clear();
        self.logical_occurrences = Default::default();
        self.logical_children_by_parent.clear();
        self.visibility_overrides.clear();
    }

    /// Clear the previous activation, including transient intent.
    pub(crate) fn clear_logical_hierarchy(&mut self) {
        self.clear_logical_projection();
        self.logical_authority = false;
        self.visibility_scopes.clear();
        self.visibility_sequence = 0;
    }

    /// Failed extraction is not evidence of deletion. Stop authorizing targets
    /// from this projection but keep same-activation scope intent pending.
    pub(crate) fn mark_logical_hierarchy_unavailable(&mut self, generation: u64) {
        if self.active_activation_generation != Some(generation) {
            self.clear_logical_hierarchy();
            self.active_activation_generation = Some(generation);
        }
        if !self.logical_authority || self.logical_available {
            // Legacy mappings must not authorize stale targets either.
            self.logical_authority = true;
            self.clear_logical_projection();
            self.published_revision = self.published_revision.saturating_add(1);
        }
        self.published_activation_generation = None;
    }

    pub(super) fn logical_candidate_changed(&self, candidate: &LogicalHierarchyCandidate) -> bool {
        !self.logical_hierarchy_available()
            || self.logical_records != candidate.records
            || self.logical_occurrences != candidate.forest
    }

    /// Selection may remain pending while a branch is unresolved. A collapsed
    /// known wrapper is not a displayed selection target; its visibility scope
    /// is retained separately. No pending target authorizes a new command.
    pub(crate) fn retains_logical_selection(&self, anchor: &SceneAnchor) -> bool {
        self.contains_logical_anchor(anchor)
            || (self.logical_authority
                && (!self.logical_available || self.logical_occurrences.absence_unknown(anchor)))
    }

    /// Replace logical authority, including a valid empty namespace. Only
    /// surviving identities in the same activation retain transient intent.
    pub(crate) fn install_logical_hierarchy(
        &mut self,
        candidate: LogicalHierarchyCandidate,
        activation_generation: u64,
    ) -> CurrentHierarchyProjection {
        if self.active_activation_generation != Some(activation_generation) {
            self.clear_logical_hierarchy();
            self.active_activation_generation = Some(activation_generation);
        }
        if !self.logical_candidate_changed(&candidate) {
            return self.prim_projection();
        }
        self.canonical_hierarchy_stamp = None;
        self.canonical_hierarchy_needs_reconciliation = false;
        let LogicalHierarchyCandidate { records, forest } = candidate;
        let logical_index_by_anchor: HashMap<SceneAnchor, usize> = records
            .iter()
            .enumerate()
            .map(|(index, record)| (record.anchor.clone(), index))
            .collect();
        self.visibility_scopes.retain(|anchor, _| {
            forest.occurrences.contains_key(anchor) || forest.absence_unknown(anchor)
        });
        // Prune obsolete resident mappings; an old ECS entity cannot authorize
        // a deleted logical command target. Transparent support entities can
        // be rebound independently when the renderer admits them.
        let obsolete: Vec<_> = self
            .by_entity
            .iter()
            .filter(|(_, anchor)| !forest.occurrences.contains_key(*anchor))
            .map(|(&entity, _)| entity)
            .collect();
        for entity in obsolete {
            self.evict_resident_entity(entity);
        }
        self.logical_records = records;
        self.logical_index_by_anchor = logical_index_by_anchor;
        self.logical_authority = true;
        self.logical_available = true;
        let mut logical_children_by_parent: HashMap<SceneAnchor, Vec<SceneAnchor>> = HashMap::new();
        for (anchor, row) in &forest.occurrences {
            if let Some(parent) = row.parent.as_ref() {
                logical_children_by_parent
                    .entry(parent.clone())
                    .or_default()
                    .push(anchor.clone());
            }
        }
        self.logical_occurrences = forest;
        self.logical_children_by_parent = logical_children_by_parent;
        self.recompute_visibility_overrides();
        self.nodes = self
            .logical_records
            .iter()
            .map(|record| {
                record.to_prim_read_model(self.visibility_overrides.get(&record.anchor).copied())
            })
            .collect();
        self.node_index_by_anchor = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.anchor.clone(), index))
            .collect();
        self.visual_unload_rows.clear();
        self.dense = DenseSceneIndex::from_nodes(&self.nodes, &self.by_anchor);
        self.published_revision = self.published_revision.saturating_add(1);
        self.published_activation_generation = Some(activation_generation);
        self.initialized = true;
        self.derived_dirty = false;
        self.reconcile = Default::default();
        self.prim_projection()
    }

    /// Path-only semantic targets can address qualified collapsed support prims,
    /// but never a missing occurrence or a failed candidate.
    pub(crate) fn accepts_logical_prim_path(&self, path: &str) -> bool {
        !self.logical_authority
            || (self.logical_available
                && self
                    .logical_occurrences
                    .occurrences
                    .contains_key(&SceneAnchor::active_session(path)))
    }

    pub(crate) fn contains_logical_anchor(&self, anchor: &SceneAnchor) -> bool {
        if self.logical_authority {
            self.logical_available
                && (self.logical_index_by_anchor.contains_key(anchor)
                    || self.is_point_target(anchor))
        } else {
            self.dense.by_anchor.contains_key(anchor) || self.by_anchor.contains_key(anchor)
        }
    }

    /// Returns the complete logical occurrence subtree rooted at `target`,
    /// including collapsed transparent nodes, or `None` if completeness cannot
    /// be proved (for example non-canonical hierarchy, unknown children, point
    /// targets, or exceeded traversal budget).
    pub(crate) fn complete_logical_scope(
        &self,
        target: &SceneAnchor,
    ) -> Option<Vec<LogicalScopeOccurrence>> {
        if self.is_point_target(target) || !self.contains_logical_anchor(target) {
            return None;
        }
        if self.logical_authority {
            if !self.logical_available || !self.logical_occurrences.canonical {
                return None;
            }
            let occurrences = &self.logical_occurrences.occurrences;
            if occurrences.get(target)?.children_unknown {
                return None;
            }
            let mut scope = Vec::new();
            let mut stack = vec![target];
            let mut visited = HashSet::new();
            while let Some(anchor) = stack.pop() {
                if !visited.insert(anchor) {
                    continue;
                }
                if visited.len() > MAX_COMPLETE_SCOPE_OCCURRENCES {
                    return None;
                }
                if occurrences.get(anchor)?.children_unknown {
                    return None;
                }
                let children = self
                    .logical_children_by_parent
                    .get(anchor)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let has_logical_children = !children.is_empty();
                let has_geometry_ref = self
                    .logical_index_by_anchor
                    .get(anchor)
                    .and_then(|&index| self.logical_records.get(index))
                    .is_some_and(|record| record.geometry_ref.is_some());
                let requires_geometry = !has_logical_children || has_geometry_ref;
                scope.push(LogicalScopeOccurrence {
                    anchor: anchor.clone(),
                    has_logical_children,
                    requires_geometry,
                });
                stack.extend(children.iter());
            }
            return Some(scope);
        }
        let &root_index = self.dense.by_anchor.get(target)?;
        let mut scope = Vec::new();
        let mut stack = vec![root_index];
        while let Some(index) = stack.pop() {
            if scope.len() >= MAX_COMPLETE_SCOPE_OCCURRENCES {
                return None;
            }
            let node = self.dense.node(index)?;
            let children = self.dense.children(Some(index));
            let has_logical_children = !children.is_empty();
            scope.push(LogicalScopeOccurrence {
                anchor: node.anchor.clone(),
                has_logical_children,
                requires_geometry: !has_logical_children,
            });
            stack.extend_from_slice(children);
        }
        (!scope.is_empty()).then_some(scope)
    }

    /// Exact occurrence roots, independent of the displayed provider and residency.
    pub(crate) fn presentation_roots(&self) -> Option<Vec<SceneAnchor>> {
        if self.logical_authority {
            if !self.logical_available {
                return None;
            }
            Some(
                self.logical_occurrences
                    .occurrences
                    .iter()
                    .filter(|(_, occurrence)| occurrence.parent.is_none())
                    .map(|(anchor, _)| anchor.clone())
                    .collect(),
            )
        } else {
            Some(
                self.dense
                    .nodes
                    .iter()
                    .filter(|node| node.parent.is_none())
                    .map(|node| node.anchor.clone())
                    .collect(),
            )
        }
    }

    pub(crate) fn presentation_visibility_roots_ready(&self) -> bool {
        if self.logical_authority {
            self.logical_available && !self.logical_occurrences.occurrences.is_empty()
        } else {
            !self.dense.nodes.is_empty()
        }
    }

    /// Shared cheap scope predicate: publication and mutation cannot disagree
    /// about unsupported packed point occurrences or missing logical targets.
    pub(crate) fn presentation_visibility_scope_ready(&self, targets: &[SceneAnchor]) -> bool {
        !targets.is_empty()
            && targets
                .iter()
                .all(|target| self.presentation_visibility_target_ready(target))
    }

    fn presentation_visibility_target_ready(&self, target: &SceneAnchor) -> bool {
        self.contains_logical_anchor(target)
            && !self.is_point_target(target)
            && (!self.logical_authority
                || (self.logical_available
                    && self.logical_occurrences.occurrences.contains_key(target)))
    }

    /// Apply validated visibility scopes in order, preserving the existing
    /// last-command-wins semantics for unloaded logical descendants.
    pub(crate) fn apply_presentation_visibility(&mut self, scopes: &[(SceneAnchor, bool)]) -> bool {
        if scopes.is_empty()
            || scopes
                .iter()
                .any(|(target, _)| !self.presentation_visibility_target_ready(target))
        {
            return false;
        }
        if self.logical_authority {
            for (target, visible) in scopes {
                self.record_visibility_scope(target, *visible);
            }
            self.refresh_scoped_visibility();
        } else {
            for (target, visible) in scopes {
                self.set_logical_subtree_visibility(target, *visible);
            }
        }
        true
    }

    pub(crate) fn visibility_override(&self, anchor: &SceneAnchor) -> Option<bool> {
        self.visibility_overrides.get(anchor).copied()
    }

    /// Effective visibility for a qualified occurrence, including authored state.
    pub(crate) fn logical_visibility(&self, anchor: &SceneAnchor) -> Option<bool> {
        let occurrence = self.logical_occurrences.occurrences.get(anchor)?;
        Some(
            self.visibility_override(anchor)
                .unwrap_or(occurrence.authored_visible),
        )
    }

    fn recompute_visibility_overrides(&mut self) {
        self.visibility_overrides.clear();
        // The parent forest is validated by the logical builder. Memoize each
        // ancestor result so a deep hierarchy is processed once per row.
        let mut effective: HashMap<SceneAnchor, Option<(u64, bool)>> = HashMap::new();
        let occurrences = &self.logical_occurrences.occurrences;
        for root in occurrences.keys() {
            let mut chain = Vec::new();
            let mut next = Some(root);
            while let Some(anchor) = next {
                if effective.contains_key(anchor) || chain.len() >= occurrences.len() {
                    break;
                }
                let Some(occurrence) = occurrences.get(anchor) else {
                    break;
                };
                chain.push(anchor.clone());
                next = occurrence.parent.as_ref();
            }
            let mut inherited = next.and_then(|anchor| effective.get(anchor).copied().flatten());
            for anchor in chain.into_iter().rev() {
                if let Some(&scope) = self.visibility_scopes.get(&anchor)
                    && inherited.is_none_or(|previous| scope.0 >= previous.0)
                {
                    inherited = Some(scope);
                }
                effective.insert(anchor, inherited);
            }
        }
        self.visibility_overrides = effective
            .into_iter()
            .filter_map(|(anchor, scope)| scope.map(|(_, visible)| (anchor, visible)))
            .collect();
    }

    /// Record a subtree command even when some descendants are not yet known.
    /// Overlapping commands preserve the existing last-command-wins behavior.
    pub(crate) fn set_logical_subtree_visibility(
        &mut self,
        root: &SceneAnchor,
        visible: bool,
    ) -> bool {
        if !self.contains_logical_anchor(root) {
            return false;
        }
        if self.logical_authority && self.logical_index_by_anchor.contains_key(root) {
            self.record_visibility_scope(root, visible);
            self.refresh_scoped_visibility();
        } else {
            // Legacy/point-instance targets retain their established behavior.
            self.visibility_sequence = self.visibility_sequence.saturating_add(1);
            let mut affected = self.dense.subtree_anchors(root);
            if affected.is_empty() {
                affected.push(root.clone());
            }
            for anchor in affected {
                self.visibility_overrides.insert(anchor.clone(), visible);
                self.dense.set_visibility(&anchor, visible);
                if let Some(&index) = self.node_index_by_anchor.get(&anchor)
                    && let Some(node) = self.nodes.get_mut(index)
                {
                    node.visible = visible;
                }
            }
        }
        true
    }

    fn record_visibility_scope(&mut self, root: &SceneAnchor, visible: bool) {
        self.visibility_sequence = self.visibility_sequence.saturating_add(1);
        self.visibility_scopes
            .insert(root.clone(), (self.visibility_sequence, visible));
    }

    fn refresh_scoped_visibility(&mut self) {
        self.recompute_visibility_overrides();
        for record in &self.logical_records {
            let effective = self
                .visibility_overrides
                .get(&record.anchor)
                .copied()
                .unwrap_or(record.authored_visible);
            self.dense.set_visibility(&record.anchor, effective);
            if let Some(&index) = self.node_index_by_anchor.get(&record.anchor)
                && let Some(node) = self.nodes.get_mut(index)
            {
                node.visible = effective;
            }
        }
    }

    pub(crate) fn set_logical_prim_paths_visibility(&mut self, paths: &[String], visible: bool) {
        if self.logical_authority {
            if !self.logical_available {
                return;
            }
            for path in paths {
                let anchor = SceneAnchor::active_session(path.clone());
                if self.logical_occurrences.occurrences.contains_key(&anchor) {
                    self.record_visibility_scope(&anchor, visible);
                }
            }
            self.refresh_scoped_visibility();
            return;
        }
        let anchors: Vec<SceneAnchor> = paths
            .iter()
            .flat_map(|path| self.dense.anchors_for_prim_path(path))
            .collect();
        for anchor in anchors {
            self.set_logical_subtree_visibility(&anchor, visible);
        }
    }

    /// Remove residency, never the canonical namespace or its scoped intents.
    pub(crate) fn evict_resident_entity(&mut self, entity: Entity) {
        self.parent_by_entity.remove(&entity);
        self.transparent_by_entity.remove(&entity);
        self.dense.unbind_entity(entity);
        if let Some(anchor) = self.by_entity.remove(&entity) {
            self.occurrence_index.remove(&anchor.prim_path, entity);
            if self.by_anchor.get(&anchor) == Some(&entity) {
                self.resident_binding_revision = self.resident_binding_revision.wrapping_add(1);
                self.by_anchor.remove(&anchor);
                if let Some(replacement) = self
                    .occurrence_index
                    .resolve(&anchor.prim_path)
                    .iter()
                    .copied()
                    .find(|candidate| self.by_entity.get(candidate) == Some(&anchor))
                {
                    self.by_anchor.insert(anchor.clone(), replacement);
                    self.dense.bind_entity(&anchor, replacement);
                }
            }
        }
    }

    pub(super) fn bind_resident_entities_to_logical(
        &mut self,
        entities: impl IntoIterator<Item = (Entity, String, bool)>,
    ) -> (Vec<(Entity, bool)>, Vec<Entity>) {
        let mut pending_visibility = Vec::new();
        let mut unmapped = Vec::new();
        for (entity, prim_path, transparent) in entities {
            let anchor = SceneAnchor::active_session(prim_path);
            if !self.logical_occurrences.occurrences.contains_key(&anchor) {
                self.evict_resident_entity(entity);
                unmapped.push(entity);
                continue;
            }
            if self
                .by_entity
                .get(&entity)
                .is_some_and(|previous| previous != &anchor)
            {
                self.evict_resident_entity(entity);
            }
            let representative = *self.by_anchor.entry(anchor.clone()).or_insert_with(|| {
                self.resident_binding_revision = self.resident_binding_revision.wrapping_add(1);
                entity
            });
            if self.by_entity.insert(entity, anchor.clone()).is_none() {
                self.occurrence_index.insert(&anchor.prim_path, entity);
            }
            self.transparent_by_entity.insert(entity, transparent);
            self.dense.bind_entity(&anchor, representative);
            if let Some(visible) = self.visibility_override(&anchor) {
                pending_visibility.push((entity, visible));
            }
        }
        (pending_visibility, unmapped)
    }

    pub(crate) fn resident_visibility_intents(&self) -> Vec<(Entity, bool)> {
        self.by_entity
            .iter()
            .filter_map(|(&entity, anchor)| {
                self.visibility_override(anchor)
                    .map(|visible| (entity, visible))
            })
            .collect()
    }

    pub(crate) fn prim_projection(&self) -> CurrentHierarchyProjection {
        if self.logical_authority && !self.logical_available {
            return CurrentHierarchyProjection::empty(viewport_protocol::HierarchySource::Prim, 0);
        }
        if self.logical_authority || self.visual_unload_rows.is_empty() {
            return CurrentHierarchyProjection::from_prim_nodes(
                &self.nodes,
                self.published_revision,
            );
        }
        CurrentHierarchyProjection::from_prim_nodes(&self.logical_nodes(), self.published_revision)
    }

    pub(crate) fn has_published_nodes(&self) -> bool {
        !self.dense.nodes.is_empty()
    }

    /// Snapshot logical rows before an automatic visual-only payload unload.
    /// Scene and selection resolution still use live entities when available.
    pub(crate) fn retain_visual_unload_rows(&mut self, roots: &[String]) {
        for node in &self.nodes {
            if roots.iter().any(|root| {
                node.anchor
                    .prim_path
                    .strip_prefix(root)
                    .is_some_and(|tail| tail.starts_with('/'))
            }) {
                self.visual_unload_rows
                    .insert(node.anchor.clone(), node.clone());
            }
        }
    }

    pub(crate) fn clear_visual_unload_rows(&mut self) {
        if !self.visual_unload_rows.is_empty() {
            self.visual_unload_rows.clear();
            self.derived_dirty = true;
        }
    }

    fn logical_nodes(&self) -> Vec<viewport_protocol::PrimNodeReadModel> {
        let mut by_anchor: std::collections::HashMap<_, _> = self
            .visual_unload_rows
            .values()
            .map(|row| (row.anchor.clone(), row.clone()))
            .collect();
        for node in &self.nodes {
            by_anchor.insert(node.anchor.clone(), node.clone());
        }
        for row in by_anchor.values_mut() {
            row.has_children = false;
        }
        let parents: Vec<_> = by_anchor
            .values()
            .filter_map(|row| row.parent.clone())
            .collect();
        for parent in parents {
            if let Some(row) = by_anchor.get_mut(&parent) {
                row.has_children = true;
            }
        }
        let mut rows: Vec<_> = by_anchor.into_values().collect();
        rows.sort_unstable_by(|a, b| a.anchor.cmp(&b.anchor));
        rows
    }

    pub(super) fn rebuild_logical_dense(&mut self) {
        if self.visual_unload_rows.is_empty() {
            self.dense = DenseSceneIndex::from_nodes(&self.nodes, &self.by_anchor);
        } else {
            self.dense = DenseSceneIndex::from_nodes(&self.logical_nodes(), &self.by_anchor);
        }
    }

    /// Returns the bounded initial tree payload. Descendants stay in the
    /// authoritative server index and are requested by the client when a
    /// parent is expanded.
    pub(crate) fn roots_read_model(&self) -> SceneReadModel {
        let page = self.children_page(None, 0, DEFAULT_SCENE_PAGE_SIZE);
        SceneReadModel {
            prims: page.nodes,
            total_prims: self.dense.nodes.len() as u32,
            total_roots: page.total,
            root_page_size: page.page_size,
        }
    }

    pub(crate) fn children_page(
        &self,
        parent: Option<&SceneAnchor>,
        page: u32,
        page_size: u32,
    ) -> SceneChildrenPage {
        let page_size = if page_size == 0 {
            DEFAULT_SCENE_PAGE_SIZE
        } else {
            page_size.min(MAX_SCENE_PAGE_SIZE)
        };
        let children = match parent {
            Some(parent) => self
                .dense
                .by_anchor
                .get(parent)
                .map(|index| self.dense.children(Some(*index)))
                .unwrap_or_default(),
            None => self.dense.children(None),
        };
        let total = children.len() as u32;
        let start = (page as usize).saturating_mul(page_size as usize);
        let page_nodes = children
            .into_iter()
            .skip(start)
            .take(page_size as usize)
            .filter_map(|index| self.dense.protocol_node(*index))
            .collect();

        SceneChildrenPage {
            parent: parent.cloned(),
            page,
            page_size,
            total,
            nodes: page_nodes,
        }
    }

    pub(crate) fn search_match_for_path(&self, prim_path: &str) -> Option<SceneSearchMatch> {
        let node_index = self.dense.by_path.get(prim_path)?.first().copied()?;
        let node = self.dense.node(node_index)?;
        let mut ancestry = Vec::new();
        let mut current = Some(node_index);
        while let Some(index) = current {
            let node = self.dense.node(index)?;
            ancestry.push(index);
            current = node.parent;
        }

        let reveal_pages = ancestry
            .into_iter()
            .rev()
            .filter_map(|index| {
                let node = self.dense.node(index)?;
                Some(ScenePageReference {
                    parent: node
                        .parent
                        .and_then(|parent| self.dense.node(parent))
                        .map(|node| node.anchor.clone()),
                    page: (node.sibling_index as u32) / DEFAULT_SCENE_PAGE_SIZE,
                })
            })
            .collect();

        Some(SceneSearchMatch {
            anchor: node.anchor.clone(),
            parent: node
                .parent
                .and_then(|parent| self.dense.node(parent))
                .map(|node| node.anchor.clone()),
            label: node.label.clone(),
            breadcrumb: node.anchor.prim_path.clone(),
            visible: node.visible,
            has_children: node.has_children,
            movable_import_root: node.movable_import_root,
            reveal_pages,
        })
    }
}
