//! Intent-scoped hover membership and bounded repair of the live hierarchy.
//!
//! The ECS hierarchy remains authoritative. This owner remembers only derived
//! discoveries, the current traversal path and incremental cleanup progress.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};

use bevy::ecs::hierarchy::ChildOf;
use bevy::prelude::*;

use super::super::projection::{CursorStep, HierarchyCursor, advance_cursor};
use super::{MAX_PRESENTATION_ENTITIES_PER_UPDATE, SelectionColorOverrideState};

#[derive(Debug, Clone, Copy)]
pub(super) struct HoverNode {
    intent: u64,
    pass: u64,
}

#[derive(Debug, Clone)]
pub(super) struct HoverDiscovery {
    stack: Vec<HierarchyCursor>,
    remaining_roots: VecDeque<Entity>,
    visited: HashSet<Entity>,
    // Index of the live traversal stack, not a hierarchy copy. Parent-change
    // notifications can invalidate one suffix in expected O(1) time.
    path: HashMap<Entity, usize>,
    discard_from: Option<usize>,
    topology_revision: u64,
    cleanup_needed: bool,
}

impl HoverDiscovery {
    fn new(roots: &BTreeSet<Entity>, topology_revision: u64, cleanup_needed: bool) -> Self {
        let mut remaining_roots: VecDeque<_> = roots.iter().copied().collect();
        let root = remaining_roots.pop_front();
        Self {
            stack: root.into_iter().map(HierarchyCursor::new).collect(),
            remaining_roots,
            visited: HashSet::new(),
            path: root.into_iter().map(|entity| (entity, 0)).collect(),
            discard_from: None,
            topology_revision,
            cleanup_needed,
        }
    }

    fn invalidate_path(&mut self, entity: Entity) {
        if let Some(&index) = self.path.get(&entity)
            && index != 0
        {
            // Reparenting the hover root itself does not change its subtree.
            // Never descend an obsolete branch after a path edge changed.
            self.discard_from = Some(self.discard_from.map_or(index, |old| old.min(index)));
        }
    }

    fn remove_path_entry(&mut self, entity: Entity, index: usize) {
        // Defensive handling of duplicate cursor frames: preserve an earlier
        // index if the shared traversal's visited guard rejects the duplicate.
        if self.path.get(&entity) == Some(&index) {
            self.path.remove(&entity);
        }
    }

    fn advance(&mut self, hierarchy: &Query<(Option<&Children>, Option<&Mesh3d>)>) -> CursorStep {
        if let Some(keep) = self.discard_from {
            if self.stack.len() > keep {
                if let Some(cursor) = self.stack.pop() {
                    self.remove_path_entry(cursor.entity(), self.stack.len());
                }
                // Each discarded frame consumes one ordinary discovery step.
                return CursorStep::Progress;
            }
            self.discard_from = None;
        }
        if self.stack.is_empty()
            && let Some(root) = self.remaining_roots.pop_front()
        {
            self.stack.push(HierarchyCursor::new(root));
            self.path.insert(root, 0);
        }
        let before = self.stack.len();
        let previous = self.stack.last().map(HierarchyCursor::entity);
        let step = advance_cursor(&mut self.stack, &mut self.visited, hierarchy);
        if self.stack.len() > before {
            if let Some(cursor) = self.stack.last() {
                self.path.entry(cursor.entity()).or_insert(before);
            }
        } else if self.stack.len() < before
            && let Some(entity) = previous
        {
            self.remove_path_entry(entity, self.stack.len());
        }
        step
    }
}

#[derive(Debug, Clone, Copy)]
struct HoverAncestry {
    entity: Entity,
    next: Entity,
    topology_revision: u64,
}

/// A completed traversal is exact only at an unchanged topology revision.
/// Otherwise validate unseen nodes against live parents in bounded slices.
#[derive(Debug, Clone, Default)]
pub(super) struct HoverCleanup {
    cursor: Option<Entity>,
    completed_revision: Option<u64>,
    ancestry: Option<HoverAncestry>,
}

