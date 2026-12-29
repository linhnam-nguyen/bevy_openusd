//! Skinning route (PLAN in-repo): a skinned `Mesh` → its CPU-deformed geometry
//! at the current [`StageTime`](super::StageTime).
//!
//! Runs after the mesh route (which bakes the rest mesh) and replaces the
//! entity's `Mesh3d` with the skinned points computed by [`read::skel`]. Being
//! a normal route, it re-runs on reproject and — because a skinned mesh is
//! flagged animated (see `crate::live::prim_is_animated`) — it resamples as
//! `StageTime` moves.

use bevy::prelude::*;
use std::time::Instant;

use super::cache::MeshInternMetrics;
use super::profile::{GeometryProfile, hash_prim_path, record_mesh_sample};
use super::{PrimRoute, RouteCtx, track_mesh_projection};
use crate::read::skel::{blend_shaped_points_at, has_blend_shapes, is_skinned, skinned_points_at};

/// Replaces a skinned / blend-shaped mesh's geometry with its deformed points.
pub struct SkinRoute;

impl PrimRoute for SkinRoute {
    fn matches(&self, ctx: &RouteCtx) -> bool {
        matches!(ctx.type_name.as_deref(), Some("Mesh"))
            && (is_skinned(ctx.stage, ctx.path) || has_blend_shapes(ctx.stage, ctx.path))
    }

    fn project(&self, ctx: &RouteCtx, world: &mut World, entity: Entity) {
        if world.get_resource::<Assets<Mesh>>().is_none() {
            return;
        }
        // Skinned meshes morph (blend shapes) then skin; a mesh with only blend
        // shapes just morphs.
        let deformed = if is_skinned(ctx.stage, ctx.path) {
            skinned_points_at(ctx.stage, ctx.path, ctx.time)
        } else {
            blend_shaped_points_at(ctx.stage, ctx.path, ctx.time)
        };
        let Ok(Some(points)) = deformed else {
            return;
        };
        // Rebuild with the mesh's own topology/normals/uvs but deformed points.
        let profile_enabled = world
            .get_resource::<GeometryProfile>()
            .is_some_and(|profile| profile.enabled);
        let read_start = profile_enabled.then(Instant::now);
        let read_result = crate::read::geom::read_mesh(ctx.stage, ctx.path);
        let read_mesh_ms = read_start
            .map(|started| started.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or_default();
        let Ok(Some(mut read)) = read_result else {
            return;
        };
        read.points = points;
        // Skinning invalidates authored normals; drop them so the mesh builder
        // recomputes flat normals from the deformed positions.
        read.normals = None;
        let subset_parts = super::geom_subset::subset_part_children(world, entity);
        if !subset_parts.is_empty() {
            for part_entity in subset_parts {
                let Some(faces) = world
                    .get::<super::geom_subset::UsdMeshSubsetPart>(part_entity)
                    .map(|part| part.face_indices.clone())
                else {
                    continue;
                };
                let mesh = crate::mesh::mesh_from_usd_subset(&read, Some(&faces));
                let handle = world.resource_mut::<Assets<Mesh>>().add(mesh);
                track_mesh_projection(world, part_entity, &handle);
                if let Some(mut m) = world.get_mut::<Mesh3d>(part_entity) {
                    m.0 = handle;
                } else if let Ok(mut e) = world.get_entity_mut(part_entity) {
                    e.insert(Mesh3d(handle));
                }
            }
            return;
        }
        let (mesh, build_metrics) = if profile_enabled {
            crate::mesh::mesh_from_usd_profiled(&read)
        } else {
            (crate::mesh::mesh_from_usd(&read), Default::default())
        };
        // Skinned geometry re-deforms every time code, so each result is unique;
        // interning it would only bloat the cache and pin dead meshes alive. Add
        // it directly and let the old deformed mesh be reclaimed on replacement.
        let allocation_start = profile_enabled.then(Instant::now);
        let handle = world.resource_mut::<Assets<Mesh>>().add(mesh);
        let allocation_ms = allocation_start
            .map(|started| started.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or_default();
        if profile_enabled {
            let mut profile = world.resource_mut::<GeometryProfile>();
            record_mesh_sample(
                &mut profile,
                hash_prim_path(ctx.path.as_str()),
                read_mesh_ms,
                build_metrics,
                MeshInternMetrics {
                    total_ms: allocation_ms,
                    allocation_ms,
                    ..Default::default()
                },
                true,
                false,
                false,
            );
        }
        track_mesh_projection(world, entity, &handle);
        if let Some(mut m) = world.get_mut::<Mesh3d>(entity) {
            m.0 = handle;
        } else if let Ok(mut e) = world.get_entity_mut(entity) {
            e.insert(Mesh3d(handle));
        }
    }
}

/// Marker on a skinned mesh entity naming the BlendShapes and their animation
/// source. The typed runtime resolves the source during binding setup.
#[derive(Component, Reflect, Clone, Default)]
#[reflect(Component, Default)]
pub struct UsdBlendShapeBinding {
    pub names: Vec<String>,
    pub animation_source_path: String,
}

/// Marker on a generated native joint entity.
#[derive(Component, Debug, Clone)]
pub struct UsdJoint {
    pub skeleton_path: String,
    pub path: String,
    pub index: u32,
}

/// Per-skeleton animation driver. The vectors are resolved once during
/// projection; StageTime playback never reparses USD paths or scans routes.
#[derive(Component, Reflect, Clone, Default)]
#[reflect(Component, Default)]
pub struct UsdSkelAnimDriver {
    pub anim_name: String,
    pub animation_source_path: String,
    pub skeleton_joints: Vec<String>,
    #[entities]
    pub skeleton_joint_entities: Vec<Option<Entity>>,
    #[entities]
    pub joint_entities: Vec<Option<Entity>>,
    pub has_translations: bool,
    pub has_rotations: bool,
    pub has_scales: bool,
    pub has_blend_shape_weights: bool,
    pub blend_shape_names: Vec<String>,
    pub blend_shape_weights: Vec<(f64, Vec<f32>)>,
}
