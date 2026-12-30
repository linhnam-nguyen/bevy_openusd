//! Qualify closed, consistently oriented triangle shells before stencil counting.
use super::embedded::{TriangleBvh, as_double, build_embedded_bvh};
use bevy::math::DVec3;
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;

/// Production upper bound on triangles per qualified solid to keep CPU
/// qualification and per-plane GPU stencil passes bounded.
pub(super) const MAX_STENCIL_TRIANGLES: usize = 100_000;

/// Strict nesting-depth ceiling ensuring signed 8-bit stencil winding can never
/// wrap around and alias zero for an admitted multi-shell solid.
const MAX_NESTED_SHELL_DEPTH: usize = 126;

/// Relative seam-weld scale applied to the mesh's local bounding-box extent.
const RELATIVE_SEAM_WELD_FACTOR: f64 = 1.0e-6;

/// Lower bound on seam-weld radius so tiny meshes keep well-conditioned grid cells.
const MIN_SEAM_WELD_EPS: f64 = 1.0e-9;

/// Upper bound on seam-weld radius (10 micrometers) so large meshes never bridge real gaps.
const MAX_SEAM_WELD_EPS: f64 = 1.0e-5;

/// Upper integer cell coordinate (`2^52`) preserving exact `f64` integer floors
/// and overflow-free `i64` neighbor offsets in `[-1, 1]`.
const MAX_WELD_GRID_CELL: f64 = 4_503_599_627_370_496.0;

#[derive(Debug)]
pub(super) struct ClosedGeometry {
    pub(super) vertices: Vec<[f32; 3]>,
    pub(super) min: Vec3,
    pub(super) max: Vec3,
    pub(super) bvh: TriangleBvh,
}

/// Extracts triangle positions and total local surface area from a triangle-list
/// mesh, returning `None` for non-triangle topologies or invalid indices.
pub(super) fn extract_mesh_triangles(mesh: &Mesh) -> Option<(Vec<[f32; 3]>, f64)> {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return None;
    }
    let positions = mesh
        .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .ok()??
        .as_float3()?;
    let indices = mesh.indices();
    let count = indices.map_or(positions.len(), Indices::len);
    if count == 0 || count % 3 != 0 || count / 3 > MAX_STENCIL_TRIANGLES {
        return None;
    }
    let mut triangles = Vec::with_capacity(count);
    let mut total_area = 0.0_f64;
    for face_start in (0..count).step_by(3) {
        let mut verts = [[0.0_f32; 3]; 3];
        for (offset, slot) in verts.iter_mut().enumerate() {
            let i = face_start + offset;
            let index = match indices {
                Some(Indices::U16(values)) => usize::from(*values.get(i)?),
                Some(Indices::U32(values)) => usize::try_from(*values.get(i)?).ok()?,
                None => i,
            };
            *slot = *positions.get(index)?;
        }
        let a = as_double(verts[0]);
        let b = as_double(verts[1]);
        let c = as_double(verts[2]);
        let area = 0.5 * (b - a).cross(c - a).length();
        if area.is_finite() {
            total_area += area;
        }
        triangles.extend(verts);
    }
    Some((triangles, total_area))
}

pub(super) fn qualify_mesh(mesh: &Mesh) -> Option<ClosedGeometry> {
    let (triangles, _) = extract_mesh_triangles(mesh)?;
    qualify_triangles(triangles)
}

struct ExactVertices {
    unique_positions: Vec<[f32; 3]>,
    face_vertex_ids: Vec<[usize; 3]>,
    local_min: DVec3,
    local_max: DVec3,
}

struct ValidatedManifold {
    vertex_count: usize,
    links: HashMap<usize, Vec<(usize, usize)>>,
    min: Vec3,
    max: Vec3,
}

enum ManifoldCheck {
    Valid(ValidatedManifold),
    NeedsSeamWeld,
    Invalid,
}

