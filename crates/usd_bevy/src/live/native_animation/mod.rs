//! Projection-time animation bindings.
//!
//! This module owns the typed animation boundary introduced by M8-OR3-C1.
//! USD paths, skeleton joint entities, inverse bind poses, and morph target
//! names are resolved while a stage is projected. StageTime sampling then
//! updates only existing Bevy components.

mod binding;
mod mesh_binding;
mod sampling;
mod skeleton;

use std::collections::HashSet;

use bevy::ecs::entity::Entity;
use openusd_schemas::skel::AnimQuery;

use super::change::{LiveRevision, PendingStageChanges, StageChangeBatch};
use super::index::PrimEntities;
use super::native_instance_dependency::NativeInstanceDependencyIndex;
use super::path::PathStore;
use super::performance::PerformanceCounters;
use super::stage::{LiveStage, VisualContextId};

#[derive(Clone)]
pub(super) struct TransformBinding {
    pub(super) entity: bevy::ecs::entity::Entity,
    pub(super) xform: crate::read::xform::TransformBinding,
}

#[derive(Clone)]
pub(super) struct VisibilityBinding {
    pub(super) entity: bevy::ecs::entity::Entity,
    pub(super) path: openusd::sdf::Path,
}

#[derive(Clone)]
pub(super) struct BlendBinding {
    pub(super) entity: bevy::ecs::entity::Entity,
    pub(super) source_indices: Vec<Option<usize>>,
}

#[derive(Clone)]
pub(super) struct SkeletonBinding {
    pub(super) joints: Vec<Option<bevy::ecs::entity::Entity>>,
    pub(super) has_translations: bool,
    pub(super) has_rotations: bool,
    pub(super) has_scales: bool,
}

pub(super) struct SharedPose {
    pub(super) animation: AnimQuery,
    pub(super) skeletons: Vec<SkeletonBinding>,
    pub(super) blend_bindings: Vec<BlendBinding>,
}

/// Marks a USD mesh entity whose [`Mesh3d`](bevy::mesh::Mesh3d) is dynamically
/// deformed on the CPU per animation sample (for example, non-identity
/// `geomBindTransform` or CPU skinning/blend-shape fallback).
///
/// For multi-material meshes split across
/// [`UsdMeshSubsetPart`](crate::UsdMeshSubsetPart) children, this component is
/// attached to the parent `Mesh` entity while `Mesh3d` lives on each subset
/// child.
#[derive(bevy::prelude::Component, Debug)]
pub struct CpuDeformBinding(pub(in crate::live) openusd::sdf::Path);

/// Compact, typed playback targets owned by one visual composition.
#[derive(Default)]
pub(super) struct AnimationRuntime {
    context: Option<VisualContextId>,
    stage_identity: Option<(u64, u64)>,
    projection_revision: LiveRevision,
    pub(super) transforms: Vec<TransformBinding>,
    pub(super) visibilities: Vec<VisibilityBinding>,
    pub(super) poses: Vec<SharedPose>,
}

fn pure_xform_touched_prims(batch: &StageChangeBatch) -> Option<Vec<String>> {
    if batch.is_empty() || batch.has_resync() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut prims = Vec::new();
    for change in &batch.changes {
        if !change.resynced.is_empty() || change.changed_info.is_empty() {
            return None;
        }
        for raw in &change.changed_info {
            let path = openusd::sdf::path(raw).ok()?;
            if !path.is_property() {
                return None;
            }
            let (prim_path, prop_name) = path.split_property()?;
            if prim_path.is_abs_root()
                || !(prop_name == "xformOpOrder" || prop_name.starts_with("xformOp:"))
            {
                return None;
            }
            let prim = prim_path.as_str().to_owned();
            if seen.insert(prim.clone()) {
                prims.push(prim);
            }
        }
    }
    (!prims.is_empty()).then_some(prims)
}

