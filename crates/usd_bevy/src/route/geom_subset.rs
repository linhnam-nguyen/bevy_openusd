//! `GeomSubset` (`familyName == "materialBind"`, `elementType == "face"`)
//! partitioning and child render-part lifecycle for multi-material USD meshes.

use std::collections::HashSet;
use std::sync::Arc;

use bevy::camera::primitives::Aabb;
use bevy::mesh::morph::MeshMorphWeights;
use bevy::mesh::skinning::SkinnedMesh;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use openusd::sdf::Path;
use openusd::usd::Stage;

use crate::extended_skin::{ExtendedSkinMaterial, ExtendedSkinMesh};
use crate::read::geom::{ReadMesh, is_material_bind_face_subset, read_mesh};
use crate::read::shade::read_material_binding;
use crate::route::material::ProjectedSourceMaterial;
use crate::route::remove_mesh_projection_consumer;
use crate::route::skel::UsdBlendShapeBinding;

/// Marks a generated child entity representing one `materialBind` face subset
/// (or unbound remainder) of a multi-material USD `Mesh` prim.
///
/// Intentionally carries no [`crate::UsdPrimRef`] so scene hierarchy trees show
/// only the canonical USD `Mesh` prim while render, picking, skinning, and
/// clipping systems operate on each material face group independently.
#[derive(Component, Debug, Clone, PartialEq, Eq)]
pub struct UsdMeshSubsetPart {
    /// Canonical USD path of the owning `Mesh` prim.
    pub mesh_path: Arc<str>,
    /// USD path of the `GeomSubset` prim, or `None` for unbound remainder faces.
    pub subset_path: Option<Arc<str>>,
    /// Face indices belonging to this subset part.
    pub face_indices: Arc<[i32]>,
}

/// One non-empty face group produced when splitting a multi-material `Mesh`.
#[derive(Debug, Clone)]
pub(crate) struct MeshSubsetPartPlan {
    pub(crate) subset_path: Option<Path>,
    pub(crate) face_indices: Vec<i32>,
    pub(crate) material_binding: Option<Path>,
}

/// Resolution of a `Mesh` prim's `materialBind` face subsets.
#[derive(Debug, Clone)]
pub(crate) enum MeshSubsetPlan {
    /// All rendered faces resolve to a single effective material binding, so
    /// geometry stays directly on the canonical `Mesh` entity.
    Single {
        effective_binding: Option<Path>,
        subset_paths: Vec<String>,
    },
    /// Faces partition across two or more distinct material bindings and must
    /// render via [`UsdMeshSubsetPart`] child entities.
    Split {
        parts: Vec<MeshSubsetPartPlan>,
        subset_paths: Vec<String>,
    },
}

/// Fast structural check avoiding full mesh decoding for meshes without
/// `materialBind` face `GeomSubset` children.
pub(crate) fn mesh_has_geom_subset_children(stage: &Stage, mesh_path: &Path) -> bool {
    let Ok(prim) = stage.prim(mesh_path.clone()) else {
        return false;
    };
    let Ok(children) = prim.child_names() else {
        return false;
    };
    children.into_iter().any(|name| {
        mesh_path
            .append_path(name.as_str())
            .ok()
            .is_some_and(|child_path| is_material_bind_face_subset(stage, &child_path))
    })
}

/// Partition `read`'s faces across its `materialBind` face subsets and optional
/// unbound remainder, collapsing to [`MeshSubsetPlan::Single`] whenever every
/// rendered face resolves to the same material binding.
pub(crate) fn plan_mesh_subsets(
    stage: &Stage,
    mesh_path: &Path,
    read: &ReadMesh,
) -> MeshSubsetPlan {
    let parent_binding = read_material_binding(stage, mesh_path).ok().flatten();
    if read.subsets.is_empty() {
        return MeshSubsetPlan::Single {
            effective_binding: parent_binding,
            subset_paths: Vec::new(),
        };
    }

    let face_count = read.face_vertex_counts.len();
    let mut assigned = vec![false; face_count];
    let mut parts = Vec::new();
    let mut subset_paths = Vec::new();

    for subset in &read.subsets {
        let Ok(subset_path) = mesh_path.append_path(&subset.name) else {
            continue;
        };
        subset_paths.push(subset_path.as_str().to_owned());

        let mut faces = Vec::with_capacity(subset.indices.len());
        for &face in &subset.indices {
            if let Ok(index) = usize::try_from(face)
                && index < face_count
                && !assigned[index]
            {
                assigned[index] = true;
                faces.push(face);
            }
        }
        if faces.is_empty() {
            continue;
        }
        let binding = subset
            .material_binding
            .clone()
            .or_else(|| parent_binding.clone());
        parts.push(MeshSubsetPartPlan {
            subset_path: Some(subset_path),
            face_indices: faces,
            material_binding: binding,
        });
    }

    let mut remainder = Vec::new();
    for (index, is_assigned) in assigned.into_iter().enumerate() {
        if !is_assigned && let Ok(face) = i32::try_from(index) {
            remainder.push(face);
        }
    }
    if !remainder.is_empty() {
        parts.push(MeshSubsetPartPlan {
            subset_path: None,
            face_indices: remainder,
            material_binding: parent_binding.clone(),
        });
    }

    if parts.is_empty() {
        return MeshSubsetPlan::Single {
            effective_binding: parent_binding,
            subset_paths,
        };
    }

    let first_binding = &parts[0].material_binding;
    if parts
        .iter()
        .all(|part| &part.material_binding == first_binding)
    {
        return MeshSubsetPlan::Single {
            effective_binding: first_binding.clone(),
            subset_paths,
        };
    }

    MeshSubsetPlan::Split {
        parts,
        subset_paths,
    }
}

