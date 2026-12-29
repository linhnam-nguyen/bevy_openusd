//! Frame-boundary qualification for the existing clipping and layer owner.
//!
//! A provisional relation is not proof of an accepted material binding. When
//! an observer supersedes a decision, retain source ownership, withdraw the
//! accepted geometry, and mask the unqualified occurrence until recovery.

use std::collections::{HashMap, HashSet};

use bevy::asset::AssetId;
use bevy::camera::visibility::RenderLayers;
use bevy::ecs::change_detection::Tick;
use bevy::ecs::system::{SystemParam, SystemState};
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::{
    instancer::UsdPrototypePart,
    material::{MaterialBindingOverride, ProjectedSourceMaterial},
};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};

use super::super::super::selection::{SelectionBaseMaterial, SelectionColorOverride};
use super::super::{SectionBoxState, crop::ViewportCrop};
use super::material_fence::{
    MaterialWriteBoundary, MaterialWrites, accepted_variant_current, ordinary_route_current,
    take_writes,
};
use super::transition::{SurfaceBindingSnapshot, SurfaceFrameSnapshot};
use super::{SectionClipMaterial, SectionClipProjectionState};
use crate::viewport::presentation::OriginalRenderMaterial;
use crate::viewport::presentation::material::matches_material_snapshot;
use crate::viewport::rendering::residency::GeneratedLodSource;

// A separate change cursor brackets the exclusive commit. The preparation
// SystemState is fetched several times and cannot provide this boundary.
#[derive(SystemParam)]
pub(crate) struct GeometryChanges<'w, 's> {
    changed: Query<
        'w,
        's,
        Entity,
        (
            With<Mesh3d>,
            Or<(
                Changed<Mesh3d>,
                Changed<GlobalTransform>,
                Changed<Transform>,
                Changed<ChildOf>,
                Changed<ProjectedSourceMaterial>,
                Changed<GeneratedLodSource>,
                Changed<SkinnedMesh>,
                Changed<MeshMorphWeights>,
                Changed<UsdPrimRef>,
                Changed<UsdPrototypePart>,
                Changed<RenderLayers>,
                Changed<MaterialBindingOverride>,
                Changed<MeshMaterial3d<StandardMaterial>>,
                Changed<MeshMaterial3d<SectionClipMaterial>>,
                Or<(
                    Changed<UsdMeshSubsetPart>,
                    Changed<SelectionBaseMaterial>,
                    Changed<SelectionColorOverride>,
                    Changed<OriginalRenderMaterial>,
                )>,
            )>,
        ),
    >,
    hierarchy_changed: Query<
        'w,
        's,
        Entity,
        (
            Without<Mesh3d>,
            Or<(
                Changed<Transform>,
                Changed<GlobalTransform>,
                Changed<ChildOf>,
            )>,
        ),
    >,
    removed_mesh: RemovedComponents<'w, 's, Mesh3d>,
    removed_global: RemovedComponents<'w, 's, GlobalTransform>,
    removed_local: RemovedComponents<'w, 's, Transform>,
    removed_parent: RemovedComponents<'w, 's, ChildOf>,
    removed_source: RemovedComponents<'w, 's, ProjectedSourceMaterial>,
    removed_lod: RemovedComponents<'w, 's, GeneratedLodSource>,
    removed_skin: RemovedComponents<'w, 's, SkinnedMesh>,
    removed_morph: RemovedComponents<'w, 's, MeshMorphWeights>,
    removed_prim: RemovedComponents<'w, 's, UsdPrimRef>,
    removed_part: RemovedComponents<'w, 's, UsdPrototypePart>,
    removed_subset_part: RemovedComponents<'w, 's, UsdMeshSubsetPart>,
    removed_layers: RemovedComponents<'w, 's, RenderLayers>,
    removed_claim: RemovedComponents<'w, 's, MaterialBindingOverride>,
    removed_material_bindings: (
        RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
        RemovedComponents<'w, 's, MeshMaterial3d<SectionClipMaterial>>,
        RemovedComponents<'w, 's, SelectionBaseMaterial>,
        RemovedComponents<'w, 's, SelectionColorOverride>,
        RemovedComponents<'w, 's, OriginalRenderMaterial>,
    ),
}