struct WeldCluster {
    rep_f32: [f32; 3],
    rep_f64: DVec3,
}

struct WeldedTriangles {
    vertices: Vec<[f32; 3]>,
    face_vertex_ids: Vec<[usize; 3]>,
    cluster_count: usize,
}

struct ShellComponent {
    triangles: Vec<[DVec3; 3]>,
    min: DVec3,
    max: DVec3,
    ref_origin: DVec3,
    abs_volume: f64,
    sign: i32,
}

pub(super) fn qualify_triangles(vertices: Vec<[f32; 3]>) -> Option<ClosedGeometry> {
    if vertices.is_empty() || vertices.len() % 3 != 0 || vertices.len() / 3 > MAX_STENCIL_TRIANGLES
    {
        return None;
    }
    let exact = extract_exact_vertices(&vertices)?;
    match validate_manifold_topology(
        &vertices,
        &exact.face_vertex_ids,
        exact.unique_positions.len(),
    ) {
        ManifoldCheck::Valid(manifold) => {
            certify_closed_geometry(vertices, &exact.face_vertex_ids, manifold)
        }
        ManifoldCheck::Invalid => None,
        ManifoldCheck::NeedsSeamWeld => {
            let welded = weld_seam_vertices(&exact)?;
            let ManifoldCheck::Valid(manifold) = validate_manifold_topology(
                &welded.vertices,
                &welded.face_vertex_ids,
                welded.cluster_count,
            ) else {
                return None;
            };
            certify_closed_geometry(welded.vertices, &welded.face_vertex_ids, manifold)
        }
    }
}

fn extract_exact_vertices(vertices: &[[f32; 3]]) -> Option<ExactVertices> {
    let mut exact_ids = HashMap::<[u32; 3], usize>::new();
    let mut unique_positions = Vec::new();
    let mut face_vertex_ids = Vec::with_capacity(vertices.len() / 3);
    let mut local_min = DVec3::splat(f64::INFINITY);
    let mut local_max = DVec3::splat(f64::NEG_INFINITY);

    for face in vertices.chunks_exact(3) {
        let mut ids = [0usize; 3];
        for (slot, &raw) in ids.iter_mut().zip(face.iter()) {
            let point = Vec3::from_array(raw);
            if !point.is_finite() {
                return None;
            }
            let normalized = raw.map(|x| if x == 0.0 { 0.0 } else { x });
            let double = as_double(normalized);
            local_min = local_min.min(double);
            local_max = local_max.max(double);
            let key = normalized.map(f32::to_bits);
            let id = *exact_ids.entry(key).or_insert_with(|| {
                let next = unique_positions.len();
                unique_positions.push(normalized);
                next
            });
            *slot = id;
        }
        face_vertex_ids.push(ids);
    }

    Some(ExactVertices {
        unique_positions,
        face_vertex_ids,
        local_min,
        local_max,
    })
}

