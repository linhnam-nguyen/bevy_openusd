//! Renderer-owned selection silhouettes.
//!
//! Selection identity remains a [`SceneAnchor`]. This module resolves those
//! anchors through the session-local index and attaches only transient outline
//! components to the current projected mesh entities.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy::mesh::MeshTag;
use bevy::prelude::*;
use viewport_protocol::{ColorRgb8, SceneAnchor};

mod apply;
mod coverage;
mod fallback;
mod render;
mod skin_color;
mod tree;
use apply::apply_pending_outline_work;
pub(crate) use fallback::{SelectionBoundaryFallback, sync_selection_boundary_fallback};
pub(crate) use render::{SelectionOutlinePlugin, SelectionOutlineRenderSet};
pub(crate) use skin_color::sync_skin_selection_color_overrides;
pub(crate) use tree::collect_mesh_descendants;

use crate::viewport::navigation::selection::{
    CoarseSelectionPresentation, SelectedRenderableProjection, SelectedTargets,
    SelectionPresentationPolicy,
};
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::scene::EntityOrder;
use crate::viewport::rendering::scene::SceneAnchorIndex;

const SELECTION_OUTLINE_WIDTH: f32 = 3.0;
const MAX_PRESENTATION_ENTITIES_PER_UPDATE: usize = 256;
const MAX_OUTLINE_GROUP_ID: u32 = 0xff_ffff;

/// Marks outline components owned by the selection presentation path.
#[derive(Component, Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionOutline {
    id: u32,
    previous_tag: Option<MeshTag>,
}

#[derive(Debug, Clone, PartialEq)]
struct OutlineWorkKey {
    selection_revision: u64,
    projection_generation: u64,
    boundary_enabled: bool,
    coarse: bool,
}

#[derive(Debug)]
struct PendingOutlineWork {
    key: OutlineWorkKey,
    changed: Vec<Entity>,
    next_changed: usize,
    reconcile_all: bool,
    reconcile_phase: u8,
    reconcile_offset: usize,
}

#[derive(Debug)]
struct OutlineMembership {
    id: u32,
    entities: usize,
}

#[derive(Resource, Debug, Default)]
pub(crate) struct SelectionOutlineState {
    desired_order: EntityOrder,
    applied_entities: HashMap<Entity, Arc<[u32]>>,
    applied_order: EntityOrder,
    // Observed projection input is distinct from partially applied output.
    observed_key: Option<OutlineWorkKey>,
    groups: HashMap<SceneAnchor, u32>,
    last_group_id: u32,
    memberships: HashMap<Arc<[u32]>, OutlineMembership>,
    free_membership_ids: Vec<u32>,
    last_membership_id: u32,
    coarse_roots: HashSet<Entity>,
    pending: Option<PendingOutlineWork>,
    pub(crate) last_added: usize,
    pub(crate) last_removed: usize,
    pub(crate) last_updated: usize,
}

impl SelectionOutlineState {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn sync_groups(&mut self, targets: &[SceneAnchor]) {
        let current: HashSet<_> = targets.iter().collect();
        self.groups.retain(|anchor, _| current.contains(anchor));
        let mut used: HashSet<_> = self.groups.values().copied().collect();
        for target in targets {
            if self.groups.contains_key(target) {
                continue;
            }
            // Keep stable logical group IDs independently of the per-view pass slots.
            // The protocol caps simultaneous selection well below this ID space.
            loop {
                self.last_group_id = self.last_group_id % MAX_OUTLINE_GROUP_ID + 1;
                if used.insert(self.last_group_id) {
                    break;
                }
            }
            self.groups.insert(target.clone(), self.last_group_id);
        }
    }

    fn admit_membership(&mut self, groups: Vec<u32>) -> Option<(u32, Arc<[u32]>)> {
        if let Some((groups, membership)) = self.memberships.get_key_value(groups.as_slice()) {
            let groups = Arc::clone(groups);
            let id = membership.id;
            self.memberships.get_mut(&groups)?.entities += 1;
            return Some((id, groups));
        }
        let id = if let Some(id) = self.free_membership_ids.pop() {
            id
        } else {
            if self.last_membership_id == MAX_OUTLINE_GROUP_ID {
                return None;
            }
            self.last_membership_id += 1;
            self.last_membership_id
        };
        let groups: Arc<[u32]> = groups.into();
        self.memberships
            .insert(Arc::clone(&groups), OutlineMembership { id, entities: 1 });
        Some((id, groups))
    }