impl GeometryChanges<'_, '_> {
    fn collect(&mut self) -> (HashSet<Entity>, bool) {
        let mut result: HashSet<_> = self.changed.iter().collect();
        result.extend(self.removed_mesh.read());
        result.extend(self.removed_global.read());
        result.extend(self.removed_local.read());
        let removed_parents: Vec<_> = self.removed_parent.read().collect();
        let hierarchy_changed = !self.hierarchy_changed.is_empty() || !removed_parents.is_empty();
        result.extend(removed_parents);
        result.extend(self.removed_source.read());
        result.extend(self.removed_lod.read());
        result.extend(self.removed_skin.read());
        result.extend(self.removed_morph.read());
        result.extend(self.removed_prim.read());
        result.extend(self.removed_part.read());
        result.extend(self.removed_subset_part.read());
        result.extend(self.removed_layers.read());
        result.extend(self.removed_claim.read());
        let (standard, wrapper, base, tint, original) = &mut self.removed_material_bindings;
        result.extend(standard.read());
        result.extend(wrapper.read());
        result.extend(base.read());
        result.extend(tint.read());
        result.extend(original.read());
        (result, hierarchy_changed)
    }
}

type ChangeState = SystemState<GeometryChanges<'static, 'static>>;

fn changed_since_fence(world: &mut World, state: &mut ChangeState) -> (HashSet<Entity>, bool) {
    // Every parameter is a query or a component-removal reader, not an optional
    // resource. A failed validation is an invariant error, not an empty proof.
    state
        .get_mut(world)
        .expect("geometry change readers must be available")
        .collect()
}

#[derive(Clone, PartialEq, Eq)]
struct GeometryInputs {
    mesh: AssetId<Mesh>,
    global: Option<[u32; 16]>,
    local: Option<[u32; 16]>,
    parent: Option<Entity>,
    source: Option<AssetId<StandardMaterial>>,
    markers: [bool; 6],
}

impl GeometryInputs {
    fn capture(world: &World, entity: Entity) -> Option<Self> {
        let target = world.get_entity(entity).ok()?;
        Some(Self {
            mesh: target.get::<Mesh3d>()?.0.id(),
            global: target
                .get::<GlobalTransform>()
                .map(|t| t.to_matrix().to_cols_array().map(f32::to_bits)),
            local: target
                .get::<Transform>()
                .map(|t| t.to_matrix().to_cols_array().map(f32::to_bits)),
            parent: target.get::<ChildOf>().map(ChildOf::parent),
            source: target
                .get::<ProjectedSourceMaterial>()
                .map(|source| source.0.id()),
            markers: [
                target.contains::<UsdPrimRef>(),
                target.contains::<UsdPrototypePart>(),
                target.contains::<UsdMeshSubsetPart>(),
                target.contains::<GeneratedLodSource>(),
                target.contains::<SkinnedMesh>(),
                target.contains::<MeshMorphWeights>(),
            ],
        })
    }
}

fn relevant(world: &World, projection: &SectionClipProjectionState, entity: Entity) -> bool {
    projection
        .material_boundary
        .as_ref()
        .is_some_and(|boundary| boundary.has_release(entity))
        || projection.geometry_pending.contains(&entity)
        || projection.outside_layers.contains_key(&entity)
        || projection.clipped_entities.contains(&entity)
        || projection.crop_candidates.contains(&entity)
        || projection.section_candidates.contains(&entity)
        || projection.is_outside(entity)
        || (world.get::<Mesh3d>(entity).is_some()
            && ((world
                .get_resource::<ViewportCrop>()
                .is_some_and(ViewportCrop::enabled)
                && (world.get::<UsdPrimRef>(entity).is_some()
                    || world.get::<UsdPrototypePart>(entity).is_some()
                    || world.get::<UsdMeshSubsetPart>(entity).is_some()
                    || world.get::<GeneratedLodSource>(entity).is_some()))
                || (world
                    .get_resource::<SectionBoxState>()
                    .is_some_and(|s| s.enabled && s.visible)
                    && projection.selected_meshes.contains(&entity))))
}

