//! Fair presentation work, independent of atomic geometric transactions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound::{Excluded, Unbounded};

use bevy::prelude::{ChildOf, Children, Entity, Mesh3d, Query};

#[derive(Debug, Default)]
pub(super) struct PendingSurfaceWork {
    // Monotonic insertion order plus reverse membership makes geometric
    // cancellation proportional to cancelled work, never to the backlog.
    order: BTreeMap<u128, Entity>,
    members: HashMap<Entity, u128>,
    next_order: u128,
    inserted: usize,
    removed: usize,
}

impl PendingSurfaceWork {
    pub(super) fn extend(&mut self, entities: impl IntoIterator<Item = Entity>) {
        for entity in entities {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.members.entry(entity) {
                let serial = self.next_order;
                // A 128-bit serial cannot wrap within a realistic renderer
                // lifetime. Reset it whenever no pending entry remains.
                self.next_order = self.next_order.wrapping_add(1);
                entry.insert(serial);
                self.order.insert(serial, entity);
                self.inserted = self.inserted.wrapping_add(1);
            }
        }
    }

    pub(super) fn remove(&mut self, entity: Entity) {
        if let Some(serial) = self.members.remove(&entity) {
            self.order.remove(&serial);
            self.removed = self.removed.wrapping_add(1);
            if self.order.is_empty() {
                self.next_order = 0;
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.removed = self.removed.wrapping_add(self.order.len());
        self.order.clear();
        self.members.clear();
        self.next_order = 0;
    }

    pub(super) fn totals(&self) -> (usize, usize) {
        (self.inserted, self.removed)
    }

    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn take(
        &mut self,
        geometry: BTreeSet<Entity>,
        budget: usize,
    ) -> Vec<(Entity, bool)> {
        // A geometry transaction cancels only its own queued entries. Even
        // one small membership change with a million pending presentation
        // items does not scan the remaining queue or leave stale tombstones.
        for entity in &geometry {
            if let Some(serial) = self.members.remove(entity) {
                self.order.remove(&serial);
                self.removed = self.removed.wrapping_add(1);
            }
        }
        let mut work: Vec<_> = geometry.into_iter().map(|entity| (entity, true)).collect();
        for _ in 0..budget.min(self.len()) {
            let Some((_, entity)) = self.order.pop_first() else {
                break;
            };
            self.members.remove(&entity);
            self.removed = self.removed.wrapping_add(1);
            work.push((entity, false));
        }
        if self.order.is_empty() {
            self.next_order = 0;
        }
        work
    }
}

/// A global presentation invalidation walks the current ordered membership,
/// not a newly allocated snapshot. Superseding changes never rewind an
/// unfinished pass. One additional pass covers entries already visited.
#[derive(Debug, Default)]
pub(super) struct SurfaceRefresh {
    cursor: Option<Entity>,
    running: bool,
    repeat: bool,
}

impl SurfaceRefresh {
    pub(super) fn request(&mut self) {
        if self.running {
            self.repeat = true;
        } else {
            self.running = true;
            self.cursor = None;
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn is_pending(&self) -> bool {
        self.running
    }

    fn advance_member(
        &mut self,
        active: &BTreeSet<Entity>,
        selected: Option<&BTreeSet<Entity>>,
    ) -> Option<Entity> {
        if !self.running {
            return None;
        }
        let next = next_member(active, selected, self.cursor);
        if let Some(entity) = next {
            self.cursor = Some(entity);
        } else {
            self.cursor = None;
            self.running = std::mem::take(&mut self.repeat);
        }
        next
    }

    pub(super) fn advance(
        &mut self,
        active: &BTreeSet<Entity>,
        selected: Option<&BTreeSet<Entity>>,
        pending: &mut PendingSurfaceWork,
        budget: usize,
    ) -> usize {
        let mut examined = 0;
        for _ in 0..budget {
            let Some(entity) = self.advance_member(active, selected) else {
                break;
            };
            pending.extend([entity]);
            examined += 1;
        }
        examined
    }

    /// Catch up a missed selection generation against the live ordered union.
    /// An intervening generation requests another pass without rewinding this
    /// one. New low-ordered entries cannot be lost or starve existing work.
    pub(super) fn advance_membership(
        &mut self,
        current: &mut BTreeSet<Entity>,
        desired: &BTreeSet<Entity>,
        pending: &mut PendingSurfaceWork,
        budget: usize,
    ) -> usize {
        let mut examined = 0;
        for _ in 0..budget {
            let Some(entity) = self.advance_member(current, Some(desired)) else {
                break;
            };
            examined += 1;
            let changed = if desired.contains(&entity) {
                current.insert(entity)
            } else {
                current.remove(&entity)
            };
            if changed {
                pending.extend([entity]);
            }
        }
        examined
    }
}

pub(super) fn next_member(
    active: &BTreeSet<Entity>,
    selected: Option<&BTreeSet<Entity>>,
    cursor: Option<Entity>,
) -> Option<Entity> {
    let next_active = next_entity(active, cursor);
    let next_selected = selected.and_then(|set| next_entity(set, cursor));
    match (next_active, next_selected) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn next_entity(set: &BTreeSet<Entity>, cursor: Option<Entity>) -> Option<Entity> {
    match cursor {
        Some(entity) => set.range((Excluded(entity), Unbounded)).next().copied(),
        None => set.first().copied(),
    }
}

/// Return a small exact hover set, or signal that the subtree should be
/// evaluated lazily. Neither a wide node nor a deep tree can allocate an
/// unbounded hover work list in a single update.
pub(super) fn bounded_hover_meshes(
    root: Option<Entity>,
    hierarchy: &Query<(Option<&Mesh3d>, Option<&Children>)>,
    budget: usize,
) -> (Option<HashSet<Entity>>, usize) {
    let mut stack: Vec<_> = root.into_iter().collect();
    let mut visited = 0;
    let mut meshes = HashSet::new();
    while let Some(entity) = stack.pop() {
        if visited == budget {
            return (None, visited);
        }
        visited += 1;
        if let Ok((mesh, children)) = hierarchy.get(entity) {
            if mesh.is_some() {
                meshes.insert(entity);
            }
            if let Some(children) = children {
                if children.len() > budget.saturating_sub(visited + stack.len()) {
                    return (None, visited);
                }
                stack.extend(children.iter());
            }
        }
    }
    (Some(meshes), visited)
}

/// Resume deep ancestry over multiple updates; each parent lookup consumes
/// one shared frame-budget step. The per-entity slice keeps neighboring
/// members moving even if a single hierarchy chain is unusually deep.
pub(super) fn advance_hover_ancestry(
    entity: Entity,
    root: Option<Entity>,
    revision: u64,
    parents: &Query<&ChildOf>,
    cursors: &mut HashMap<Entity, (u64, Entity)>,
    remaining: &mut usize,
) -> Option<bool> {
    let Some(root) = root else {
        cursors.remove(&entity);
        return Some(false);
    };
    if *remaining == 0 {
        return None;
    }
    let mut current = cursors
        .get(&entity)
        .filter(|(generation, _)| *generation == revision)
        .map_or(entity, |(_, next)| *next);
    for _ in 0..16.min(*remaining) {
        if current == root {
            cursors.remove(&entity);
            return Some(true);
        }
        *remaining -= 1;
        let Ok(parent) = parents.get(current) else {
            cursors.remove(&entity);
            return Some(false);
        };
        current = parent.0;
    }
    if current == root {
        cursors.remove(&entity);
        Some(true)
    } else {
        cursors.insert(entity, (revision, current));
        None
    }
}
