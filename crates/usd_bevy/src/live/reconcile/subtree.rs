use bevy::ecs::hierarchy::ChildOf;
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};

use super::super::animation::{AnimatedPrims, prim_is_animated};
use super::super::change::LiveRevision;
use super::super::index::PrimEntities;
use super::super::native_animation;
use super::super::native_instance_dependency::NativeInstanceDependencyIndex;
use super::super::path::{PathStore, is_descendant_or_self, parent_path};
use super::super::performance::PerformanceCounters;
use super::super::projection::{collect_stage_subtree_paths, registry_of};
use super::super::stage::LiveStage;
use super::full::reconcile_full;
use super::{ReconcileExecutor, SubtreeWork};
use crate::prim_ref::{SemanticEntityIndex, UsdPrimRef};
use crate::route::instancer_dependency::PointInstancerDependencyIndex;
use crate::route::remove_mesh_projection_consumer;

/// Reconcile specific subtrees against the stage's current prims.
pub(super) fn reconcile_subtrees(
    world: &mut World,
    live: &LiveStage,
    map: &mut PrimEntities,
    roots: &[String],
    revision: LiveRevision,
    executor: &mut impl ReconcileExecutor,
) {
    let stage = &live.projection_stage();
    let registry = registry_of(world);
    let root_entity = {
        let paths = world.resource::<PathStore>();
        map.entity(&paths, "/")
    };
    let Some(root_entity) = root_entity else {
        bevy::log::warn!(
            target: "usd_bevy",
            resync_fallback_reason = "root_entity_missing",
            root_count = roots.len(),
            live_revision = revision.0,
            "[subtree-reconcile] stage root '/' missing from PrimEntities; falling back to full reconcile"
        );
        reconcile_full(world, live, map, executor);
        return;
    };

    let old_entities = {
        let paths = world.resource::<PathStore>();
        let mut old_entities = HashMap::new();
        for root in roots {
            for (path, entity) in map.subtree(&paths, root) {
                if paths.path(path) != Some("/") {
                    old_entities.insert(path, entity);
                }
            }
        }
        old_entities
    };

    let mut current_paths: HashSet<String> = HashSet::new();
    for root in roots {
        if let Some(mut counters) = world.get_resource_mut::<PerformanceCounters>() {
            counters.projection_subtree_walks(1);
        }
        match collect_stage_subtree_paths(stage, root) {
            Ok(paths) => {
                current_paths.extend(paths);
            }
            Err(error) => {
                bevy::log::warn!(
                    target: "usd_bevy",
                    resync_fallback_reason = "subtree_collection_failed",
                    root_count = roots.len(),
                    live_revision = revision.0,
                    "[subtree-reconcile] collection failed for root '{root}': {error:#}; falling back to full reconcile"
                );
                reconcile_full(world, live, map, executor);
                return;
            }
        }
    }

    // 1. Preflight parent integrity for all new prims (current_paths - old_paths) BEFORE any mutations
    let mut added: Vec<String> = {
        let paths = world.resource::<PathStore>();
        current_paths
            .iter()
            .filter(|path| {
                paths
                    .lookup(path)
                    .is_none_or(|path_id| !old_entities.contains_key(&path_id))
            })
            .cloned()
            .collect()
    };
    added.sort_by_key(|a| a.matches('/').count());

    for path in &added {
        let parent_str = parent_path(path);
        let mapped_parent = {
            let paths = world.resource::<PathStore>();
            map.entity(&paths, parent_str)
        };
        let parent_will_exist =
            parent_str == "/" || current_paths.contains(parent_str) || mapped_parent.is_some();

        if !parent_will_exist {
            bevy::log::warn!(
                target: "usd_bevy",
                resync_fallback_reason = "unresolved_parent",
                root_count = roots.len(),
                live_revision = revision.0,
                "[subtree-reconcile] parent '{parent_str}' for new prim '{path}' is missing; falling back to full reconcile"
            );
            reconcile_full(world, live, map, executor);
            return;
        }
    }

    // 2. Despawn removed prims (old_paths - current_paths), deepest first
    let removed = {
        let paths = world.resource::<PathStore>();
        let mut removed: Vec<(super::super::path::PathId, Entity)> = old_entities
            .iter()
            .filter(|(path, _)| {
                paths
                    .path(**path)
                    .is_some_and(|path| !current_paths.contains(path))
            })
            .map(|(path, entity)| (*path, *entity))
            .collect();
        removed.sort_by_key(|(path, _)| {
            std::cmp::Reverse(paths.path(*path).unwrap_or_default().matches('/').count())
        });
        removed
    };

    if !executor.execute_subtree(
        world,
        live,
        map,
        SubtreeWork {
            registry: &registry,
            roots,
            revision,
            root_entity,
            old_entities: &old_entities,
            current_paths: &current_paths,
            added: &added,
            removed,
        },
    ) {
        reconcile_full(world, live, map, executor);
    }
}

