//! Cached renderer projection of logical selection anchors.
//!
//! Scene anchors are resolved to projected renderables once per selection or
//! projection change. Presentation systems consume this shared set instead of
//! walking every selected hierarchy independently.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use bevy::camera::primitives::Aabb;
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::{Insert, Remove};
use bevy::ecs::observer::On;
use bevy::prelude::*;
use usd_bevy::UsdLocalExtent;
use viewport_protocol::SceneAnchor;

use crate::viewport::navigation::selection::{
    SelectedPrim, SelectedTargets, SelectionPresentationPolicy,
};
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::scene::EntityOrder;
use crate::viewport::rendering::scene::SceneAnchorIndex;

mod bounds;
mod membership;
mod topology;

use bounds::{
    PendingTargetBounds, advance_pending_bounds, aggregate_bounds, schedule_target_bounds,
};
use membership::{
    advance_pending_removals, advance_pending_targets, reconcile_targets, schedule_targets,
};
use topology::{PendingTopologyProjection, advance_pending_topology};

pub(crate) use bounds::ProjectedWorldBounds;
pub(super) use membership::{CursorStep, advance_cursor};

#[derive(Resource, Debug, Default)]
pub(crate) struct SelectedRenderableProjection {
    target_renderables: HashMap<SceneAnchor, HashSet<Entity>>,
    /// Stable discovery order lets bounds work advance without re-walking a
    /// target's membership set after every geometry or topology delta.
    target_renderable_order: HashMap<SceneAnchor, EntityOrder>,
    target_roots: HashMap<SceneAnchor, Entity>,
    roots_by_entity: HashMap<Entity, HashSet<SceneAnchor>>,
    renderable_targets: HashMap<Entity, HashSet<SceneAnchor>>,
    target_bounds: HashMap<SceneAnchor, ProjectedWorldBounds>,
    renderables: HashSet<Entity>,
    // Ordered index of the same union, maintained at refcount transitions.
    // Consumers can catch up without allocating or walking a full snapshot.
    renderable_order: BTreeSet<Entity>,
    renderable_refcounts: HashMap<Entity, usize>,
    added_renderables: HashSet<Entity>,
    removed_renderables: HashSet<Entity>,
    /// Membership changes include moves between groups while the union stays selected.
    changed_renderables: HashSet<Entity>,
    aggregate_bounds: Option<ProjectedWorldBounds>,
    last_selection_revision: Option<u64>,
    last_scene_revision: Option<(u64, u64)>,
    bounds_requested: Option<bool>,
    generation: u64,
    bounds_generation: u64,
    resolution_count: u64,
    pending_targets: Vec<PendingTargetProjection>,
    pending_removals: Vec<PendingTargetRemoval>,
    pending_bounds: Vec<PendingTargetBounds>,
    topology_queue: VecDeque<Entity>,
    queued_topology: HashMap<Entity, bool>,
    pending_topology: Option<PendingTopologyProjection>,
    last_cursor_work: usize,
    last_topology_work: usize,
}

#[derive(Debug, Clone)]
pub(super) struct HierarchyCursor {
    entity: Entity,
    next_child: usize,
    entered: bool,
}

impl HierarchyCursor {
    pub(super) fn new(entity: Entity) -> Self {
        Self {
            entity,
            next_child: 0,
            entered: false,
        }
    }

    pub(super) fn entity(&self) -> Entity {
        self.entity
    }
}

#[derive(Debug)]
struct PendingTargetProjection {
    target: SceneAnchor,
    stack: Vec<HierarchyCursor>,
    visited: HashSet<Entity>,
}

#[derive(Debug)]
struct PendingTargetRemoval {
    target: SceneAnchor,
    entities: std::collections::hash_set::IntoIter<Entity>,
}

const MAX_PROJECTION_ENTITIES_PER_UPDATE: usize = 256;

impl SelectedRenderableProjection {
    pub(crate) fn renderables(&self) -> &HashSet<Entity> {
        &self.renderables
    }

    pub(crate) fn renderable_order(&self) -> &BTreeSet<Entity> {
        &self.renderable_order
    }

    pub(crate) fn added_renderables(&self) -> &HashSet<Entity> {
        &self.added_renderables
    }

    pub(crate) fn removed_renderables(&self) -> &HashSet<Entity> {
        &self.removed_renderables
    }

    pub(crate) fn changed_renderables(&self) -> &HashSet<Entity> {
        &self.changed_renderables
    }

    /// Returns every explicit occurrence whose current projection covers this mesh.
    pub(crate) fn outline_groups(&self, entity: Entity) -> impl Iterator<Item = &SceneAnchor> {
        self.renderable_targets
            .get(&entity)
            .into_iter()
            .flatten()
            .filter(move |target| {
                // A queued retirement can leave stale reverse membership behind.
                self.target_renderables
                    .get(*target)
                    .is_some_and(|members| members.contains(&entity))
            })
    }

