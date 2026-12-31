use bevy::mesh::Mesh3d;
use bevy::prelude::*;
use std::time::Instant;

use super::animation::{AnimatedPrims, prim_is_animated};
use super::index::PrimEntities;
use super::native_animation;
use super::native_instance_dependency::NativeInstanceDependencyIndex;
use super::path::PathStore;
use super::performance::PerformanceCounters;
use super::progressive_cleanup::clear_projection;
use super::progressive_resident::resident_projection;
use super::progressive_state::{
    InitialProjectionBudget, ProgressiveProjectionState, ProjectionBudget, ProjectionReadiness,
};
use super::projection::{ProjectionStats, project_plan_entry, registry_of};
use super::projection_plan::ProjectionPlanBuilder;
use super::stage::LiveStage;

/// The exclusive system that owns initial projection planning and draining.
pub(super) fn project_on_load_system(world: &mut World) {
    let Some((session_id, stage_identity, stage_start, has_changes)) =
        world.get_non_send::<LiveStage>().map(|live| {
            (
                live.session_id(),
                live.stage_identity(),
                live.projection_stage().start_time_code(),
                live.has_changes(),
            )
        })
    else {
        world.remove_non_send::<super::visual_stage::SnapshotTextures>();
        crate::route::geom::clear_hierarchy_metadata(world);
        if world.remove_non_send::<ProjectionPlanBuilder>().is_some() {
            let mut map = world.remove_resource::<PrimEntities>().unwrap_or_default();
            clear_projection(world, &mut map);
            world.insert_resource(map);
            let mut state = world.resource_mut::<ProgressiveProjectionState>();
            state.cancel();
            state.session_id = None;
            state.completed = 0;
            state.restart_requested = false;
            state.entities.clear();
            state.animated.clear();
            state.material_memo = Default::default();
        }
        return;
    };
    let route_stage_identity = world.resource::<crate::route::StageTime>().stage_identity();
    if route_stage_identity != Some(stage_identity) {
        world
            .resource_mut::<crate::route::StageTime>()
            .reset_for_stage(stage_identity, stage_start);
    }
    let (state_session, readiness, restart_requested, total, validate_resident) = {
        let state = world.resource::<ProgressiveProjectionState>();
        (
            state.session_id,
            state.readiness,
            state.restart_requested,
            state.total,
            state.resident_validation_requested,
        )
    };
    let map_len = world.resource::<PrimEntities>().len();
    if matches!(
        readiness,
        ProjectionReadiness::Planning | ProjectionReadiness::Projecting
    ) && has_changes
    {
        world
            .resource_mut::<ProgressiveProjectionState>()
            .restart_requested = true;
        return;
    }
    let resident = state_session == Some(session_id)
        && readiness == ProjectionReadiness::Ready
        && total == map_len
        && (!validate_resident
            || resident_projection(
                world,
                world.resource::<PrimEntities>(),
                world.resource::<PathStore>(),
                world.resource::<ProgressiveProjectionState>(),
            ));
    if resident {
        let mut state = world.resource_mut::<ProgressiveProjectionState>();
        state.resident_short_circuits += 1;
        state.resident_validation_requested = false;
        return;
    }
    if state_session == Some(session_id)
        && matches!(
            readiness,
            ProjectionReadiness::Planning | ProjectionReadiness::Projecting
        )
        && !has_changes
        && !restart_requested
    {
        let Some(live) = world.remove_non_send::<LiveStage>() else {
            return;
        };
        live.install_texture_snapshot(world);
        let mut map = world.remove_resource::<PrimEntities>().unwrap_or_default();
        drain_generation(world, &live, &mut map);
        world.insert_resource(map);
        world.insert_non_send(live);
        return;
    }
    let needs_start = state_session != Some(session_id)
        || restart_requested
        || (readiness == ProjectionReadiness::Idle && map_len == 0)
        || (readiness == ProjectionReadiness::Cancelled && !has_changes)
        || (readiness == ProjectionReadiness::Ready && !resident);
    if !needs_start || has_changes {
        return;
    }

    let Some(live) = world.remove_non_send::<LiveStage>() else {
        return;
    };
    live.install_texture_snapshot(world);
    let mut map = world.remove_resource::<PrimEntities>().unwrap_or_default();
    start_generation(world, &live, &mut map, session_id);
    drain_generation(world, &live, &mut map);
    world.insert_resource(map);
    world.insert_non_send(live);
}

