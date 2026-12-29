//! World-space scene bounding extent and geometry ground reference calculation.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bevy::ecs::system::SystemParam;
use bevy::math::DVec3;
use bevy::mesh::{Indices, PrimitiveTopology, VertexAttributeValues};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use bevy::render::render_resource::Face;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};

/// Maximum number of visible renderable meshes whose exact 8 world-space OBB
/// corners (or single-sided planar descriptors) are retained verbatim in
/// [`SceneFramingGeometry`]. Above this threshold, corners are deterministically
/// compacted via a bounded 3D cell envelope whose convex hull still contains
/// every visible mesh corner.
const MAX_EXACT_FRAMING_MESHES: usize = 16_384;

/// Upper bound on occupied spatial buckets retained when compacting massive
/// scenes (`<= 4_096 * 8 = 32_768` world-space framing points).
const MAX_COMPACTED_FRAMING_CELLS: usize = 4_096;

/// Twice-area threshold below which a `TriangleList` mesh is classified as
/// degenerate zero-area in local space.
const ZERO_AREA_LOCAL_EPSILON: f64 = 1.0e-12;

/// Squared cross-product threshold below which a world-transformed planar mesh
/// collapses to degenerate zero area.
const ZERO_AREA_WORLD_CROSS_SQ_EPSILON: f64 = 1.0e-24;

/// Relative alignment tolerance (`|sum_cross| >= (1 - tol) * sum_area2`)
/// requiring all triangles of a planar mesh to share one winding direction.
const PLANAR_ALIGNMENT_TOLERANCE: f64 = 1.0e-4;

/// Relative out-of-plane distance tolerance (`|(p - origin) . n| <= tol * diag`)
/// requiring all triangle vertices to lie on one plane.
const PLANAR_COPLANARITY_TOLERANCE: f64 = 1.0e-4;

/// Tracks the bounding box of all loaded USD prims in world space.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct SceneExtent {
    pub min: Vec3,
    pub max: Vec3,
    pub count: u32,
    pub geometry_min: Vec3,
    pub geometry_max: Vec3,
    pub geometry_count: u32,
    pub visible_geometry_min: Vec3,
    pub visible_geometry_max: Vec3,
    pub visible_geometry_count: u32,
}

impl Default for SceneExtent {
    fn default() -> Self {
        Self {
            min: Vec3::splat(f32::INFINITY),
            max: Vec3::splat(f32::NEG_INFINITY),
            count: 0,
            geometry_min: Vec3::splat(f32::INFINITY),
            geometry_max: Vec3::splat(f32::NEG_INFINITY),
            geometry_count: 0,
            visible_geometry_min: Vec3::splat(f32::INFINITY),
            visible_geometry_max: Vec3::splat(f32::NEG_INFINITY),
            visible_geometry_count: 0,
        }
    }
}

impl SceneExtent {
    /// Returns validated finite world bounds when at least one prim
    /// contributed finite coordinates.
    pub fn valid_bounds(&self) -> Option<(Vec3, Vec3)> {
        (self.count > 0
            && self.min.is_finite()
            && self.max.is_finite()
            && self.min.cmple(self.max).all())
        .then_some((self.min, self.max))
    }

    /// Returns validated finite world bounds computed exclusively from visible
    /// renderable geometry (`Mesh3d` with `InheritedVisibility::get() == true`),
    /// ignoring non-geometry origin prims and hidden meshes.
    pub fn visible_geometry_bounds(&self) -> Option<(Vec3, Vec3)> {
        (self.visible_geometry_count > 0
            && self.visible_geometry_min.is_finite()
            && self.visible_geometry_max.is_finite()
            && self
                .visible_geometry_min
                .cmple(self.visible_geometry_max)
                .all())
        .then_some((self.visible_geometry_min, self.visible_geometry_max))
    }

    /// Preferred camera framing and clipping bounds: visible renderable
    /// geometry first, falling back to `valid_bounds()` only when zero visible
    /// geometry exists.
    pub fn framing_bounds(&self) -> Option<(Vec3, Vec3)> {
        self.visible_geometry_bounds()
            .or_else(|| self.valid_bounds())
    }

    /// Exact finite diagonal across the scene AABB without artificial minimum
    /// clamps, or `None` when the extent is empty or non-finite.
    pub fn raw_diag(&self) -> Option<f32> {
        let (min, max) = self.valid_bounds()?;
        let diag = (max - min).length();
        diag.is_finite().then_some(diag)
    }

