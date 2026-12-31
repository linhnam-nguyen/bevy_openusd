//! O(1)-per-frame evaluated-mesh vertex snapping for `Pick pivot` (moving
//! import subtree only) and `Snap to vertex` (other scene objects only).

use bevy::ecs::hierarchy::ChildOf;
use bevy::math::{DMat4, DVec3};
use bevy::mesh::{Indices, VertexAttributeValues};
use bevy::picking::mesh_picking::ray_cast::{MeshRayCast, MeshRayCastSettings, RayCastVisibility};
use bevy::prelude::*;
use usd_bevy::UsdPrimRef;
use usd_bevy::live::is_descendant_or_self;
use usd_bevy::route::xform::{UsdFullLocalAffine, UsdResetXformStack, UsdResidualAffine};

use crate::viewport::navigation::import_reposition::ImportRepositionGizmoTarget;
use crate::viewport::navigation::section_box::{
    SectionBoxClipPlanes, SectionBoxGizmoTarget, SectionBoxState, SectionClipProjectionState,
};
use crate::viewport::navigation::selection::hover::nearest_unclipped_mesh_triangle;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use bevy_glacial::gizmo::GizmoCamera;

pub(crate) type SceneTransformQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static Transform,
        Option<&'static UsdResidualAffine>,
        Option<&'static UsdFullLocalAffine>,
        Option<&'static UsdResetXformStack>,
    ),
    (
        Without<SectionBoxGizmoTarget>,
        Without<ImportRepositionGizmoTarget>,
        Without<GizmoCamera>,
    ),
>;

pub(crate) type SnapMeshQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Mesh3d,
        &'static GlobalTransform,
        Option<&'static ViewVisibility>,
        Option<&'static InheritedVisibility>,
    ),
>;

/// Scope separating source pivot picks from target vertex snaps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VertexSnapScope {
    /// Only visible evaluated geometry belonging to the active moving import
    /// root (`Member_*`) and its descendants.
    MovingSubtree,
    /// Only visible evaluated geometry belonging to OTHER scene objects
    /// (strictly excluding the active moving import root and its descendants).
    OtherSceneObjects,
}

fn clip_planes_keep(planes: &SectionBoxClipPlanes, point: Vec3) -> bool {
    planes
        .planes
        .iter()
        .all(|plane| plane.truncate().dot(point) + plane.w >= -1e-4)
}

fn point_kept_by_active_clipping(
    point: Vec3,
    section: Option<&SectionBoxState>,
    crop: Option<&crate::viewport::navigation::section_box::crop::ViewportCrop>,
) -> bool {
    if let Some(section) = section
        && section.enabled
        && section.visible
        && !clip_planes_keep(&section.clip_planes, point)
    {
        return false;
    }
    if let Some(crop) = crop
        && crop.enabled()
        && !clip_planes_keep(&crop.box_pose.clip_planes, point)
    {
        return false;
    }
    true
}

fn resolve_prim_path(
    entity: Entity,
    scene: &SceneAnchorIndex,
    prim_refs: &Query<&UsdPrimRef>,
    parents: &Query<&ChildOf>,
) -> Option<String> {
    if let Some(anchor) = scene.anchor_for(entity) {
        return Some(anchor.prim_path);
    }
    let mut current = Some(entity);
    for _ in 0..64 {
        let entity = current?;
        if let Ok(prim) = prim_refs.get(entity) {
            return Some(prim.path.clone());
        }
        if let Some(anchor) = scene.anchor_for(entity) {
            return Some(anchor.prim_path);
        }
        current = parents.get(entity).ok().map(ChildOf::parent);
    }
    None
}

fn node_local_dmat4(
    transform: &Transform,
    residual: Option<&UsdResidualAffine>,
    full_local: Option<&UsdFullLocalAffine>,
) -> DMat4 {
    if let Some(full) = full_local {
        return Mat4::from(full.0).as_dmat4();
    }
    let trs = DMat4::from_scale_rotation_translation(
        transform.scale.as_dvec3(),
        transform.rotation.as_dquat(),
        transform.translation.as_dvec3(),
    );
    if let Some(res) = residual {
        trs * Mat4::from(res.0).as_dmat4()
    } else {
        trs
    }
}