pub(super) fn admit_binding_checks(world: &mut World, work: impl IntoIterator<Item = Entity>) {
    let checks: Vec<_> = {
        let projection = world.resource::<SectionClipProjectionState>();
        work.into_iter()
            .filter(|entity| relevant(world, projection, *entity))
            .collect()
    };
    world
        .resource_mut::<SectionClipProjectionState>()
        .geometry_checks
        .extend(checks);
}

fn mesh_change_tick(world: &World) -> Option<Tick> {
    world
        .get_resource_ref::<Assets<Mesh>>()
        .map(|assets| assets.last_changed())
}

/// The ordinary path qualifies only the affected rows. A mutation of the mesh
/// asset store during this exclusive slot is exceptional: Bevy's per-asset
/// notification is deferred, so conservatively withdraw all relevant proofs.
pub(super) struct GeometryFence {
    inputs: HashMap<Entity, Option<GeometryInputs>>,
    sources: HashMap<AssetId<StandardMaterial>, Option<StandardMaterial>>,
    mesh_tick: Option<Tick>,
    enabled: bool,
}

impl GeometryFence {
    pub(super) fn capture(
        world: &mut World,
        changes: &mut ChangeState,
        has_transitions: bool,
    ) -> Self {
        let (checks, enabled, monitor_materials) = {
            let mut projection = world.resource_mut::<SectionClipProjectionState>();
            let checks = std::mem::take(&mut projection.geometry_checks);
            let enabled = !checks.is_empty()
                || (has_transitions
                    && (projection.active_volumes() || !projection.outside_layers.is_empty()));
            projection.geometry_rejected.clear();
            let monitor_materials = enabled
                || projection.active_volumes()
                || !projection.clipped_entities.is_empty()
                || !projection.outside_layers.is_empty();
            (checks, enabled, monitor_materials)
        };
        let mesh_tick = mesh_change_tick(world);
        let inputs: HashMap<_, _> = checks
            .into_iter()
            .map(|entity| (entity, GeometryInputs::capture(world, entity)))
            .collect();
        let mut sources = HashMap::new();
        if let Some(materials) = world.get_resource::<Assets<StandardMaterial>>() {
            for id in inputs.values().flatten().filter_map(|input| input.source) {
                sources
                    .entry(id)
                    .or_insert_with(|| materials.get(id).cloned());
            }
        }
        let boundary = monitor_materials.then(|| MaterialWriteBoundary::capture(world));
        world
            .resource_mut::<SectionClipProjectionState>()
            .material_boundary = boundary;
        if enabled {
            let _ = changed_since_fence(world, changes);
            // Distinguish mutations by synchronous observers from earlier writes
            // in the same exclusive system even if no regular system intervenes.
            world.increment_change_tick();
        } else if monitor_materials {
            world.increment_change_tick();
        }
        Self {
            inputs,
            sources,
            mesh_tick,
            enabled,
        }
    }

    fn inputs_current(&self, world: &World, entity: Entity) -> bool {
        let Some(expected) = self.inputs.get(&entity) else {
            return false;
        };
        if GeometryInputs::capture(world, entity).as_ref() != expected.as_ref() {
            return false;
        }
        expected
            .as_ref()
            .and_then(|input| input.source)
            .is_none_or(|id| {
                self.sources.get(&id).is_some_and(|expected| {
                    matches_material_snapshot(
                        world
                            .get_resource::<Assets<StandardMaterial>>()
                            .and_then(|assets| assets.get(id)),
                        expected.as_ref(),
                    )
                })
            })
    }