pub(super) fn execute_subtree_work(
    world: &mut World,
    live: &LiveStage,
    map: &mut PrimEntities,
    work: SubtreeWork<'_>,
    executor: &mut impl ReconcileExecutor,
) -> bool {
    let SubtreeWork {
        registry,
        roots,
        revision,
        root_entity,
        old_entities,
        current_paths,
        added,
        removed,
    } = work;
    let stage = &live.projection_stage();
    let mut removed_material_consumers = Vec::new();
    for (path_id, entity) in removed {
        let Some(path) = world
            .resource::<PathStore>()
            .path(path_id)
            .map(str::to_owned)
        else {
            continue;
        };
        if let Some(material_idx) =
            world.get_resource::<crate::route::material::MaterialConsumerIndex>()
        {
            for (consumer_path, consumer_entity) in material_idx.consumer_entities_for(&path) {
                if !current_paths.contains(&consumer_path) {
                    removed_material_consumers.push((consumer_path, consumer_entity));
                }
            }
        }
        if let Some(mut semantic_idx) = world.get_resource_mut::<SemanticEntityIndex>() {
            semantic_idx.remove_entity(entity);
        }
        if let Some(mut material_idx) =
            world.get_resource_mut::<crate::route::material::MaterialConsumerIndex>()
        {
            material_idx.remove_consumer(&path);
        }
        if world.contains_resource::<PointInstancerDependencyIndex>() {
            world.resource_scope(
                |world, mut dependencies: Mut<PointInstancerDependencyIndex>| {
                    let paths = world.resource::<PathStore>();
                    dependencies.remove_instancer(&paths, &path);
                },
            );
        }
        remove_mesh_projection_consumer(world, entity);
        world.despawn(entity);
        let paths = world.resource::<PathStore>();
        map.remove_id(&paths, path_id);
        if world.contains_resource::<NativeInstanceDependencyIndex>() {
            world.resource_scope(
                |world, mut dependencies: Mut<NativeInstanceDependencyIndex>| {
                    let paths = world.resource::<PathStore>();
                    dependencies.remove_proxy(&paths, &path);
                },
            );
        }
    }

    // 3. Spawn new prims (current_paths - old_paths), shallowest first
    for path in added {
        let Ok(p) = openusd::sdf::path(path) else {
            continue;
        };
        let parent_str = parent_path(path);
        let parent = if parent_str == "/" {
            Some(root_entity)
        } else {
            let paths = world.resource::<PathStore>();
            map.entity(&paths, parent_str)
        };
        let Some(parent) = parent else {
            bevy::log::error!(
                target: "usd_bevy",
                resync_fallback_reason = "missing_parent_entity",
                root_count = roots.len(),
                live_revision = revision.0,
                "[subtree-reconcile] parent '{parent_str}' missing during spawn for '{path}'; falling back to full reconcile"
            );
            return false;
        };
        let mut e = world.spawn(UsdPrimRef { path: path.clone() });
        e.insert(ChildOf(parent));
        let entity = e.id();
        world.resource_scope(|_world, mut paths: Mut<PathStore>| {
            map.insert(&mut paths, path, entity);
        });
        executor.project_prim(registry, stage, &p, world, entity);
    }

    // 4. Repatch existing prims (current_paths ∩ old_paths)
    for path in current_paths {
        let entity = {
            let paths = world.resource::<PathStore>();
            paths
                .lookup(path)
                .and_then(|path_id| old_entities.get(&path_id).copied())
        };
        if let Some(entity) = entity
            && let Ok(p) = openusd::sdf::path(path)
        {
            executor.patch_prim(registry, stage, &p, world, entity, &[]);
        }
    }

    // 4b. Reproject consumers whose removed dependency (such as a deleted
    // GeomSubset or Material) lived outside the repatched subtree.
    let mut repatched_consumers = HashSet::new();
    for (consumer_path, consumer_entity) in removed_material_consumers {
        if repatched_consumers.insert(consumer_path.clone())
            && world.get_entity(consumer_entity).is_ok()
            && let Ok(p) = openusd::sdf::path(&consumer_path)
        {
            executor.patch_prim(registry, stage, &p, world, consumer_entity, &[]);
        }
    }

    // 5. Maintain AnimatedPrims for the affected subtrees
    if let Some(mut animated_res) = world.get_resource_mut::<AnimatedPrims>() {
        animated_res.0.retain(|anim_path| {
            !roots
                .iter()
                .any(|root| is_descendant_or_self(root, anim_path))
        });
        for path in current_paths {
            if let Ok(p) = openusd::sdf::path(path)
                && prim_is_animated(stage, &p)
            {
                animated_res.0.insert(path.clone());
            }
        }
    }

    native_animation::rebuild(world, live, map);

    world.init_resource::<NativeInstanceDependencyIndex>();
    world.resource_scope(
        |world, mut dependencies: Mut<NativeInstanceDependencyIndex>| {
            let mut paths = world.resource_mut::<PathStore>();
            for path in current_paths {
                dependencies.refresh_path(&mut paths, stage, path);
            }
        },
    );

    true
}