/// Compute the exact `f64` world matrix of a hit mesh entity. For meshes inside
/// the moving subtree, composes local affine hops (including `UsdResidualAffine`
/// and `UsdFullLocalAffine`) up to `member_entity` and left-multiplies by the
/// exact `f64` `member_world` to preserve large-coordinate precision. If any
/// descendant below `member_entity` resets the xform stack, falls back to the
/// evaluated `GlobalTransform`.
fn mesh_world_dmat4(
    entity: Entity,
    global: &GlobalTransform,
    member_anchor: Option<(Entity, DMat4)>,
    transforms: &SceneTransformQuery<'_, '_>,
    parents: &Query<&ChildOf>,
) -> DMat4 {
    if let Some((member_entity, member_world)) = member_anchor {
        let mut chain = Vec::new();
        let mut current = Some(entity);
        let mut reached = false;
        for _ in 0..64 {
            let Some(node) = current else {
                break;
            };
            if node == member_entity {
                reached = true;
                break;
            }
            if let Ok((local, residual, full_local, reset_stack)) = transforms.get(node) {
                if reset_stack.is_some() {
                    return global.to_matrix().as_dmat4();
                }
                chain.push(node_local_dmat4(local, residual, full_local));
            }
            current = parents.get(node).ok().map(ChildOf::parent);
        }
        if reached {
            let mut world = member_world;
            for local in chain.into_iter().rev() {
                world *= local;
            }
            if world.to_cols_array().iter().all(|v| v.is_finite()) {
                return world;
            }
        }
    }
    global.to_matrix().as_dmat4()
}

fn triangle_local_vertices(mesh: &Mesh, triangle_index: usize) -> Option<[DVec3; 3]> {
    let VertexAttributeValues::Float32x3(positions) = mesh.attribute(Mesh::ATTRIBUTE_POSITION)?
    else {
        return None;
    };
    let start = triangle_index.checked_mul(3)?;
    let vertex = |offset: usize| -> Option<DVec3> {
        let index = match mesh.indices() {
            Some(Indices::U16(values)) => usize::from(*values.get(start + offset)?),
            Some(Indices::U32(values)) => *values.get(start + offset)? as usize,
            None => start + offset,
        };
        let p = *positions.get(index)?;
        Some(DVec3::new(
            f64::from(p[0]),
            f64::from(p[1]),
            f64::from(p[2]),
        ))
    };
    Some([vertex(0)?, vertex(1)?, vertex(2)?])
}

fn entity_is_visible(
    view_visibility: Option<&ViewVisibility>,
    inherited_visibility: Option<&InheritedVisibility>,
) -> bool {
    view_visibility.is_none_or(|vis| vis.get()) && inherited_visibility.is_none_or(|vis| vis.get())
}