    /// Longest diagonal across the scene AABB, or `1.0` if empty or non-finite.
    pub fn diag(&self) -> f32 {
        match self.raw_diag() {
            Some(diag) if diag > 0.0 => diag,
            Some(_) => 0.01,
            None => 1.0,
        }
    }

    /// Center of the scene AABB in world space, or `(0, 0, 0)` if empty or non-finite.
    pub fn center(&self) -> Vec3 {
        let Some((min, max)) = self.valid_bounds() else {
            return Vec3::ZERO;
        };
        let center = (min + max) * 0.5;
        if center.is_finite() {
            center
        } else {
            Vec3::ZERO
        }
    }

    /// Alias for center (UK/US spelling compatibility).
    pub fn centre(&self) -> Vec3 {
        self.center()
    }

    /// Returns a scene-derived ground reference just above the lowest
    /// renderable geometry. This intentionally ignores lights, cameras,
    /// Xforms, and the synthetic stage root.
    pub fn geometry_ground_y(&self) -> Option<f32> {
        if self.geometry_count == 0 {
            return None;
        }
        let geometry_diag = (self.geometry_max - self.geometry_min).length().max(0.01);
        let lift = (geometry_diag * 0.0005).clamp(0.0001, 0.05);
        Some(self.geometry_min.y + lift)
    }
}

/// World-space plane and OBB corners of a visible single-sided backface-culled
/// planar mesh, allowing initial camera framing to exclude camera-culled sheets
/// without affecting explicit `Frame All` or [`SceneExtent`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SingleSidedPlanarMesh {
    plane_point: Vec3,
    front_normal: Vec3,
    corners: [Vec3; 8],
    corner_count: u8,
}

impl SingleSidedPlanarMesh {
    /// World-space point lying on the planar mesh.
    pub(crate) fn plane_point(&self) -> Vec3 {
        self.plane_point
    }

    /// World-space unit normal matching the GPU front-face (CCW) winding.
    pub(crate) fn front_normal(&self) -> Vec3 {
        self.front_normal
    }

    /// World-space OBB corners of this planar mesh.
    pub(crate) fn corners(&self) -> &[Vec3] {
        &self.corners[..usize::from(self.corner_count).min(self.corners.len())]
    }
}

/// Compact world-space visible-geometry envelope points (per-mesh OBB corners
/// for visible `Mesh3d` prims, deterministically compacted for massive scenes)
/// consumed alongside [`SceneExtent`] by usable-viewport camera framing.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct SceneFramingGeometry {
    points: Arc<[Vec3]>,
    always_visible_points: Arc<[Vec3]>,
    single_sided_planar: Arc<[SingleSidedPlanarMesh]>,
    has_zero_area_meshes: bool,
    mesh_count: u32,
}

impl SceneFramingGeometry {
    /// World-space visible-geometry envelope points over all visible meshes
    /// used for explicit `Frame All`.
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    /// World-space envelope points of visible meshes that are non-planar or
    /// not single-sided backface-culled, used by initial scene fit.
    pub(crate) fn always_visible_points(&self) -> &[Vec3] {
        &self.always_visible_points
    }

    /// World-space descriptors of visible single-sided backface-culled planar
    /// meshes evaluated against the initial camera view direction / eye.
    pub(crate) fn single_sided_planar(&self) -> &[SingleSidedPlanarMesh] {
        &self.single_sided_planar
    }

    /// Returns `true` when initial scene fit needs per-view planar or
    /// zero-area filtering rather than reusing [`Self::points`] directly.
    pub(crate) fn has_initial_fit_exclusions(&self) -> bool {
        !self.single_sided_planar.is_empty() || self.has_zero_area_meshes
    }

    /// Number of visible renderable meshes represented by [`Self::points`].
    pub fn mesh_count(&self) -> u32 {
        self.mesh_count
    }