fn start_generation(world: &mut World, live: &LiveStage, map: &mut PrimEntities, session_id: u64) {
    let should_clear = world
        .resource::<ProgressiveProjectionState>()
        .session_id
        .is_some_and(|current| current != session_id)
        || !map.is_empty();
    if should_clear {
        clear_projection(world, map);
    }
    crate::route::geom::clear_hierarchy_metadata(world);
    crate::route::geom::sync_hierarchy_metadata_stage(world, live.stage_identity());

    let generation_started = Instant::now();
    if let Some(mut counters) = world.get_resource_mut::<PerformanceCounters>() {
        counters.projection_full_stage_walks(1);
    }
    let plan_builder = ProjectionPlanBuilder::visible_first(&live.projection_stage());
    world.remove_non_send::<ProjectionPlanBuilder>();
    world.insert_non_send(plan_builder);
    world.insert_resource(AnimatedPrims::default());
    let mut state = world.resource_mut::<ProgressiveProjectionState>();
    let initial_generation = state.session_id != Some(session_id);
    state.cancel();
    state.initial_generation = initial_generation;
    state.drain_active_time = std::time::Duration::ZERO;
    state.drain_updates = 0;
    state.mesh_seed_hits = 0;
    state.source_mesh_reads = 0;
    state.source_mesh_cache_hits = 0;
    state.readiness = ProjectionReadiness::Planning;
    state.plan_builds += 1;
    state.last_error = None;
    state.generation = state
        .generation
        .checked_add(1)
        .expect("projection generation exhausted");
    state.session_id = Some(session_id);
    state.completed = 0;
    state.total = 0;
    state.plan = None;
    state.next_index = 0;
    state.entities = vec![None];
    state.animated.clear();
    state.started_at = Some(generation_started);
    state.planning_time = std::time::Duration::ZERO;
    state.plan_complete_ms = None;
    state.planning_updates = 0;
    state.planning_work_items = 0;
    state.first_projected_prim_ms = None;
    state.first_mesh_ms = None;
    state.visible_candidates_ready = false;
    state.material_memo = Default::default();
    state.restart_requested = false;
    state.resident_validation_requested = false;
    state.resident_paths_changed = false;
    world.insert_resource(ProjectionStats::default());
}