fn validate_manifold_topology(
    vertices: &[[f32; 3]],
    face_vertex_ids: &[[usize; 3]],
    vertex_count: usize,
) -> ManifoldCheck {
    let mut edges = HashMap::<(usize, usize), (u32, i32)>::new();
    let mut links = HashMap::<usize, Vec<(usize, usize)>>::new();
    let mut faces = HashSet::with_capacity(face_vertex_ids.len());
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);

    for (face, &ids) in vertices.chunks_exact(3).zip(face_vertex_ids.iter()) {
        let p0 = as_double(face[0]);
        let p1 = as_double(face[1]);
        let p2 = as_double(face[2]);
        let area_sq = (p1 - p0).cross(p2 - p0).length_squared();
        if !area_sq.is_finite() || area_sq <= 0.0 {
            return ManifoldCheck::Invalid;
        }
        for &raw in face {
            let point = Vec3::from_array(raw);
            if !point.is_finite() {
                return ManifoldCheck::Invalid;
            }
            min = min.min(point);
            max = max.max(point);
        }
        let mut unordered = ids;
        unordered.sort_unstable();
        if unordered[0] == unordered[1] || unordered[1] == unordered[2] || !faces.insert(unordered)
        {
            return ManifoldCheck::Invalid;
        }
        for i in 0..3 {
            let (a, b, c) = (ids[i], ids[(i + 1) % 3], ids[(i + 2) % 3]);
            let (key, sign) = if a < b { ((a, b), 1) } else { ((b, a), -1) };
            let edge = edges.entry(key).or_default();
            edge.0 += 1;
            edge.1 += sign;
            if edge.0 > 2 {
                return ManifoldCheck::Invalid;
            }
            links.entry(a).or_default().push((b, c));
        }
    }

    let mut has_open_edge = false;
    for &(count, winding) in edges.values() {
        if count == 2 && winding != 0 {
            return ManifoldCheck::Invalid;
        }
        if count != 2 {
            has_open_edge = true;
        }
    }
    if has_open_edge || !vertex_links_are_single_cycles(&links) {
        return ManifoldCheck::NeedsSeamWeld;
    }

    ManifoldCheck::Valid(ValidatedManifold {
        vertex_count,
        links,
        min,
        max,
    })
}

/// Verifies that every vertex link is a single closed cycle (rejecting pinched vertices).
fn vertex_links_are_single_cycles(links: &HashMap<usize, Vec<(usize, usize)>>) -> bool {
    for link in links.values() {
        let mut neighbors = HashMap::<usize, Vec<usize>>::new();
        for &(a, b) in link {
            neighbors.entry(a).or_default().push(b);
            neighbors.entry(b).or_default().push(a);
        }
        if neighbors.values().any(|n| n.len() != 2) {
            return false;
        }
        let Some(&start) = neighbors.keys().next() else {
            return false;
        };
        let mut stack = vec![start];
        let mut visited = HashSet::new();
        while let Some(node) = stack.pop() {
            if visited.insert(node) {
                let Some(next_nodes) = neighbors.get(&node) else {
                    return false;
                };
                stack.extend(next_nodes.iter().copied());
            }
        }
        if visited.len() != neighbors.len() {
            return false;
        }
    }
    true
}

/// Performs strictly translation-invariant bounded seam welding anchored at `local_min`.
///
/// Every cluster keeps its first-inserted vertex as a fixed representative and admits
/// another vertex only when `distance(v, rep) <= weld_eps`. By the triangle inequality,
/// the pairwise diameter of every cluster is strictly bounded by `<= 2.0 * weld_eps`,
/// preventing transitive chaining across real gaps.
fn weld_seam_vertices(exact: &ExactVertices) -> Option<WeldedTriangles> {
    let extent = (exact.local_max - exact.local_min).max_element();
    if !extent.is_finite() || extent <= 0.0 {
        return None;
    }
    let weld_eps = (extent * RELATIVE_SEAM_WELD_FACTOR).clamp(MIN_SEAM_WELD_EPS, MAX_SEAM_WELD_EPS);
    let span_cells = extent / weld_eps;
    if !span_cells.is_finite() || span_cells > MAX_WELD_GRID_CELL {
        return None;
    }
    let eps_sq = weld_eps * weld_eps;

    let mut clusters = Vec::<WeldCluster>::with_capacity(exact.unique_positions.len());
    let mut grid = HashMap::<[i64; 3], Vec<usize>>::new();
    let mut cluster_of = Vec::with_capacity(exact.unique_positions.len());

    for &pos in &exact.unique_positions {
        let point = as_double(pos);
        let cell = weld_grid_cell(point, exact.local_min, weld_eps)?;
        let mut best: Option<(f64, usize)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let neighbor = [cell[0] + dx, cell[1] + dy, cell[2] + dz];
                    let Some(bucket) = grid.get(&neighbor) else {
                        continue;
                    };
                    for &cluster_id in bucket {
                        let dist_sq = point.distance_squared(clusters[cluster_id].rep_f64);
                        if dist_sq <= eps_sq
                            && best.is_none_or(|(best_sq, best_id)| {
                                dist_sq < best_sq || (dist_sq == best_sq && cluster_id < best_id)
                            })
                        {
                            best = Some((dist_sq, cluster_id));
                        }
                    }
                }
            }
        }
        let assigned = match best {
            Some((_, cluster_id)) => cluster_id,
            None => {
                let cluster_id = clusters.len();
                clusters.push(WeldCluster {
                    rep_f32: pos,
                    rep_f64: point,
                });
                grid.entry(cell).or_default().push(cluster_id);
                cluster_id
            }
        };
        cluster_of.push(assigned);
    }

    if clusters.len() == exact.unique_positions.len() {
        return None;
    }

    let mut face_vertex_ids = Vec::with_capacity(exact.face_vertex_ids.len());
    let mut canonical_vertices = Vec::with_capacity(exact.face_vertex_ids.len() * 3);
    for &exact_ids in &exact.face_vertex_ids {
        let ids = [
            cluster_of[exact_ids[0]],
            cluster_of[exact_ids[1]],
            cluster_of[exact_ids[2]],
        ];
        face_vertex_ids.push(ids);
        for cluster_id in ids {
            canonical_vertices.push(clusters[cluster_id].rep_f32);
        }
    }

    Some(WeldedTriangles {
        vertices: canonical_vertices,
        face_vertex_ids,
        cluster_count: clusters.len(),
    })
}