impl SelectionColorOverrideState {
    pub(super) fn is_hovered(&self, entity: Entity) -> bool {
        self.hovered_meshes.get(&entity) == Some(&self.hover_generation)
    }

    pub(super) fn retire_stale_hover(&mut self, entity: Entity) {
        if !self.is_hovered(entity) {
            self.hovered_meshes.remove(&entity);
        }
    }

    /// Topology repair never changes the intent generation. Notifications
    /// outside the currently resolved root and its discovered subtree have
    /// no effect. A change beneath an undiscovered node is read live when
    /// discovery reaches that node.
    pub(in crate::viewport::navigation::selection) fn note_hover_mesh(&mut self, entity: Entity) {
        self.note_hover_topology(entity, None);
    }

    pub(in crate::viewport::navigation::selection) fn note_hover_parent(
        &mut self,
        entity: Entity,
        parent: Option<Entity>,
    ) {
        if let Some(discovery) = self.hover_discovery.as_mut() {
            discovery.invalidate_path(entity);
        }
        self.note_hover_topology(entity, parent);
    }

    fn note_hover_topology(&mut self, entity: Entity, parent: Option<Entity>) {
        self.hover_topology_notifications = self.hover_topology_notifications.saturating_add(1);
        let relevant = |entity| {
            self.hover_roots.contains(&entity)
                || self
                    .hover_discovery
                    .as_ref()
                    .is_some_and(|discovery| discovery.path.contains_key(&entity))
                || self
                    .hover_nodes
                    .get(&entity)
                    .is_some_and(|node| node.intent == self.hover_generation)
        };
        if !self.hover_roots.is_empty() && (relevant(entity) || parent.is_some_and(relevant)) {
            self.hover_topology_revision = self.hover_topology_revision.wrapping_add(1);
            self.hover_topology_relevant = self.hover_topology_relevant.saturating_add(1);
            self.hover_topology_dirty = true;
        }
    }

    fn start_hover_pass(&mut self) {
        self.hover_pass = self.hover_pass.wrapping_add(1);
        self.hover_topology_dirty = false;
        self.hover_discovery = (!self.hover_roots.is_empty()).then(|| {
            HoverDiscovery::new(
                &self.hover_roots,
                self.hover_topology_revision,
                !self.hover_nodes.is_empty(),
            )
        });
    }

    fn observe_hover_node(&mut self, entity: Entity, mesh_present: bool, priority: bool) {
        self.hover_nodes.insert(
            entity,
            HoverNode {
                intent: self.hover_generation,
                pass: self.hover_pass,
            },
        );
        if mesh_present {
            if self.hovered_meshes.insert(entity, self.hover_generation)
                != Some(self.hover_generation)
            {
                if priority {
                    self.priority_hover = Some(entity);
                } else {
                    self.enqueue(entity);
                }
            }
        } else if self.hovered_meshes.remove(&entity).is_some() {
            self.enqueue(entity);
        }
    }

    fn forget_hover_node(&mut self, entity: Entity) {
        self.hover_nodes.remove(&entity);
        if self.hovered_meshes.remove(&entity).is_some() {
            self.enqueue(entity);
        }
    }