fn drain_generation(world: &mut World, live: &LiveStage, map: &mut PrimEntities) {
    // Select the budget inside the projection owner, after stage installation.
    // The global interactive budget is never mutated.
    let budget = world
        .resource::<ProgressiveProjectionState>()
        .effective_budget(
            *world.resource::<ProjectionBudget>(),
            world
                .get_resource::<InitialProjectionBudget>()
                .map(|policy| policy.0),
        );
    let started = Instant::now();
    let mut processed = 0usize;
    let registry = registry_of(world);
    if registry.has_only_builtin_routes() {
        let memo = std::mem::take(
            &mut world
                .resource_mut::<ProgressiveProjectionState>()
                .material_memo,
        );
        world.insert_resource(memo);
    }
    if world.contains_non_send::<ProjectionPlanBuilder>() {
        world
            .resource_mut::<ProgressiveProjectionState>()
            .planning_updates += 1;
    }
    loop {
        if budget
            .max_work_items
            .is_some_and(|limit| processed >= limit)
            || budget
                .max_duration
                .is_some_and(|limit| started.elapsed() >= limit)
        {
            break;
        }
        let plan_is_finished = world
            .get_non_send::<ProjectionPlanBuilder>()
            .is_some_and(ProjectionPlanBuilder::is_finished);
        if plan_is_finished {
            finalize_plan(world);
            continue;
        }
        let (needs_plan_work, visible_discovery_finished) = {
            let next_index = world.resource::<ProgressiveProjectionState>().next_index;
            world
                .get_non_send::<ProjectionPlanBuilder>()
                .map_or((false, false), |builder| {
                    (
                        next_index >= builder.len(),
                        builder.visible_discovery_finished(),
                    )
                })
        };
        if needs_plan_work {
            if visible_discovery_finished {
                world
                    .resource_mut::<ProgressiveProjectionState>()
                    .visible_candidates_ready = true;
            }
            let plan_step_start = Instant::now();
            let result = world
                .get_non_send_mut::<ProjectionPlanBuilder>()
                .expect("planning state exists")
                .advance_one();
            let plan_step_duration = plan_step_start.elapsed();
            processed += 1;
            match result {
                Ok(_) => {
                    let discovered = world
                        .get_non_send::<ProjectionPlanBuilder>()
                        .map_or(0, ProjectionPlanBuilder::len);
                    let mut state = world.resource_mut::<ProgressiveProjectionState>();
                    state.planning_time += plan_step_duration;
                    state.planning_work_items += 1;
                    state.entities.resize(discovered, None);
                }
                Err(error) => {
                    world
                        .resource_mut::<ProgressiveProjectionState>()
                        .planning_time += plan_step_duration;
                    fail_generation(
                        world,
                        map,
                        format!("failed to build projection plan: {error:#}"),
                    );
                    break;
                }
            }
            continue;
        }
        let (index, entry, parent) = {
            let state = world.resource::<ProgressiveProjectionState>();
            let entry = world
                .get_non_send::<ProjectionPlanBuilder>()
                .and_then(|builder| builder.entry(state.next_index))
                .or_else(|| {
                    state
                        .plan
                        .as_ref()
                        .and_then(|plan| plan.entry(state.next_index))
                })
                .cloned();
            let Some(entry) = entry else {
                break;
            };
            let parent = entry
                .parent_index()
                .and_then(|parent| state.entities.get(parent).copied().flatten());
            (state.next_index, entry, parent)
        };
        let entity = project_plan_entry(
            world,
            &live.projection_stage(),
            &registry,
            map,
            &entry,
            parent,
        );
        if let Some(error) = world.get::<crate::route::payload::UsdPayloadError>(entity) {
            let message = format!("{}: payload projection failed: {}", entry.path(), error.0);
            fail_generation(world, map, message);
            break;
        }
        let is_mesh = world.get::<Mesh3d>(entity).is_some();
        if entry.path() != "/" {
            let stage = live.projection_stage();
            world.resource_scope(
                |world, mut dependencies: Mut<NativeInstanceDependencyIndex>| {
                    dependencies.refresh_path(
                        &mut world.resource_mut::<PathStore>(),
                        &stage,
                        entry.path(),
                    );
                },
            );
            if openusd::sdf::path(entry.path())
                .ok()
                .is_some_and(|path| prim_is_animated(&stage, &path))
            {
                world
                    .resource_mut::<ProgressiveProjectionState>()
                    .animated
                    .insert(entry.path().to_string());
            }
        }
        let elapsed_ms = world
            .resource::<ProgressiveProjectionState>()
            .started_at
            .map(|start| start.elapsed().as_secs_f64() * 1000.0);
        let mut state = world.resource_mut::<ProgressiveProjectionState>();
        state.entities[index] = Some(entity);
        state.next_index += 1;
        state.completed += 1;
        let first_projected_prim = entry.path() != "/" && state.first_projected_prim_ms.is_none();
        let first_geometry = is_mesh && state.first_mesh_ms.is_none();
        if first_projected_prim {
            state.first_projected_prim_ms = elapsed_ms;
        }
        if first_geometry {
            state.first_mesh_ms = elapsed_ms;
        }
        processed += 1;
        drop(state);
        if first_projected_prim {
            bevy::log::debug!(
                session = live.session_id(),
                elapsed_ms = elapsed_ms.unwrap_or_default(),
                "[project-loading] first_projected_prim"
            );
        }
        if first_geometry {
            bevy::log::info!(
                session = live.session_id(),
                elapsed_ms = elapsed_ms.unwrap_or_default(),
                "[project-loading] first_geometry"
            );
        }
    }
    let memo = world.remove_resource::<crate::route::material::InitialMaterialMemo>();
    {
        let mut state = world.resource_mut::<ProgressiveProjectionState>();
        state.drain_active_time += started.elapsed();
        state.drain_updates += 1;
    }
    finish_if_ready(world, live, map);
    let mut state = world.resource_mut::<ProgressiveProjectionState>();
    if matches!(
        state.readiness,
        ProjectionReadiness::Planning | ProjectionReadiness::Projecting
    ) && let Some(memo) = memo
    {
        state.material_memo = memo;
    }
}