/// Resolve the subset plan for a `Mesh` prim directly from the composed stage.
/// Returns `None` when the prim is not a readable mesh.
pub(crate) fn resolve_mesh_subset_plan(stage: &Stage, mesh_path: &Path) -> Option<MeshSubsetPlan> {
    let read = read_mesh(stage, mesh_path).ok()??;
    Some(plan_mesh_subsets(stage, mesh_path, &read))
}

/// Compute tight local `[min, max]` bounds over vertices referenced by
/// `face_indices`.
pub(crate) fn subset_local_extent(
    read: &ReadMesh,
    face_indices: &[i32],
) -> Option<([f32; 3], [f32; 3])> {
    if read.points.is_empty() || face_indices.is_empty() {
        return None;
    }
    let face_set: HashSet<usize> = face_indices
        .iter()
        .filter_map(|&idx| usize::try_from(idx).ok())
        .collect();
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    let mut found = false;
    let mut corner = 0usize;
    for (face_idx, &count) in read.face_vertex_counts.iter().enumerate() {
        let count = count.max(0) as usize;
        if face_set.contains(&face_idx) {
            for offset in 0..count {
                if let Some(&point_idx) = read.face_vertex_indices.get(corner + offset)
                    && let Ok(point_idx) = usize::try_from(point_idx)
                    && let Some(&point) = read.points.get(point_idx)
                {
                    let p = Vec3::from_array(point);
                    if p.is_finite() {
                        min = min.min(p);
                        max = max.max(p);
                        found = true;
                    }
                }
            }
        }
        corner = corner.saturating_add(count);
    }
    found.then(|| (min.to_array(), max.to_array()))
}

/// Direct child entities of `mesh_entity` carrying [`UsdMeshSubsetPart`].
pub(crate) fn subset_part_children(world: &World, mesh_entity: Entity) -> Vec<Entity> {
    world
        .get::<Children>(mesh_entity)
        .into_iter()
        .flat_map(|children| children.iter())
        .filter(|&child| world.get::<UsdMeshSubsetPart>(child).is_some())
        .collect()
}

/// Despawn every [`UsdMeshSubsetPart`] child of `mesh_entity` and clean up its
/// mesh-projection consumer registrations.
pub(crate) fn despawn_subset_part_children(world: &mut World, mesh_entity: Entity) {
    for child in subset_part_children(world, mesh_entity) {
        remove_mesh_projection_consumer(world, child);
        world.despawn(child);
    }
}

/// Strip stale skinning and morph components from an entity before replacing
/// its `Mesh3d` with unskinned geometry so no entity pairs GPU skinning
/// components or `ExtendedSkinMaterial` with a mesh lacking joint attributes.
pub(crate) fn strip_skinning_components(world: &mut World, entity: Entity) {
    let had_extended = world
        .get::<MeshMaterial3d<ExtendedSkinMaterial>>(entity)
        .is_some();
    let has_skinning = had_extended
        || world.get::<SkinnedMesh>(entity).is_some()
        || world.get::<ExtendedSkinMesh>(entity).is_some()
        || world
            .get::<bevy::camera::visibility::DynamicSkinnedMeshBounds>(entity)
            .is_some()
        || world.get::<MeshMorphWeights>(entity).is_some()
        || world.get::<UsdBlendShapeBinding>(entity).is_some();
    if !has_skinning {
        return;
    }
    let source_std = world
        .get::<ProjectedSourceMaterial>(entity)
        .map(|source| source.0.clone());
    if let Ok(mut target) = world.get_entity_mut(entity) {
        target.remove::<(
            SkinnedMesh,
            ExtendedSkinMesh,
            bevy::camera::visibility::DynamicSkinnedMeshBounds,
            MeshMorphWeights,
            UsdBlendShapeBinding,
            MeshMaterial3d<ExtendedSkinMaterial>,
        )>();
        if had_extended && let Some(handle) = source_std {
            target.insert_if_new(MeshMaterial3d(handle));
        }
    }
}

/// Strip renderable geometry/material/skinning components from a `Mesh` entity
/// whose rendering is delegated to [`UsdMeshSubsetPart`] child entities.
pub(crate) fn remove_parent_renderable(world: &mut World, mesh_entity: Entity) {
    let has_renderable = world.get::<Mesh3d>(mesh_entity).is_some()
        || world.get::<ProjectedSourceMaterial>(mesh_entity).is_some()
        || world
            .get::<MeshMaterial3d<StandardMaterial>>(mesh_entity)
            .is_some()
        || world
            .get::<MeshMaterial3d<ExtendedSkinMaterial>>(mesh_entity)
            .is_some()
        || world.get::<SkinnedMesh>(mesh_entity).is_some()
        || world.get::<ExtendedSkinMesh>(mesh_entity).is_some()
        || world.get::<MeshMorphWeights>(mesh_entity).is_some()
        || world.get::<UsdBlendShapeBinding>(mesh_entity).is_some();
    if has_renderable {
        if let Ok(mut target) = world.get_entity_mut(mesh_entity) {
            target.remove::<(
                Mesh3d,
                MeshMaterial3d<StandardMaterial>,
                MeshMaterial3d<ExtendedSkinMaterial>,
                ProjectedSourceMaterial,
                Aabb,
                SkinnedMesh,
                ExtendedSkinMesh,
                bevy::camera::visibility::DynamicSkinnedMeshBounds,
                MeshMorphWeights,
                UsdBlendShapeBinding,
            )>();
        }
        remove_mesh_projection_consumer(world, mesh_entity);
    }
}