    pub(super) fn prepare_hover(
        &mut self,
        roots: BTreeSet<Entity>,
        stage_changed: bool,
        hierarchy: &Query<(Option<&Children>, Option<&Mesh3d>)>,
        parents: &Query<&ChildOf>,
    ) {
        let mut budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
        if stage_changed || self.hover_roots != roots {
            self.hover_roots = roots;
            self.hover_generation = self.hover_generation.wrapping_add(1);
            self.priority_hover = None;
            self.hover_cleanup = None;
            self.start_hover_pass();
            self.refresh.request_hover();
            if let Some(root) = self.hover_roots.first().copied() {
                // Directly hovered meshes respond before bulk discovery or
                // a full selected/old-hover reconciliation backlog.
                let mesh_present = hierarchy.get(root).is_ok_and(|(_, mesh)| mesh.is_some());
                self.observe_hover_node(root, mesh_present, true);
                self.last_work.hover_discovery_steps += 1;
                budget -= 1;
            } else if !self.hover_nodes.is_empty() {
                self.hover_cleanup = Some(HoverCleanup::default());
            }
        }
        while budget > 0 {
            if let Some(discovery) = self.hover_discovery.as_mut() {
                let step = discovery.advance(hierarchy);
                budget -= 1;
                self.last_work.hover_discovery_steps += 1;
                match step {
                    CursorStep::Finished => {
                        let cleanup_needed = discovery.cleanup_needed;
                        let completed_revision = discovery.topology_revision;
                        self.hover_discovery = None;
                        if cleanup_needed {
                            self.hover_cleanup = Some(HoverCleanup {
                                completed_revision: Some(completed_revision),
                                ..Default::default()
                            });
                        }
                    }
                    CursorStep::Progress => {}
                    CursorStep::Entity {
                        entity,
                        mesh_present,
                    } => {
                        self.observe_hover_node(entity, mesh_present, false);
                    }
                }
            } else if let Some(mut cleanup) = self.hover_cleanup.take() {
                budget -= 1;
                let pending = self.advance_hover_cleanup(&mut cleanup, hierarchy, parents);
                if pending {
                    self.hover_cleanup = Some(cleanup);
                }
            } else if self.hover_topology_dirty && !self.hover_roots.is_empty() {
                // Coalesce a follow-up pass, never rewind the running pass.
                self.start_hover_pass();
            } else {
                break;
            }
        }
        self.last_work.hover_steps = MAX_PRESENTATION_ENTITIES_PER_UPDATE - budget;
    }

    fn advance_hover_cleanup(
        &mut self,
        cleanup: &mut HoverCleanup,
        hierarchy: &Query<(Option<&Children>, Option<&Mesh3d>)>,
        parents: &Query<&ChildOf>,
    ) -> bool {
        if let Some(mut ancestry) = cleanup.ancestry.take() {
            self.last_work.hover_ancestry_steps += 1;
            if ancestry.topology_revision != self.hover_topology_revision {
                // A related change invalidates this partial proof, not the
                // whole cleanup cursor. The coalesced follow-up will retry it.
                return true;
            }
            if self.hover_roots.contains(&ancestry.next) {
                if let Ok((_, mesh)) = hierarchy.get(ancestry.entity) {
                    self.observe_hover_node(ancestry.entity, mesh.is_some(), false);
                } else {
                    self.forget_hover_node(ancestry.entity);
                }
            } else if let Ok(parent) = parents.get(ancestry.next) {
                ancestry.next = parent.0;
                cleanup.ancestry = Some(ancestry);
            } else {
                self.forget_hover_node(ancestry.entity);
            }
            return true;
        }
        self.last_work.hover_cleanup_steps += 1;
        let next = match cleanup.cursor {
            Some(cursor) => self.hover_nodes.range((Excluded(cursor), Unbounded)).next(),
            None => self.hover_nodes.first_key_value(),
        }
        .map(|(entity, node)| (*entity, *node));
        let Some((entity, node)) = next else {
            return false;
        };
        cleanup.cursor = Some(entity);
        if node.intent != self.hover_generation {
            self.forget_hover_node(entity);
        } else if node.pass != self.hover_pass {
            if cleanup.completed_revision == Some(self.hover_topology_revision) {
                // An unchanged traversal proves absence without walking every
                // ancestor. During topology churn only live ancestry can do so.
                self.forget_hover_node(entity);
            } else {
                cleanup.ancestry = Some(HoverAncestry {
                    entity,
                    next: entity,
                    topology_revision: self.hover_topology_revision,
                });
            }
        }
        true
    }
}