fn weld_grid_cell(point: DVec3, local_min: DVec3, weld_eps: f64) -> Option<[i64; 3]> {
    let mut cell = [0_i64; 3];
    for axis in 0..3 {
        let scaled = ((point[axis] - local_min[axis]) / weld_eps).floor();
        if !scaled.is_finite() || !(-1.0..=MAX_WELD_GRID_CELL).contains(&scaled) {
            return None;
        }
        cell[axis] = scaled as i64;
    }
    Some(cell)
}

fn certify_closed_geometry(
    vertices: Vec<[f32; 3]>,
    face_vertex_ids: &[[usize; 3]],
    manifold: ValidatedManifold,
) -> Option<ClosedGeometry> {
    // Decompose into connected closed 2-manifold shell components.
    let vertex_count = manifold.vertex_count;
    let mut component_of = vec![usize::MAX; vertex_count];
    let mut component_count = 0usize;
    let mut stack = Vec::new();
    for start in 0..vertex_count {
        if component_of[start] != usize::MAX {
            continue;
        }
        let comp = component_count;
        component_count += 1;
        component_of[start] = comp;
        stack.push(start);
        while let Some(node) = stack.pop() {
            for &(a, b) in manifold.links.get(&node)? {
                for next in [a, b] {
                    if component_of[next] == usize::MAX {
                        component_of[next] = comp;
                        stack.push(next);
                    }
                }
            }
        }
    }

    let mut components: Vec<ShellComponent> = (0..component_count)
        .map(|_| ShellComponent {
            triangles: Vec::new(),
            min: DVec3::splat(f64::INFINITY),
            max: DVec3::splat(f64::NEG_INFINITY),
            ref_origin: DVec3::ZERO,
            abs_volume: 0.0,
            sign: 0,
        })
        .collect();
    for (face, ids) in vertices.chunks_exact(3).zip(face_vertex_ids.iter()) {
        let comp_idx = component_of[ids[0]];
        let comp = &mut components[comp_idx];
        let tri = [as_double(face[0]), as_double(face[1]), as_double(face[2])];
        if comp.triangles.is_empty() {
            comp.ref_origin = tri[0];
        }
        for p in tri {
            comp.min = comp.min.min(p);
            comp.max = comp.max.max(p);
        }
        comp.triangles.push(tri);
    }

    for comp in &mut components {
        if comp.triangles.is_empty() {
            return None;
        }
        let mut volume6 = 0.0_f64;
        for &[a, b, c] in &comp.triangles {
            let da = a - comp.ref_origin;
            let db = b - comp.ref_origin;
            let dc = c - comp.ref_origin;
            volume6 += da.dot(db.cross(dc));
        }
        let volume = volume6 / 6.0;
        let extent = (comp.max - comp.min).max_element().max(0.0);
        let volume_eps = (extent * extent * extent * 1.0e-12).max(1.0e-15);
        if !volume.is_finite() || volume.abs() <= volume_eps {
            return None;
        }
        comp.abs_volume = volume.abs();
        comp.sign = if volume > 0.0 { 1 } else { -1 };
    }

    // Certify strict pairwise triangle separation across all components via BVH.
    let bvh = build_embedded_bvh(&vertices)?;

    if components.len() > 1 && !validate_shell_hierarchy(&components) {
        return None;
    }

    Some(ClosedGeometry {
        vertices,
        min: manifold.min,
        max: manifold.max,
        bvh,
    })
}