    pub(super) fn finish(
        self,
        world: &mut World,
        changes: &mut ChangeState,
        frame: &SurfaceFrameSnapshot,
    ) {
        let rejected = std::mem::take(
            &mut world
                .resource_mut::<SectionClipProjectionState>()
                .geometry_rejected,
        );
        let writes = take_writes(world);
        if !self.enabled && !writes.any() {
            world
                .resource_mut::<SectionClipProjectionState>()
                .material_boundary = None;
            return;
        }
        let material_stale = late_material_users(world, writes);
        let (observed, hierarchy_changed) = changed_since_fence(world, changes);
        let mut affected: HashSet<_> = self.inputs.keys().copied().collect();
        affected.extend(rejected.iter().copied());
        affected.extend(observed);
        affected.extend(material_stale.iter().copied());
        let mut superseded = hierarchy_changed
            || !frame.is_current(world)
            || mesh_change_tick(world) != self.mesh_tick;
        if superseded {
            affected.extend(relevant_population(world));
        }
        // Never expose a row until its live route is qualified. A missing or
        // unsupported surface remains explicitly unavailable; only stale or
        // rejected decisions request a retry without a new source event.
        for entity in affected {
            let relevant_now = relevant(
                world,
                world.resource::<SectionClipProjectionState>(),
                entity,
            );
            if !relevant_now && !self.inputs.contains_key(&entity) {
                continue;
            }
            let stale = superseded
                || rejected.contains(&entity)
                || material_stale.contains(&entity)
                || !self.inputs_current(world, entity);
            let accepted = !stale && route_current(world, entity);
            let retry = stale || !material_route_current(world, entity);
            publish(world, entity, accepted, retry);
        }
        // Layer restoration itself can fire observers. Withdraw any newly
        // superseded occurrence before visibility. Never loop on a hostile
        // callback; escalate after a bounded recovery pass.
        let writes = take_writes(world);
        let material_stale = late_material_users(world, writes);
        let (changed, hierarchy_changed) = changed_since_fence(world, changes);
        let asset_changed = mesh_change_tick(world) != self.mesh_tick;
        superseded |= hierarchy_changed || !frame.is_current(world) || asset_changed;
        let mut repair: HashSet<_> = changed
            .into_iter()
            .chain(self.inputs.keys().copied())
            .filter(|entity| {
                relevant(
                    world,
                    world.resource::<SectionClipProjectionState>(),
                    *entity,
                ) && (!self.inputs_current(world, *entity)
                    || (!pending_masked(world, *entity) && !route_current(world, *entity)))
            })
            .collect();
        repair.extend(material_stale);
        if superseded {
            repair.extend(relevant_population(world));
        }
        for entity in repair {
            publish(world, entity, false, true);
        }
        if asset_changed {
            world
                .resource_mut::<SectionClipProjectionState>()
                .bounds_invalidated_during_commit = true;
        }
        let writes = take_writes(world);
        let material_stale = late_material_users(world, writes);
        let (mut further, hierarchy_changed) = changed_since_fence(world, changes);
        further.extend(material_stale.iter().copied());
        let globally_stale = hierarchy_changed
            || !frame.is_current(world)
            || mesh_change_tick(world) != self.mesh_tick;
        if globally_stale {
            further.extend(relevant_population(world));
        }
        // An observer which repeatedly changes a mask or creates geometry
        // while it is being withdrawn is not a qualified frame. Preserve the
        // retry/diagnostic state instead of claiming convergence.
        for entity in further {
            if relevant(
                world,
                world.resource::<SectionClipProjectionState>(),
                entity,
            ) && (globally_stale
                || material_stale.contains(&entity)
                || !self.inputs_current(world, entity)
                || (!pending_masked(world, entity) && !route_current(world, entity)))
            {
                publish(world, entity, false, true);
            }
        }
        // A final callback may change another source while withdrawing a row.
        // If bounded targeted repair did not converge, withdraw the entire
        // current relevant population logically BEFORE any further mask writes.
        // A material-only callback during those writes cannot re-admit a row.
        let writes = take_writes(world);
        let late = late_material_users(world, writes);
        if !late.is_empty() {
            let mut population: HashSet<_> = relevant_population(world).into_iter().collect();
            population.extend(late);
            {
                let mut projection = world.resource_mut::<SectionClipProjectionState>();
                for &entity in &population {
                    projection.geometry_pending.insert(entity);
                    projection.geometry_retry.insert(entity);
                    projection.clipped_entities.remove(&entity);
                }
                projection.pick_revision = projection.pick_revision.wrapping_add(1);
            }
            for entity in population {
                publish(world, entity, false, true);
            }
            world.flush();
        }
        world
            .resource_mut::<SectionClipProjectionState>()
            .material_boundary = None;
        if mesh_change_tick(world) != self.mesh_tick {
            world
                .resource_mut::<SectionClipProjectionState>()
                .bounds_invalidated_during_commit = true;
        }
    }
}