    fn retire_membership(&mut self, groups: &[u32]) {
        let Some(membership) = self.memberships.get_mut(groups) else {
            return;
        };
        membership.entities -= 1;
        if membership.entities == 0 {
            self.free_membership_ids.push(membership.id);
            self.memberships.remove(groups);
        }
    }

    fn mesh_groups(
        &self,
        projection: &SelectedRenderableProjection,
        entity: Entity,
    ) -> impl Iterator<Item = u32> {
        projection
            .outline_groups(entity)
            .filter_map(|anchor| self.groups.get(anchor).copied())
    }
}

/// Reconciles transient outline ownership against the current logical membership.
pub(crate) fn sync_selection_outlines(
    selection: Res<SelectedTargets>,
    settings: Res<ViewerSettingsState>,
    scene_index: Res<SceneAnchorIndex>,
    policy: Option<Res<SelectionPresentationPolicy>>,
    projection: Res<SelectedRenderableProjection>,
    mut state: ResMut<SelectionOutlineState>,
    mut commands: Commands,
    entities: Query<(Option<&Mesh3d>, Option<&MeshTag>, Option<&SelectionOutline>)>,
) {
    let presentation = settings.selection();
    let coarse = policy
        .as_deref()
        .is_some_and(|policy| policy.uses_coarse(projection.renderables().len()));
    let key = OutlineWorkKey {
        selection_revision: selection.revision(),
        projection_generation: projection.generation(),
        boundary_enabled: presentation.boundary_enabled,
        coarse,
    };
    state.last_added = 0;
    state.last_removed = 0;
    state.last_updated = 0;

    if state.observed_key.as_ref() == Some(&key) {
        apply_pending_outline_work(&mut state, &mut commands, &projection, &entities);
        return;
    }

    let previous = state.observed_key.as_ref();
    let selection_changed =
        previous.is_none_or(|old| old.selection_revision != key.selection_revision);
    let projection_changed =
        previous.is_none_or(|old| old.projection_generation != key.projection_generation);
    let missed_delta = projection_changed
        && previous.is_none_or(|old| {
            old.projection_generation.checked_add(1) != Some(key.projection_generation)
        });
    let presentation_changed = previous
        .is_none_or(|old| old.boundary_enabled != key.boundary_enabled || old.coarse != key.coarse);
    let superseded = state.pending.is_some();
    if selection_changed {
        state.sync_groups(&selection.0.targets);
    }

    if missed_delta {
        state.desired_order.clear();
        for entity in projection.renderables().iter().copied() {
            state.desired_order.insert(entity);
        }
    } else if projection_changed {
        for entity in projection.removed_renderables().iter().copied() {
            state.desired_order.remove(entity);
        }
        for entity in projection.added_renderables().iter().copied() {
            state.desired_order.insert(entity);
        }
    }

    let desired_coarse_roots = if coarse {
        selection
            .0
            .targets
            .iter()
            .filter_map(|target| scene_index.resolve(target))
            .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    for root in state
        .coarse_roots
        .difference(&desired_coarse_roots)
        .copied()
    {
        if entities.get(root).is_ok() {
            commands
                .entity(root)
                .remove::<CoarseSelectionPresentation>();
        }
    }
    for root in desired_coarse_roots
        .difference(&state.coarse_roots)
        .copied()
    {
        if entities.get(root).is_ok() {
            commands.entity(root).insert(CoarseSelectionPresentation);
        }
    }
    state.coarse_roots = desired_coarse_roots;

    // Restart bounded reconciliation when pending work is superseded. The
    // authoritative desired order was already updated for every observed delta.
    let reconcile_all = missed_delta || presentation_changed || superseded;
    let mut changed = if projection_changed && !missed_delta {
        projection
            .changed_renderables()
            .iter()
            .copied()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    changed.sort_unstable();
    state.observed_key = Some(key.clone());
    state.pending = Some(PendingOutlineWork {
        key,
        changed,
        next_changed: 0,
        reconcile_all,
        reconcile_phase: 0,
        reconcile_offset: 0,
    });
    apply_pending_outline_work(&mut state, &mut commands, &projection, &entities);
}

fn color_from_rgb8(color: ColorRgb8) -> Color {
    Color::srgba(
        f32::from(color.r) / 255.0,
        f32::from(color.g) / 255.0,
        f32::from(color.b) / 255.0,
        1.0,
    )
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/outline_tests.rs"]
mod tests;