fn validate_shell_hierarchy(components: &[ShellComponent]) -> bool {
    let count = components.len();
    let mut enclosed_by = vec![Vec::<usize>::new(); count];
    for (i, inner) in components.iter().enumerate() {
        for (j, outer) in components.iter().enumerate() {
            if i == j {
                continue;
            }
            if outer.abs_volume <= inner.abs_volume
                || !outer.min.cmple(inner.min).all()
                || !outer.max.cmpge(inner.max).all()
            {
                continue;
            }
            let Some(winding) = solid_angle_winding(inner.ref_origin, &outer.triangles) else {
                return false;
            };
            if winding == outer.sign {
                enclosed_by[i].push(j);
            } else if winding != 0 {
                return false;
            }
        }
    }

    let mut outer_sign: Option<i32> = None;
    for (i, comp) in components.iter().enumerate() {
        let depth = enclosed_by[i].len();
        if depth > MAX_NESTED_SHELL_DEPTH {
            return false;
        }
        if depth == 0 {
            match outer_sign {
                Some(expected) if expected != comp.sign => return false,
                None => outer_sign = Some(comp.sign),
                _ => {}
            }
        } else {
            let mut immediate_parents = enclosed_by[i]
                .iter()
                .copied()
                .filter(|&parent| enclosed_by[parent].len() == depth - 1);
            let Some(parent) = immediate_parents.next() else {
                return false;
            };
            if immediate_parents.next().is_some() {
                return false;
            }
            // Nested shells must alternate orientation so enclosed cavities cancel
            // to zero winding and never accumulate same-sign double interiors.
            if comp.sign != -components[parent].sign {
                return false;
            }
        }
    }
    outer_sign.is_some()
}

/// Exact Van Oosterom & Strackee solid-angle winding number at `point` for a
/// strictly disjoint closed triangle shell.
fn solid_angle_winding(point: DVec3, triangles: &[[DVec3; 3]]) -> Option<i32> {
    let mut solid_angle = 0.0_f64;
    for &[v0, v1, v2] in triangles {
        let a = v0 - point;
        let b = v1 - point;
        let c = v2 - point;
        let la = a.length();
        let lb = b.length();
        let lc = c.length();
        if la <= 1.0e-12 || lb <= 1.0e-12 || lc <= 1.0e-12 {
            return None;
        }
        let numerator = a.dot(b.cross(c));
        let denominator = la * lb * lc + a.dot(b) * lc + b.dot(c) * la + c.dot(a) * lb;
        solid_angle += 2.0 * numerator.atan2(denominator);
    }
    let winding = solid_angle / (4.0 * PI);
    if !winding.is_finite() {
        return None;
    }
    let rounded = winding.round();
    if (winding - rounded).abs() > 0.1 {
        return None;
    }
    Some(rounded as i32)
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/viewport/section_box/cap_topology_tests.rs"]
mod tests;