    /// Returns `true` when no visible mesh framing points are present.
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LocalMeshPlanarity {
    NonPlanar,
    ZeroArea,
    SingleSidedPlane {
        origin: Vec3,
        tangent_u: Vec3,
        tangent_v: Vec3,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum GeometryFramingKind {
    #[default]
    AlwaysVisible,
    ZeroArea,
    SingleSidedPlanar {
        origin: Vec3,
        tangent_u: Vec3,
        tangent_v: Vec3,
    },
}

enum TriangleStreamError {
    OutOfBounds,
}

fn for_each_triangle(
    positions: &[[f32; 3]],
    indices: Option<&Indices>,
    mut visit: impl FnMut([f32; 3], [f32; 3], [f32; 3]) -> bool,
) -> Result<(), TriangleStreamError> {
    match indices {
        Some(Indices::U16(list)) => {
            for tri in list.chunks_exact(3) {
                let Some(&p0) = positions.get(usize::from(tri[0])) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                let Some(&p1) = positions.get(usize::from(tri[1])) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                let Some(&p2) = positions.get(usize::from(tri[2])) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                if !visit(p0, p1, p2) {
                    break;
                }
            }
        }
        Some(Indices::U32(list)) => {
            for tri in list.chunks_exact(3) {
                let Some(&p0) = positions.get(tri[0] as usize) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                let Some(&p1) = positions.get(tri[1] as usize) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                let Some(&p2) = positions.get(tri[2] as usize) else {
                    return Err(TriangleStreamError::OutOfBounds);
                };
                if !visit(p0, p1, p2) {
                    break;
                }
            }
        }
        None => {
            for tri in positions.chunks_exact(3) {
                if !visit(tri[0], tri[1], tri[2]) {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Classifies a mesh's local-space geometry into non-planar, zero-area, or a
/// coplanar single-direction sheet carrying an orthonormal tangent frame whose
/// cross product matches the mesh's CCW front-face normal.
fn classify_local_mesh_planarity(mesh: &Mesh) -> LocalMeshPlanarity {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return LocalMeshPlanarity::NonPlanar;
    }
    let Some(VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
    else {
        return LocalMeshPlanarity::NonPlanar;
    };

    let mut sum_cross = DVec3::ZERO;
    let mut sum_area2 = 0.0_f64;
    let mut local_min = DVec3::splat(f64::INFINITY);
    let mut local_max = DVec3::splat(f64::NEG_INFINITY);
    let mut plane_ref = None;
    let mut has_non_finite = false;

    let pass1 = for_each_triangle(positions, mesh.indices(), |a, b, c| {
        let p0 = Vec3::from_array(a).as_dvec3();
        let p1 = Vec3::from_array(b).as_dvec3();
        let p2 = Vec3::from_array(c).as_dvec3();
        if !p0.is_finite() || !p1.is_finite() || !p2.is_finite() {
            has_non_finite = true;
            return false;
        }
        local_min = local_min.min(p0).min(p1).min(p2);
        local_max = local_max.max(p0).max(p1).max(p2);
        let cross = (p1 - p0).cross(p2 - p0);
        let area2 = cross.length();
        if area2 > 0.0 && plane_ref.is_none() {
            plane_ref = Some(p0);
        }
        sum_cross += cross;
        sum_area2 += area2;
        true
    });
    if pass1.is_err() || has_non_finite {
        return LocalMeshPlanarity::NonPlanar;
    }
    if !sum_area2.is_finite() || sum_area2 <= ZERO_AREA_LOCAL_EPSILON {
        return LocalMeshPlanarity::ZeroArea;
    }
    let cross_len = sum_cross.length();
    if !cross_len.is_finite() || cross_len < (1.0 - PLANAR_ALIGNMENT_TOLERANCE) * sum_area2 {
        return LocalMeshPlanarity::NonPlanar;
    }
    let n_local = sum_cross / cross_len;
    let Some(plane_ref) = plane_ref else {
        return LocalMeshPlanarity::ZeroArea;
    };
    let local_diag = (local_max - local_min).length();
    if !local_diag.is_finite() || local_diag <= 0.0 {
        return LocalMeshPlanarity::ZeroArea;
    }
    let max_plane_offset = PLANAR_COPLANARITY_TOLERANCE * local_diag;

    let mut coplanar = true;
    let pass2 = for_each_triangle(positions, mesh.indices(), |a, b, c| {
        for raw in [a, b, c] {
            let p = Vec3::from_array(raw).as_dvec3();
            if (p - plane_ref).dot(n_local).abs() > max_plane_offset {
                coplanar = false;
                return false;
            }
        }
        true
    });
    if pass2.is_err() || !coplanar {
        return LocalMeshPlanarity::NonPlanar;
    }

    let center = (local_min + local_max) * 0.5;
    let origin_f64 = center - n_local * (center - plane_ref).dot(n_local);
    let ref_axis = if n_local.x.abs() < 0.9 {
        DVec3::X
    } else {
        DVec3::Y
    };
    let tangent_u = ref_axis.cross(n_local).normalize();
    let tangent_v = n_local.cross(tangent_u).normalize();
    let origin = origin_f64.as_vec3();
    let tangent_u = tangent_u.as_vec3();
    let tangent_v = tangent_v.as_vec3();
    if !origin.is_finite() || !tangent_u.is_finite() || !tangent_v.is_finite() {
        return LocalMeshPlanarity::NonPlanar;
    }
    LocalMeshPlanarity::SingleSidedPlane {
        origin,
        tangent_u,
        tangent_v,
    }
}

fn is_single_sided_backface_culled(material: &StandardMaterial) -> bool {
    !material.double_sided && matches!(material.cull_mode, Some(Face::Back))
}

#[derive(Clone, Copy)]
struct ExtentPrim {
    global: GlobalTransform,
    local: Option<usd_bevy::UsdLocalExtent>,
    aabb: Option<bevy::camera::primitives::Aabb>,
    is_geometry: bool,
    is_visible: bool,
    framing_kind: GeometryFramingKind,
}

fn bucket_points(
    points: &[Vec3],
    bounds_min: Vec3,
    inv_span: Vec3,
    grid_res: usize,
) -> BTreeMap<(u8, u8, u8), (Vec3, Vec3)> {
    let max_idx = (grid_res - 1) as f32;
    let mut buckets: BTreeMap<(u8, u8, u8), (Vec3, Vec3)> = BTreeMap::new();
    for &point in points {
        let norm = (point - bounds_min) * inv_span;
        let ix = (norm.x * max_idx).clamp(0.0, max_idx) as u8;
        let iy = (norm.y * max_idx).clamp(0.0, max_idx) as u8;
        let iz = (norm.z * max_idx).clamp(0.0, max_idx) as u8;
        buckets
            .entry((ix, iy, iz))
            .and_modify(|(cmin, cmax)| {
                *cmin = cmin.min(point);
                *cmax = cmax.max(point);
            })
            .or_insert((point, point));
    }
    buckets
}

fn compact_framing_points(points: &[Vec3], bounds_min: Vec3, bounds_max: Vec3) -> Vec<Vec3> {
    if points.is_empty() || !bounds_min.is_finite() || !bounds_max.is_finite() {
        return Vec::new();
    }
    let span = (bounds_max - bounds_min).max(Vec3::splat(1.0e-6));
    let inv_span = Vec3::new(1.0 / span.x, 1.0 / span.y, 1.0 / span.z);

    let mut buckets = bucket_points(points, bounds_min, inv_span, 24);
    if buckets.len() > MAX_COMPACTED_FRAMING_CELLS {
        buckets = bucket_points(points, bounds_min, inv_span, 16);
    }

    let mut compacted = Vec::with_capacity(buckets.len() * 8);
    for (cmin, cmax) in buckets.into_values() {
        if cmin == cmax {
            compacted.push(cmin);
            continue;
        }
        for i in 0..8 {
            compacted.push(Vec3::new(
                if i & 1 == 0 { cmin.x } else { cmax.x },
                if i & 2 == 0 { cmin.y } else { cmax.y },
                if i & 4 == 0 { cmin.z } else { cmax.z },
            ));
        }
    }
    compacted
}

enum ResolvedPlanarPrim {
    AlwaysVisible,
    ZeroArea,
    SingleSided(SingleSidedPlanarMesh),
}

fn resolve_world_planar(
    prim: &ExtentPrim,
    prim_corners: [Vec3; 8],
    prim_corner_count: usize,
) -> ResolvedPlanarPrim {
    match prim.framing_kind {
        GeometryFramingKind::AlwaysVisible => ResolvedPlanarPrim::AlwaysVisible,
        GeometryFramingKind::ZeroArea => ResolvedPlanarPrim::ZeroArea,
        GeometryFramingKind::SingleSidedPlanar {
            origin,
            tangent_u,
            tangent_v,
        } => {
            let m64 = prim.global.to_matrix().as_dmat4();
            let world_point = m64.transform_point3(origin.as_dvec3());
            let world_cross = m64
                .transform_vector3(tangent_u.as_dvec3())
                .cross(m64.transform_vector3(tangent_v.as_dvec3()));
            if !world_point.is_finite() || !world_cross.is_finite() {
                return ResolvedPlanarPrim::AlwaysVisible;
            }
            if world_cross.length_squared() <= ZERO_AREA_WORLD_CROSS_SQ_EPSILON {
                return ResolvedPlanarPrim::ZeroArea;
            }
            let front_normal = world_cross.normalize().as_vec3();
            let plane_point = world_point.as_vec3();
            if !front_normal.is_finite() || !plane_point.is_finite() {
                return ResolvedPlanarPrim::AlwaysVisible;
            }
            ResolvedPlanarPrim::SingleSided(SingleSidedPlanarMesh {
                plane_point,
                front_normal,
                corners: prim_corners,
                corner_count: prim_corner_count as u8,
            })
        }
    }
}

fn recompute_scene_extent_and_geometry(
    prims: impl IntoIterator<Item = ExtentPrim>,
) -> (SceneExtent, SceneFramingGeometry) {
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    let mut geometry_min = Vec3::splat(f32::INFINITY);
    let mut geometry_max = Vec3::splat(f32::NEG_INFINITY);
    let mut visible_geometry_min = Vec3::splat(f32::INFINITY);
    let mut visible_geometry_max = Vec3::splat(f32::NEG_INFINITY);
    let mut always_visible_min = Vec3::splat(f32::INFINITY);
    let mut always_visible_max = Vec3::splat(f32::NEG_INFINITY);
    let mut count = 0u32;
    let mut geometry_count = 0u32;
    let mut visible_geometry_count = 0u32;
    let mut always_visible_mesh_count = 0usize;
    let mut visible_points = Vec::new();
    let mut always_visible_points = Vec::new();
    let mut single_sided_planar = Vec::new();
    let mut has_zero_area_meshes = false;

    for prim in prims {
        let mut prim_min = Vec3::splat(f32::INFINITY);
        let mut prim_max = Vec3::splat(f32::NEG_INFINITY);
        let mut prim_corners = [Vec3::ZERO; 8];
        let mut prim_corner_count = 0usize;

        if let Some(le) = prim.local {
            let m = prim.global.to_matrix();
            for i in 0..8 {
                let c = Vec3::new(
                    if i & 1 == 0 { le.min[0] } else { le.max[0] },
                    if i & 2 == 0 { le.min[1] } else { le.max[1] },
                    if i & 4 == 0 { le.min[2] } else { le.max[2] },
                );
                let w = m.transform_point3(c);
                if w.is_finite() {
                    prim_min = prim_min.min(w);
                    prim_max = prim_max.max(w);
                    prim_corners[prim_corner_count] = w;
                    prim_corner_count += 1;
                }
            }
        } else if let Some(aabb) = prim.aabb {
            let m = prim.global.to_matrix();
            let center = Vec3::from(aabb.center);
            let half = Vec3::from(aabb.half_extents);
            for i in 0..8 {
                let local = Vec3::new(
                    if i & 1 == 0 {
                        center.x - half.x
                    } else {
                        center.x + half.x
                    },
                    if i & 2 == 0 {
                        center.y - half.y
                    } else {
                        center.y + half.y
                    },
                    if i & 4 == 0 {
                        center.z - half.z
                    } else {
                        center.z + half.z
                    },
                );
                let w = m.transform_point3(local);
                if w.is_finite() {
                    prim_min = prim_min.min(w);
                    prim_max = prim_max.max(w);
                    prim_corners[prim_corner_count] = w;
                    prim_corner_count += 1;
                }
            }
        } else {
            let p = prim.global.translation();
            if p.is_finite() {
                prim_min = prim_min.min(p);
                prim_max = prim_max.max(p);
                prim_corners[0] = p;
                prim_corner_count = 1;
            }
        }
        if !prim_min.is_finite() || !prim_max.is_finite() {
            continue;
        }
        min = min.min(prim_min);
        max = max.max(prim_max);
        if prim.is_geometry {
            geometry_min = geometry_min.min(prim_min);
            geometry_max = geometry_max.max(prim_max);
            geometry_count += 1;
            if prim.is_visible {
                let corners_slice = &prim_corners[..prim_corner_count];
                visible_geometry_min = visible_geometry_min.min(prim_min);
                visible_geometry_max = visible_geometry_max.max(prim_max);
                visible_geometry_count += 1;
                visible_points.extend_from_slice(corners_slice);

                match resolve_world_planar(&prim, prim_corners, prim_corner_count) {
                    ResolvedPlanarPrim::SingleSided(planar)
                        if single_sided_planar.len() < MAX_EXACT_FRAMING_MESHES =>
                    {
                        single_sided_planar.push(planar);
                    }
                    ResolvedPlanarPrim::ZeroArea => {
                        has_zero_area_meshes = true;
                    }
                    ResolvedPlanarPrim::AlwaysVisible | ResolvedPlanarPrim::SingleSided(_) => {
                        always_visible_min = always_visible_min.min(prim_min);
                        always_visible_max = always_visible_max.max(prim_max);
                        always_visible_mesh_count += 1;
                        always_visible_points.extend_from_slice(corners_slice);
                    }
                }
            }
        }
        count += 1;
    }

    if visible_geometry_count as usize > MAX_EXACT_FRAMING_MESHES {
        visible_points =
            compact_framing_points(&visible_points, visible_geometry_min, visible_geometry_max);
    }

    let points: Arc<[Vec3]> = visible_points.into();
    let always_visible_points: Arc<[Vec3]> =
        if single_sided_planar.is_empty() && !has_zero_area_meshes {
            Arc::clone(&points)
        } else {
            if always_visible_mesh_count > MAX_EXACT_FRAMING_MESHES {
                always_visible_points = compact_framing_points(
                    &always_visible_points,
                    always_visible_min,
                    always_visible_max,
                );
            }
            always_visible_points.into()
        };

    let extent = SceneExtent {
        min,
        max,
        count,
        geometry_min,
        geometry_max,
        geometry_count,
        visible_geometry_min,
        visible_geometry_max,
        visible_geometry_count,
    };
    let framing_geometry = SceneFramingGeometry {
        points,
        always_visible_points,
        single_sided_planar: single_sided_planar.into(),
        has_zero_area_meshes,
        mesh_count: visible_geometry_count,
    };
    (extent, framing_geometry)
}

fn drain_relevant_asset_events<T: Asset>(
    reader: Option<&mut MessageReader<AssetEvent<T>>>,
) -> bool {
    let Some(reader) = reader else {
        return false;
    };
    let mut changed = false;
    for event in reader.read() {
        if matches!(
            event,
            AssetEvent::Added { .. }
                | AssetEvent::Modified { .. }
                | AssetEvent::LoadedWithDependencies { .. }
        ) {
            changed = true;
        }
    }
    changed
}

#[derive(SystemParam)]
pub(crate) struct ExtentRemovedComponents<'w, 's> {
    prims: RemovedComponents<'w, 's, UsdPrimRef>,
    subset_parts: RemovedComponents<'w, 's, UsdMeshSubsetPart>,
    transforms: RemovedComponents<'w, 's, Transform>,
    global_transforms: RemovedComponents<'w, 's, GlobalTransform>,
    extents: RemovedComponents<'w, 's, usd_bevy::UsdLocalExtent>,
    aabbs: RemovedComponents<'w, 's, bevy::camera::primitives::Aabb>,
    meshes: RemovedComponents<'w, 's, Mesh3d>,
    materials: RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
    inherited_visibility: RemovedComponents<'w, 's, InheritedVisibility>,
}

impl ExtentRemovedComponents<'_, '_> {
    fn drain_any(&mut self) -> bool {
        let mut changed = false;
        changed |= self.prims.read().count() > 0;
        changed |= self.subset_parts.read().count() > 0;
        changed |= self.transforms.read().count() > 0;
        changed |= self.global_transforms.read().count() > 0;
        changed |= self.extents.read().count() > 0;
        changed |= self.aabbs.read().count() > 0;
        changed |= self.meshes.read().count() > 0;
        changed |= self.materials.read().count() > 0;
        changed |= self.inherited_visibility.read().count() > 0;
        changed
    }
}

#[derive(SystemParam)]
pub(crate) struct ExtentAssetInputs<'w, 's> {
    meshes: Option<Res<'w, Assets<Mesh>>>,
    materials: Option<Res<'w, Assets<StandardMaterial>>>,
    mesh_events: Option<MessageReader<'w, 's, AssetEvent<Mesh>>>,
    material_events: Option<MessageReader<'w, 's, AssetEvent<StandardMaterial>>>,
}

impl ExtentAssetInputs<'_, '_> {
    fn drain_relevant_events(&mut self) -> bool {
        let mesh_changed = drain_relevant_asset_events(self.mesh_events.as_mut());
        let material_changed = drain_relevant_asset_events(self.material_events.as_mut());
        mesh_changed || material_changed
    }
}

pub(crate) fn compute_extent(
    dirty_prims: Query<
        Entity,
        (
            Or<(With<UsdPrimRef>, With<UsdMeshSubsetPart>)>,
            Or<(
                Added<UsdPrimRef>,
                Changed<UsdPrimRef>,
                Added<UsdMeshSubsetPart>,
                Changed<UsdMeshSubsetPart>,
                Changed<Transform>,
                Changed<GlobalTransform>,
                Changed<usd_bevy::UsdLocalExtent>,
                Changed<bevy::camera::primitives::Aabb>,
                Changed<Mesh3d>,
                Changed<MeshMaterial3d<StandardMaterial>>,
                Changed<InheritedVisibility>,
            )>,
        ),
    >,
    all_prims: Query<
        (
            &GlobalTransform,
            Option<&usd_bevy::UsdLocalExtent>,
            Option<&bevy::camera::primitives::Aabb>,
            Option<&Mesh3d>,
            Option<&MeshMaterial3d<StandardMaterial>>,
            Option<&InheritedVisibility>,
        ),
        Or<(With<UsdPrimRef>, With<UsdMeshSubsetPart>)>,
    >,
    mut removed: ExtentRemovedComponents,
    mut asset_inputs: ExtentAssetInputs,
    mut extent: ResMut<SceneExtent>,
    mut framing_geometry: Option<ResMut<SceneFramingGeometry>>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
) {
    let removed_changed = removed.drain_any();
    let assets_changed = asset_inputs.drain_relevant_events();
    let scene_changed = !dirty_prims.is_empty() || removed_changed || assets_changed;
    if !scene_changed {
        return;
    }

    if let Some(ref mut c) = counters {
        c.grid_compute_extent_calls += 1;
    }
    let meshes = asset_inputs.meshes.as_deref();
    let materials = asset_inputs.materials.as_deref();
    let mut planarity_cache: HashMap<AssetId<Mesh>, LocalMeshPlanarity> = HashMap::new();
    let (next_extent, next_geometry) = recompute_scene_extent_and_geometry(all_prims.iter().map(
        |(global, local, aabb, mesh, material, inherited_visibility)| {
            let is_geometry = mesh.is_some();
            let is_visible = inherited_visibility
                .copied()
                .is_none_or(InheritedVisibility::get);
            let framing_kind = if is_geometry
                && is_visible
                && let Some(mesh_handle) = mesh
                && let Some(mesh_assets) = meshes
            {
                let mesh_id = mesh_handle.0.id();
                let planarity = *planarity_cache.entry(mesh_id).or_insert_with(|| {
                    mesh_assets
                        .get(mesh_id)
                        .map_or(LocalMeshPlanarity::NonPlanar, classify_local_mesh_planarity)
                });
                match planarity {
                    LocalMeshPlanarity::NonPlanar => GeometryFramingKind::AlwaysVisible,
                    LocalMeshPlanarity::ZeroArea => GeometryFramingKind::ZeroArea,
                    LocalMeshPlanarity::SingleSidedPlane {
                        origin,
                        tangent_u,
                        tangent_v,
                    } => {
                        let backface_culled = material
                            .and_then(|mat_handle| {
                                materials.and_then(|mat_assets| mat_assets.get(mat_handle.0.id()))
                            })
                            .is_some_and(is_single_sided_backface_culled);
                        if backface_culled {
                            GeometryFramingKind::SingleSidedPlanar {
                                origin,
                                tangent_u,
                                tangent_v,
                            }
                        } else {
                            GeometryFramingKind::AlwaysVisible
                        }
                    }
                }
            } else {
                GeometryFramingKind::AlwaysVisible
            };
            ExtentPrim {
                global: *global,
                local: local.copied(),
                aabb: aabb.copied(),
                is_geometry,
                is_visible,
                framing_kind,
            }
        },
    ));
    if let Some(ref mut c) = counters {
        c.grid_prims_scanned += next_extent.count as u64;
    }
    *extent = next_extent;
    if let Some(ref mut geometry) = framing_geometry {
        **geometry = next_geometry;
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/scene/extent_inline_tests.rs"]
mod tests;
