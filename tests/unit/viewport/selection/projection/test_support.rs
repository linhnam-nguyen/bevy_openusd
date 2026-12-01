//! Test-only helpers attached to the owning production module.
use super::*;

impl SelectedRenderableProjection {
    pub(crate) fn is_pending(&self) -> bool {
        !self.pending_targets.is_empty()
            || !self.pending_removals.is_empty()
            || !self.pending_bounds.is_empty()
            || self.pending_topology.is_some()
            || !self.topology_queue.is_empty()
    }

    pub(crate) fn pending_hierarchy_depth(&self) -> usize {
        self.pending_targets
            .iter()
            .map(|work| work.stack.len())
            .sum()
    }

    pub(crate) fn pending_topology_count(&self) -> usize {
        self.topology_queue.len() + usize::from(self.pending_topology.is_some())
    }

    pub(crate) fn last_cursor_work(&self) -> usize {
        self.last_cursor_work
    }

    pub(crate) fn last_topology_work(&self) -> usize {
        self.last_topology_work
    }

    pub(crate) fn target_order_len(&self, target: &SceneAnchor) -> usize {
        self.target_renderable_order
            .get(target)
            .map_or(0, EntityOrder::len)
    }
}

#[test]
fn explicit_outline_groups_follow_current_occurrence_membership() {
    use super::membership::{add_target_renderable, remove_target_renderable};

    let mut projection = SelectedRenderableProjection::default();
    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let other = world.spawn_empty().id();
    let parent = SceneAnchor::active_session("/World/A");
    let nested = SceneAnchor::active_session("/World/A/Child");
    let sibling = SceneAnchor::active_session("/World/B");

    assert!(add_target_renderable(&mut projection, &parent, first));
    assert!(add_target_renderable(&mut projection, &parent, second));
    assert!(add_target_renderable(&mut projection, &sibling, other));
    assert_eq!(
        projection.outline_groups(first).collect::<Vec<_>>(),
        vec![&parent]
    );
    assert_eq!(
        projection.outline_groups(second).collect::<Vec<_>>(),
        vec![&parent]
    );
    assert_eq!(
        projection.outline_groups(other).collect::<Vec<_>>(),
        vec![&sibling]
    );

    projection.added_renderables.clear();
    projection.changed_renderables.clear();
    assert!(add_target_renderable(&mut projection, &nested, first));
    assert!(projection.added_renderables().is_empty());
    assert_eq!(projection.changed_renderables(), &HashSet::from([first]));
    assert_eq!(
        projection.outline_groups(first).collect::<HashSet<_>>(),
        HashSet::from([&parent, &nested])
    );

    projection.changed_renderables.clear();
    assert!(remove_target_renderable(&mut projection, &nested, first));
    assert!(projection.removed_renderables().is_empty());
    assert_eq!(projection.changed_renderables(), &HashSet::from([first]));
    assert_eq!(
        projection.outline_groups(first).collect::<Vec<_>>(),
        vec![&parent]
    );

    assert!(remove_target_renderable(&mut projection, &parent, first));
    assert_eq!(projection.outline_groups(first).next(), None);
    assert_eq!(
        projection.outline_groups(second).collect::<Vec<_>>(),
        vec![&parent]
    );
    assert_eq!(
        projection.outline_groups(other).collect::<Vec<_>>(),
        vec![&sibling]
    );
}

#[test]
fn reselected_group_survives_its_old_pending_removal() {
    use super::membership::{add_target_renderable, advance_pending_removals};

    let mut projection = SelectedRenderableProjection::default();
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let target = SceneAnchor::active_session("/World/Group");
    assert!(add_target_renderable(&mut projection, &target, entity));

    let old_members = projection.target_renderables.remove(&target).unwrap();
    projection.target_renderable_order.remove(&target);
    projection.pending_removals.push(PendingTargetRemoval {
        target: target.clone(),
        entities: old_members.into_iter(),
    });
    assert_eq!(projection.outline_groups(entity).next(), None);
    assert!(add_target_renderable(&mut projection, &target, entity));
    assert!(!advance_pending_removals(&mut projection, 256));
    assert_eq!(projection.renderable_refcounts.get(&entity), Some(&1));
    assert_eq!(
        projection.outline_groups(entity).collect::<Vec<_>>(),
        vec![&target]
    );
}