/// No asset events are read here: their publication is scheduled separately.
/// An unexpected store write is exceptional. Compare each resident variant
/// once, then use the existing authored-dependency index to admit stale users.
fn late_material_users(world: &mut World, writes: MaterialWrites) -> HashSet<Entity> {
    if !writes.any() {
        return HashSet::new();
    }
    let mut stale = HashSet::new();
    {
        let projection = world.resource::<SectionClipProjectionState>();
        let materials = world.get_resource::<Assets<StandardMaterial>>();
        let clips = world.get_resource::<Assets<SectionClipMaterial>>();
        let invalid: HashSet<_> = projection
            .active_variant_users
            .keys()
            .copied()
            .filter(|key| {
                !materials.zip(clips).is_some_and(|(materials, clips)| {
                    projection
                        .material_cache
                        .get(key)
                        .and_then(|handle| clips.get(handle))
                        .is_some_and(|clip| {
                            accepted_variant_current(projection, *key, materials, clip)
                        })
                })
            })
            .collect();
        let authors: HashSet<_> = invalid.iter().map(|key| key.authored).collect();
        for id in authors {
            for entity in projection.dependencies.active_users(id) {
                if projection
                    .active_materials
                    .get(&entity)
                    .is_some_and(|key| invalid.contains(key))
                    && relevant(world, projection, entity)
                    && !pending_masked(world, entity)
                {
                    stale.insert(entity);
                }
            }
        }
    }
    if writes.standard {
        // Ordinary inside/released rows are not users of clipped variants.
        // Only on an unexpected StandardMaterial write, qualify these live
        // routes with the existing ordinary variant builder or release proof.
        for entity in relevant_population(world) {
            if !pending_masked(world, entity) && !material_route_current(world, entity) {
                stale.insert(entity);
            }
        }
    }
    stale
}

fn material_route_current(world: &World, entity: Entity) -> bool {
    let projection = world.resource::<SectionClipProjectionState>();
    if projection.is_outside(entity) {
        return true;
    }
    let Some(wrapper) = world.get::<MeshMaterial3d<SectionClipMaterial>>(entity) else {
        return ordinary_route_current(world, entity);
    };
    projection.active_materials.get(&entity).is_some_and(|key| {
        world
            .get_resource::<Assets<StandardMaterial>>()
            .zip(world.get_resource::<Assets<SectionClipMaterial>>())
            .is_some_and(|(materials, clips)| {
                clips
                    .get(&wrapper.0)
                    .is_some_and(|clip| accepted_variant_current(projection, *key, materials, clip))
            })
    })
}

fn relevant_population(world: &mut World) -> Vec<Entity> {
    // This exceptional walk is not ordinary pending-bound or hover work.
    let mut query = world.query_filtered::<Entity, With<Mesh3d>>();
    let projection = world.resource::<SectionClipProjectionState>();
    query
        .iter(world)
        .filter(|entity| relevant(world, projection, *entity))
        .collect()
}

fn pending_masked(world: &World, entity: Entity) -> bool {
    world
        .resource::<SectionClipProjectionState>()
        .geometry_pending
        .contains(&entity)
        && world.get::<RenderLayers>(entity) == Some(&RenderLayers::none())
}

fn route_current(world: &World, entity: Entity) -> bool {
    let Ok(target) = world.get_entity(entity) else {
        return true;
    };
    if !target.contains::<Mesh3d>() {
        return true;
    }
    let projection = world.resource::<SectionClipProjectionState>();
    if projection.is_outside(entity) {
        // Outside is accepted only with the current exact exclusion mask.
        return target.get::<RenderLayers>() == Some(&RenderLayers::none());
    }
    let section = projection.section_candidates.contains(&entity);
    let crop = projection.crop_candidates.contains(&entity);
    let Some(_wrapper) = target.get::<MeshMaterial3d<SectionClipMaterial>>() else {
        return !section
            && !crop
            && !projection.active_materials.contains_key(&entity)
            && ordinary_route_current(world, entity);
    };
    let Some(key) = projection.active_materials.get(&entity) else {
        return false;
    };
    if !SurfaceBindingSnapshot::capture(&target).matches_binding(projection, entity)
        || key.clipped != section
        || key.cropped != crop
    {
        return false;
    }
    if target
        .get::<ProjectedSourceMaterial>()
        .is_some_and(|source| source.0.id() != key.authored)
        || target
            .get::<super::SectionClipUnderlyingMaterial>()
            .is_none_or(|route| route.0.id() != key.route)
    {
        return false;
    }
    material_route_current(world, entity)
}