/// Rebuild all native animation components after a projection or structural
/// reconcile. Existing joint entities are deliberately replaced so stale
/// skeleton topology cannot survive a USD resync.
pub(super) fn rebuild(world: &mut bevy::ecs::world::World, live: &LiveStage, map: &PrimEntities) {
    if let Some(mut counters) = world.get_resource_mut::<PerformanceCounters>() {
        counters.animation_runtime_rebuilds(1);
    }
    skeleton::clear_bindings(world);
    let stage = &live.projection_stage();
    let by_skeleton = binding::collect_bindings(stage);
    skeleton::rebuild_skeletons(world, stage, map, &by_skeleton);
    let transforms = binding::collect_transform_bindings(world, stage, map);
    let visibilities = binding::collect_visibility_bindings(world, stage, map);
    let poses = binding::collect_skeleton_runtime(world, stage);
    let projection_revision = world
        .get_resource::<PendingStageChanges>()
        .and_then(PendingStageChanges::projection_batch)
        .map(|batch| batch.revision)
        .unwrap_or_default();
    world.insert_non_send(AnimationRuntime {
        context: Some(live.visual_context_id()),
        stage_identity: Some(live.stage_identity()),
        projection_revision,
        transforms,
        visibilities,
        poses,
    });
    if let Some(mut sampled) = world.get_resource_mut::<super::animation::SampledTime>() {
        sampled.context = None;
    }
}

/// Sample pre-bound native targets. Ordinary clock ticks only update components.
pub(super) fn sample(world: &mut bevy::ecs::world::World, live: &LiveStage, time: f64) {
    let stage = live.projection_stage();
    let context = Some(live.visual_context_id());
    if world
        .get_non_send::<AnimationRuntime>()
        .is_some_and(|runtime| runtime.context.is_some() && runtime.context != context)
        && world.contains_resource::<PrimEntities>()
    {
        let incremental_plan = (|| -> Option<(LiveRevision, Vec<(String, Entity)>)> {
            if live.has_changes() {
                return None;
            }
            let runtime = world.get_non_send::<AnimationRuntime>()?;
            if runtime.stage_identity != Some(live.stage_identity()) {
                return None;
            }
            let batch = world
                .get_resource::<PendingStageChanges>()
                .and_then(PendingStageChanges::projection_batch)?;
            if runtime.projection_revision.0.checked_add(1) != Some(batch.revision.0) {
                return None;
            }
            let touched_prims = pure_xform_touched_prims(batch)?;
            let paths = world.get_resource::<PathStore>()?;
            let map = world.get_resource::<PrimEntities>()?;
            let native_deps = world.get_resource::<NativeInstanceDependencyIndex>();
            let mut targets = Vec::with_capacity(touched_prims.len());
            for prim in touched_prims {
                if native_deps
                    .is_some_and(|deps| !deps.dependents_for_path(paths, &prim).is_empty())
                {
                    return None;
                }
                if let Some(entity) = map.entity(paths, &prim) {
                    targets.push((prim, entity));
                }
            }
            Some((batch.revision, targets))
        })();

        if let Some((batch_revision, targets)) = incremental_plan {
            let touched_entities: HashSet<Entity> =
                targets.iter().map(|(_, entity)| *entity).collect();
            let refreshed: Vec<TransformBinding> = targets
                .iter()
                .filter_map(|(prim, entity)| {
                    binding::collect_transform_binding_for_prim(&stage, prim, *entity)
                })
                .collect();
            if let Some(mut runtime) = world.get_non_send_mut::<AnimationRuntime>() {
                runtime
                    .transforms
                    .retain(|binding| !touched_entities.contains(&binding.entity));
                runtime.transforms.extend(refreshed);
                runtime.context = context;
                runtime.projection_revision = batch_revision;
            }
        } else {
            // Sparse changes preserve entity bindings but may alter the composed
            // spec stacks or time-sample status. Reuse the existing native joints.
            let (transforms, visibilities) =
                world.resource_scope(|world, map: bevy::prelude::Mut<PrimEntities>| {
                    (
                        binding::collect_transform_bindings(world, &stage, &map),
                        binding::collect_visibility_bindings(world, &stage, &map),
                    )
                });
            let poses = binding::collect_skeleton_runtime(world, &stage);
            let batch_revision = world
                .get_resource::<PendingStageChanges>()
                .and_then(PendingStageChanges::projection_batch)
                .map(|batch| batch.revision);
            let previous_revision = world
                .get_non_send::<AnimationRuntime>()
                .map(|runtime| runtime.projection_revision)
                .unwrap_or_default();
            world.insert_non_send(AnimationRuntime {
                context,
                stage_identity: Some(live.stage_identity()),
                projection_revision: batch_revision.unwrap_or(previous_revision),
                transforms,
                visibilities,
                poses,
            });
        }
    }
    sampling::sample(world, &stage, time);
}