    /// Bounds work is independent; outline admission waits only for coherent
    /// selection membership and topology, including late resident bindings.
    pub(crate) fn outline_memberships_ready(
        &self,
        selection_revision: u64,
        scene_revision: (u64, u64),
    ) -> bool {
        self.last_selection_revision == Some(selection_revision)
            && self.last_scene_revision == Some(scene_revision)
            && self.pending_targets.is_empty()
            && self.pending_removals.is_empty()
            && self.pending_topology.is_none()
            && self.topology_queue.is_empty()
    }

    pub(crate) fn crop_fit_bounds(
        &self,
        selection_revision: u64,
        scene_revision: (u64, u64),
        target_count: usize,
    ) -> Option<ProjectedWorldBounds> {
        if !self.outline_memberships_ready(selection_revision, scene_revision)
            || self.bounds_requested != Some(true)
            || !self.pending_bounds.is_empty()
            || self.target_roots.len() != target_count
            || self.target_roots.len() != self.target_bounds.len()
        {
            return None;
        }
        self.aggregate_bounds
    }

    pub(crate) fn aggregate_bounds(&self) -> Option<ProjectedWorldBounds> {
        self.aggregate_bounds
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn bounds_generation(&self) -> u64 {
        self.bounds_generation
    }

    pub(crate) fn resolution_count(&self) -> u64 {
        self.resolution_count
    }

    fn enqueue_topology(&mut self, entity: Entity, recurse_descendants: bool) {
        if self.target_roots.is_empty() && self.pending_targets.is_empty() {
            return;
        }
        match self.queued_topology.entry(entity) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                *entry.get_mut() |= recurse_descendants;
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(recurse_descendants);
                self.topology_queue.push_back(entity);
            }
        }
    }
}

/// Registers lifecycle observers that admit topology deltas into the bounded
/// projection queue. Observers avoid scanning every changed mesh/component in
/// a frame, and a `ChildOf` change explicitly reconciles its subtree.
pub(crate) fn register_selection_projection_observers(app: &mut App) {
    app.add_observer(queue_mesh_insert)
        .add_observer(queue_mesh_remove)
        .add_observer(queue_child_of_insert)
        .add_observer(queue_child_of_remove);
    super::color::register_color_source_observers(app);
}

fn queue_mesh_insert(
    event: On<Insert<Mesh3d>>,
    mut projection: ResMut<SelectedRenderableProjection>,
    mut color: Option<ResMut<super::color::SelectionColorOverrideState>>,
) {
    projection.enqueue_topology(event.entity, false);
    if let Some(color) = color.as_mut() {
        color.note_hover_mesh(event.entity);
    }
}

fn queue_mesh_remove(
    event: On<Remove<Mesh3d>>,
    mut projection: ResMut<SelectedRenderableProjection>,
    mut color: Option<ResMut<super::color::SelectionColorOverrideState>>,
) {
    projection.enqueue_topology(event.entity, false);
    if let Some(color) = color.as_mut() {
        color.note_hover_mesh(event.entity);
    }
}

fn queue_child_of_insert(
    event: On<Insert<ChildOf>>,
    parents: Query<&ChildOf>,
    mut projection: ResMut<SelectedRenderableProjection>,
    mut color: Option<ResMut<super::color::SelectionColorOverrideState>>,
) {
    projection.enqueue_topology(event.entity, true);
    if let Some(color) = color.as_mut() {
        color.note_hover_parent(
            event.entity,
            parents.get(event.entity).ok().map(|parent| parent.0),
        );
    }
}

fn queue_child_of_remove(
    event: On<Remove<ChildOf>>,
    parents: Query<&ChildOf>,
    mut projection: ResMut<SelectedRenderableProjection>,
    mut color: Option<ResMut<super::color::SelectionColorOverrideState>>,
) {
    projection.enqueue_topology(event.entity, true);
    if let Some(color) = color.as_mut() {
        color.note_hover_parent(
            event.entity,
            parents.get(event.entity).ok().map(|parent| parent.0),
        );
    }
}

