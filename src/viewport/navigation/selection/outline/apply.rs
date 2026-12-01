use bevy::mesh::MeshTag;
use bevy::prelude::*;

use super::{
    MAX_PRESENTATION_ENTITIES_PER_UPDATE, SelectedRenderableProjection, SelectionOutline,
    SelectionOutlineState,
};

pub(super) fn apply_pending_outline_work(
    state: &mut SelectionOutlineState,
    commands: &mut Commands,
    projection: &SelectedRenderableProjection,
    entities: &Query<(Option<&Mesh3d>, Option<&MeshTag>, Option<&SelectionOutline>)>,
) {
    let Some(mut work) = state.pending.take() else {
        return;
    };
    let enabled = work.key.boundary_enabled && !work.key.coarse;
    let mut budget = MAX_PRESENTATION_ENTITIES_PER_UPDATE;
    while budget > 0 && work.next_changed < work.changed.len() {
        let entity = work.changed[work.next_changed];
        work.next_changed += 1;
        budget -= 1;
        reconcile_entity(state, commands, entity, enabled, projection, entities);
    }
    if work.next_changed < work.changed.len() {
        state.pending = Some(work);
        return;
    }

    if work.reconcile_all {
        while budget > 0 {
            if work.reconcile_phase == 0 {
                let Some(entity) = state.applied_order.get(work.reconcile_offset) else {
                    work.reconcile_phase = 1;
                    work.reconcile_offset = 0;
                    continue;
                };
                budget -= 1;
                reconcile_entity(state, commands, entity, enabled, projection, entities);
                if state.applied_entities.contains_key(&entity) {
                    work.reconcile_offset += 1;
                }
                // A removal swap-moved another entity into this same offset.
            } else {
                if !enabled {
                    break;
                }
                let Some(entity) = state.desired_order.get(work.reconcile_offset) else {
                    break;
                };
                work.reconcile_offset += 1;
                budget -= 1;
                if !state.applied_entities.contains_key(&entity) {
                    reconcile_entity(state, commands, entity, enabled, projection, entities);
                }
            }
        }
        if work.reconcile_phase == 0
            || (enabled && work.reconcile_offset < state.desired_order.len())
        {
            state.pending = Some(work);
        }
    }
}

fn reconcile_entity(
    state: &mut SelectionOutlineState,
    commands: &mut Commands,
    entity: Entity,
    enabled: bool,
    projection: &SelectedRenderableProjection,
    entities: &Query<(Option<&Mesh3d>, Option<&MeshTag>, Option<&SelectionOutline>)>,
) {
    let (mesh, tag, existing) = entities.get(entity).unwrap_or_default();
    let owns_tag = existing.is_some_and(|owner| tag.is_some_and(|tag| tag.value == owner.id));
    let mut groups = Vec::new();
    if enabled && mesh.is_some() {
        groups.extend(state.mesh_groups(projection, entity));
        groups.sort_unstable();
    }
    let previous_groups = state.applied_entities.get(&entity);
    if owns_tag && previous_groups.is_some_and(|previous| **previous == *groups) {
        return;
    }

    if !groups.is_empty()
        && let Some((id, groups)) = state.admit_membership(groups)
    {
        let previous_tag = if owns_tag {
            existing.and_then(|owner| owner.previous_tag.clone())
        } else {
            tag.cloned()
        };
        commands.entity(entity).insert((
            SelectionOutline { id, previous_tag },
            MeshTag::with_type::<SelectionOutline>(id),
        ));
        if let Some(previous_groups) = state.applied_entities.insert(entity, groups) {
            state.retire_membership(&previous_groups);
            state.last_updated += 1;
        } else {
            let inserted = state.applied_order.insert(entity);
            debug_assert!(inserted);
            state.last_added += 1;
        }
    } else {
        if let Some(existing) = existing {
            let mut entity = commands.entity(entity);
            entity.remove::<SelectionOutline>();
            if tag.is_some_and(|tag| tag.value == existing.id) {
                if let Some(previous_tag) = &existing.previous_tag {
                    entity.insert(previous_tag.clone());
                } else {
                    entity.remove::<MeshTag>();
                }
            }
        }
        if let Some(previous_groups) = state.applied_entities.remove(&entity) {
            state.retire_membership(&previous_groups);
            let removed = state.applied_order.remove(entity);
            debug_assert!(removed);
            state.last_removed += 1;
        }
    }
}