/// Raycast visible evaluated scene meshes for the nearest unclipped mesh vertex
/// on the closest visible triangle hit in the requested [`VertexSnapScope`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn raycast_snap_vertex(
    camera: &Camera,
    camera_global: &GlobalTransform,
    mapped_cursor: Vec2,
    scope: VertexSnapScope,
    target_prim_path: &str,
    member_anchor: Option<(Entity, DMat4)>,
    section: Option<&SectionBoxState>,
    crop: Option<&crate::viewport::navigation::section_box::crop::ViewportCrop>,
    section_clip: Option<&SectionClipProjectionState>,
    scene: &SceneAnchorIndex,
    mesh_ray_cast: &mut MeshRayCast,
    meshes: &Assets<Mesh>,
    mesh_query: &SnapMeshQuery<'_, '_>,
    prim_refs: &Query<&UsdPrimRef>,
    transforms: &SceneTransformQuery<'_, '_>,
    parents: &Query<&ChildOf>,
) -> Option<DVec3> {
    let ray = camera
        .viewport_to_world(camera_global, mapped_cursor)
        .ok()?;
    let entity_in_scope = |entity: Entity| -> bool {
        if section_clip.is_some_and(|clip| clip.is_excluded(entity)) {
            return false;
        }
        let Some(prim_path) = resolve_prim_path(entity, scene, prim_refs, parents) else {
            return false;
        };
        let in_moving_subtree = is_descendant_or_self(target_prim_path, &prim_path);
        match scope {
            VertexSnapScope::MovingSubtree => in_moving_subtree,
            VertexSnapScope::OtherSceneObjects => !in_moving_subtree,
        }
    };
    let keeps_point = |entity: Entity, point: Vec3| -> bool {
        if let Some(clip) = section_clip {
            if clip.is_excluded(entity) || !clip.keeps_occurrence_point(entity, point) {
                return false;
            }
            if let Some(crop) = crop
                && crop.enabled()
                && !clip_planes_keep(&crop.box_pose.clip_planes, point)
            {
                return false;
            }
            true
        } else {
            point_kept_by_active_clipping(point, section, crop)
        }
    };
    let clipping_active = section.is_some_and(|section| section.enabled && section.visible)
        || crop.is_some_and(|crop| crop.enabled())
        || section_clip.is_some_and(|clip| clip.active_volumes());
    let scope_member = (scope == VertexSnapScope::MovingSubtree)
        .then_some(member_anchor)
        .flatten();

    let nearest_vertex_on_triangle = |entity: Entity,
                                      mesh: &Mesh,
                                      global: &GlobalTransform,
                                      triangle_index: usize,
                                      hit_world: Vec3|
     -> Option<DVec3> {
        let local_verts = triangle_local_vertices(mesh, triangle_index)?;
        let world_from_mesh = mesh_world_dmat4(entity, global, scope_member, transforms, parents);
        let world_vertices = [
            world_from_mesh.transform_point3(local_verts[0]),
            world_from_mesh.transform_point3(local_verts[1]),
            world_from_mesh.transform_point3(local_verts[2]),
        ];
        let hit_point = hit_world.as_dvec3();
        world_vertices
            .into_iter()
            .filter(|vertex| vertex.is_finite() && keeps_point(entity, vertex.as_vec3()))
            .min_by(|left, right| {
                let dl = (*left - hit_point).length_squared();
                let dr = (*right - hit_point).length_squared();
                dl.total_cmp(&dr)
            })
    };

    let mut best_hit: Option<(f32, DVec3)> = None;

    // Fast path: Bevy's BVH raycast for unclipped meshes (or non-clipped entities
    // when a scoped SectionClipProjectionState narrows geometry scanning).
    let ordinary_filter = |entity: Entity| -> bool {
        if !entity_in_scope(entity) {
            return false;
        }
        if clipping_active && section_clip.is_none_or(|clip| clip.requires_geometry(entity)) {
            return false;
        }
        true
    };
    let settings = MeshRayCastSettings::default()
        .with_visibility(RayCastVisibility::VisibleInView)
        .with_filter(&ordinary_filter);
    for &(entity, ref hit) in mesh_ray_cast.cast_ray(ray, &settings) {
        if !keeps_point(entity, hit.point) {
            continue;
        }
        let vertex = if let Some(triangle_index) = hit.triangle_index
            && let Ok((_, mesh3d, global, view_vis, inherited_vis)) = mesh_query.get(entity)
            && entity_is_visible(view_vis, inherited_vis)
            && let Some(mesh) = meshes.get(&mesh3d.0)
        {
            nearest_vertex_on_triangle(entity, mesh, global, triangle_index, hit.point)
        } else if let Some(tri) = hit.triangle {
            let hit_point = hit.point.as_dvec3();
            [tri[0].as_dvec3(), tri[1].as_dvec3(), tri[2].as_dvec3()]
                .into_iter()
                .filter(|vertex| vertex.is_finite() && keeps_point(entity, vertex.as_vec3()))
                .min_by(|left, right| {
                    let dl = (*left - hit_point).length_squared();
                    let dr = (*right - hit_point).length_squared();
                    dl.total_cmp(&dr)
                })
        } else {
            None
        };
        if let Some(vertex) = vertex
            && best_hit.is_none_or(|(dist, _)| hit.distance < dist)
        {
            best_hit = Some((hit.distance, vertex));
        }
    }

    // Clip-aware traversal: when Section/Crop clipping is active, scan all
    // triangles of clipped entities (with two-sided intersection so interior
    // surfaces exposed behind cut planes can be snapped cleanly).
    if clipping_active {
        for (entity, mesh3d, global, view_vis, inherited_vis) in mesh_query.iter() {
            if !entity_is_visible(view_vis, inherited_vis) || !entity_in_scope(entity) {
                continue;
            }
            if section_clip.is_some_and(|clip| !clip.requires_geometry(entity)) {
                continue;
            }
            let Some(mesh) = meshes.get(&mesh3d.0) else {
                continue;
            };
            let Some((distance, triangle_index, hit_world)) =
                nearest_unclipped_mesh_triangle(ray, mesh, global, None, |point| {
                    keeps_point(entity, point)
                })
            else {
                continue;
            };
            if best_hit.is_some_and(|(best_dist, _)| distance >= best_dist) {
                continue;
            }
            if let Some(vertex) =
                nearest_vertex_on_triangle(entity, mesh, global, triangle_index, hit_world)
            {
                best_hit = Some((distance, vertex));
            }
        }
    }

    best_hit.map(|(_, vertex)| vertex)
}