fn publish(world: &mut World, entity: Entity, accepted: bool, retry: bool) {
    let exists = world.get_entity(entity).is_ok();
    let has_mesh = world.get::<Mesh3d>(entity).is_some();
    let outside = world
        .resource::<SectionClipProjectionState>()
        .is_outside(entity);
    let pending = has_mesh && !accepted;
    let mask = has_mesh && ((accepted && outside) || pending);
    let live_layers = world.get::<RenderLayers>(entity).cloned();
    let empty = RenderLayers::none();
    // Reuse the same layer ownership ledger as candidate reconciliation.
    let crop_required = world
        .get_resource::<ViewportCrop>()
        .is_some_and(ViewportCrop::enabled)
        && (world.get::<UsdPrimRef>(entity).is_some()
            || world.get::<UsdPrototypePart>(entity).is_some()
            || world.get::<UsdMeshSubsetPart>(entity).is_some()
            || world.get::<GeneratedLodSource>(entity).is_some());
    let section_enabled = world
        .get_resource::<SectionBoxState>()
        .is_some_and(|state| state.enabled && state.visible);
    let restore = {
        let mut projection = world.resource_mut::<SectionClipProjectionState>();
        let changed = if pending {
            projection.geometry_pending.insert(entity)
        } else {
            projection.geometry_pending.remove(&entity)
        };
        if pending {
            projection.clipped_entities.remove(&entity);
            if retry {
                projection.geometry_retry.insert(entity);
                projection.crop_outside.remove(&entity);
                projection.section_outside.remove(&entity);
                if crop_required {
                    projection.crop_candidates.insert(entity);
                } else {
                    projection.crop_candidates.remove(&entity);
                }
                if section_enabled && projection.selected_meshes.contains(&entity) {
                    projection.section_candidates.insert(entity);
                } else {
                    projection.section_candidates.remove(&entity);
                }
            }
        } else if accepted && has_mesh && projection.requires_geometry(entity) {
            projection.clipped_entities.insert(entity);
        } else {
            projection.clipped_entities.remove(&entity);
        }
        if changed {
            projection.pick_revision = projection.pick_revision.wrapping_add(1);
            if pending {
                bevy::log::warn!(target: "usdview::section_box", ?entity, retry,
                    "clipping qualification unavailable; occurrence masked pending recovery");
            }
        }
        if !exists {
            projection.outside_layers.remove(&entity);
            projection.geometry_retry.remove(&entity);
            None
        } else if mask {
            if live_layers.as_ref() != Some(&empty)
                || !projection.outside_layers.contains_key(&entity)
            {
                projection
                    .outside_layers
                    .insert(entity, live_layers.clone());
            }
            None
        } else {
            projection.outside_layers.remove(&entity)
        }
    };
    if let Ok(mut target) = world.get_entity_mut(entity) {
        if mask && live_layers.as_ref() != Some(&empty) {
            if let Some(mut layers) = target.get_mut::<RenderLayers>() {
                *layers = empty.clone();
            } else {
                target.insert(empty.clone());
            }
        } else if !mask
            && live_layers.as_ref() == Some(&empty)
            && let Some(original) = restore
        {
            if let Some(original) = original {
                if let Some(mut layers) = target.get_mut::<RenderLayers>() {
                    *layers = original;
                } else {
                    target.insert(original);
                }
            } else {
                target.remove::<RenderLayers>();
            }
        }
    }
    if mask
        && world.get::<Mesh3d>(entity).is_some()
        && world.get::<RenderLayers>(entity) != Some(&empty)
    {
        bevy::log::error!(target: "usdview::section_box", ?entity, "observer prevented qualified clipping exclusion");
        let mut projection = world.resource_mut::<SectionClipProjectionState>();
        projection.geometry_pending.insert(entity);
        projection.geometry_retry.insert(entity);
        projection.clipped_entities.remove(&entity);
        projection.pick_revision = projection.pick_revision.wrapping_add(1);
    }
}