#[allow(clippy::type_complexity)]
pub(crate) fn sync_selected_renderable_projection(
    mut selection: ResMut<SelectedTargets>,
    mut selected_prim: Option<ResMut<SelectedPrim>>,
    scene_index: Res<SceneAnchorIndex>,
    mut projection: ResMut<SelectedRenderableProjection>,
    settings: Res<ViewerSettingsState>,
    policy: Option<Res<SelectionPresentationPolicy>>,
    hierarchy: Query<(Option<&Children>, Option<&Mesh3d>)>,
    geometry: Query<(
        Option<&GlobalTransform>,
        Option<&Mesh3d>,
        Option<&Aabb>,
        Option<&UsdLocalExtent>,
    )>,
    geometry_changed: Query<
        Entity,
        Or<(
            Added<GlobalTransform>,
            Changed<GlobalTransform>,
            Added<Aabb>,
            Changed<Aabb>,
            Added<UsdLocalExtent>,
            Changed<UsdLocalExtent>,
        )>,
    >,
    parent_hierarchy: Query<Option<&ChildOf>>,
) {
    if let Some(selected_prim) = selected_prim.as_deref_mut()
        && selected_prim.0.is_none()
    {
        selected_prim.0 = selection
            .0
            .primary
            .as_ref()
            .and_then(|primary| scene_index.resolve(primary));
    }

    let targets = selection.0.targets.clone();
    let bounds_requested = !targets.is_empty()
        || settings.section_box_enabled()
        || policy
            .as_deref()
            .is_some_and(|policy| policy.uses_coarse(projection.renderables.len()));
    let scene_revision = (
        scene_index.revision(),
        scene_index.resident_binding_revision(),
    );
    let scene_changed = projection.last_scene_revision != Some(scene_revision);
    let selection_changed = projection.last_selection_revision != Some(selection.revision());
    let bounds_request_changed = projection.bounds_requested != Some(bounds_requested);
    let geometry_mutated = bounds_requested && geometry_changed.iter().next().is_some();
    projection.added_renderables.clear();
    projection.removed_renderables.clear();
    projection.changed_renderables.clear();
    projection.last_cursor_work = 0;
    projection.last_topology_work = 0;

    if !scene_changed
        && !selection_changed
        && !geometry_mutated
        && !bounds_request_changed
        && projection.pending_targets.is_empty()
        && projection.pending_removals.is_empty()
        && projection.pending_bounds.is_empty()
        && projection.pending_topology.is_none()
        && projection.topology_queue.is_empty()
    {
        return;
    }

    let full_rebuild = projection.last_selection_revision.is_none();
    let mut mapping_changed = full_rebuild;
    let mut bounds_changed = full_rebuild || bounds_request_changed;

    if full_rebuild {
        projection.renderables.clear();
        projection.renderable_order.clear();
        projection.target_renderables.clear();
        projection.target_renderable_order.clear();
        projection.target_roots.clear();
        projection.roots_by_entity.clear();
        projection.renderable_targets.clear();
        projection.target_bounds.clear();
        projection.renderable_refcounts.clear();
        projection.pending_targets.clear();
        projection.pending_removals.clear();
        projection.pending_bounds.clear();
        projection.topology_queue.clear();
        projection.queued_topology.clear();
        projection.pending_topology = None;
        schedule_targets(&targets, &scene_index, &mut projection);
    } else if selection_changed || scene_changed {
        let target_mapping_changed = reconcile_targets(&targets, &scene_index, &mut projection);
        mapping_changed |= target_mapping_changed;
        bounds_changed |= target_mapping_changed && bounds_requested;
    }

    if bounds_requested && bounds_request_changed {
        for target in &targets {
            bounds_changed |= schedule_target_bounds(&mut projection, target);
        }
    }

    if bounds_requested && geometry_mutated {
        // Geometry dirtiness is coalesced to the protocol-bounded logical
        // target set. The expensive renderable walk remains inside the
        // existing 256-unit target-bounds cursor instead of scanning an
        // arbitrarily large Changed<> mesh batch in this update.
        for target in &targets {
            bounds_changed |= schedule_target_bounds(&mut projection, target);
        }
    }

    let (walk_changed, completed_targets, cursor_work) =
        advance_pending_targets(&mut projection, &hierarchy);
    projection.last_cursor_work = cursor_work;
    mapping_changed |= walk_changed;
    if bounds_requested {
        for target in completed_targets {
            bounds_changed |= schedule_target_bounds(&mut projection, &target);
        }
    }

    if advance_pending_removals(&mut projection, MAX_PROJECTION_ENTITIES_PER_UPDATE) {
        mapping_changed = true;
    }

    let topology = advance_pending_topology(
        &mut projection,
        &hierarchy,
        &parent_hierarchy,
        MAX_PROJECTION_ENTITIES_PER_UPDATE,
    );
    projection.last_topology_work = topology.work;
    mapping_changed |= topology.mapping_changed;
    if bounds_requested {
        for target in topology.changed_targets {
            bounds_changed |= schedule_target_bounds(&mut projection, &target);
        }
    }

    if bounds_requested {
        bounds_changed |= advance_pending_bounds(
            &mut projection,
            &geometry,
            MAX_PROJECTION_ENTITIES_PER_UPDATE,
        );
    } else {
        bounds_changed |=
            projection.aggregate_bounds.is_some() || !projection.target_bounds.is_empty();
        projection.pending_bounds.clear();
        projection.target_bounds.clear();
        projection.aggregate_bounds = None;
    }

    selection.clear_pending_delta();
    if mapping_changed {
        projection.generation = projection.generation.saturating_add(1);
    }
    if bounds_changed {
        projection.aggregate_bounds = aggregate_bounds(&projection.target_bounds);
        projection.bounds_generation = projection.bounds_generation.saturating_add(1);
    }
    projection.last_selection_revision = Some(selection.revision());
    projection.last_scene_revision = Some(scene_revision);
    projection.bounds_requested = Some(bounds_requested);
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/projection/test_support.rs"]
mod test_support;