fn finalize_plan(world: &mut World) {
    let builder = world
        .remove_non_send::<ProjectionPlanBuilder>()
        .expect("finished projection planner exists");
    let plan = builder.finish().expect("finished planner produces a plan");
    if let Some(mut counters) = world.get_resource_mut::<PerformanceCounters>() {
        counters.projection_paths_planned(plan.len() as u64);
    }
    let mut state = world.resource_mut::<ProgressiveProjectionState>();
    state.total = plan.len();
    state.plan = Some(plan);
    state.readiness = ProjectionReadiness::Projecting;
    state.visible_candidates_ready = true;
    state.plan_complete_ms = Some(state.planning_time.as_secs_f64() * 1000.0);
    bevy::log::debug!(
        plan_ms = state.plan_complete_ms.unwrap_or_default(),
        total = state.total,
        "[project-loading] projection_plan_complete"
    );
}

fn fail_generation(world: &mut World, map: &mut PrimEntities, message: String) {
    clear_projection(world, map);
    world.remove_non_send::<ProjectionPlanBuilder>();
    bevy::log::error!("[progressive] {message}");
    let mut state = world.resource_mut::<ProgressiveProjectionState>();
    state.readiness = ProjectionReadiness::Failed;
    state.initial_generation = false;
    state.last_error = Some(message);
    state.plan = None;
    state.completed = 0;
    state.total = 0;
    state.entities.clear();
    state.animated.clear();
}

fn finish_if_ready(world: &mut World, live: &LiveStage, map: &PrimEntities) {
    let (ready, animated, duration_ms, plan_ms, first_prim_ms, first_geometry_ms, prims) = {
        let mut state = world.resource_mut::<ProgressiveProjectionState>();
        let complete = state.total > 0 && state.completed == state.total;
        if !complete {
            return;
        }
        state.readiness = ProjectionReadiness::Ready;
        state.initial_generation = false;
        let duration_ms = state
            .started_at
            .map(|start| start.elapsed().as_secs_f64() * 1000.0);
        (
            true,
            std::mem::take(&mut state.animated),
            duration_ms,
            state.plan_complete_ms,
            state.first_projected_prim_ms,
            state.first_mesh_ms,
            state.total.saturating_sub(1),
        )
    };
    if ready {
        world.insert_resource(AnimatedPrims(animated));
        native_animation::rebuild(world, live, map);
        if let Some(mut stats) = world.get_resource_mut::<ProjectionStats>() {
            stats.initial_projection_ms = duration_ms;
            stats.initial_projection_prims = prims as u64;
        }
        let state = world.resource::<ProgressiveProjectionState>();
        bevy::log::info!(
            session = live.session_id(),
            prims,
            drain_active_ms = state.drain_active_time.as_secs_f64() * 1_000.0,
            drain_updates = state.drain_updates,
            mesh_seed_hits = state.mesh_seed_hits,
            source_mesh_reads = state.source_mesh_reads,
            source_mesh_cache_hits = state.source_mesh_cache_hits,
            duration_ms = duration_ms.unwrap_or_default(),
            plan_ms = plan_ms.unwrap_or_default(),
            first_prim_ms = first_prim_ms.unwrap_or_default(),
            first_geometry_ms = first_geometry_ms.unwrap_or_default(),
            "[project-loading] projection_complete"
        );
    }
}
