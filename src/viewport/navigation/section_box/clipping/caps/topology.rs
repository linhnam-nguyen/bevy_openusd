//! Qualify closed, consistently oriented triangle shells before stencil counting.
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};

// A nonzero winding cannot alias zero in an 8-bit stencil if there are fewer
// than 256 possible crossings. This deliberately narrow initial admission is
// replaced only after a stronger embedded-solid/winding bound is established.
const MAX_STENCIL_TRIANGLES: usize = 255;

#[derive(Debug)]
pub(super) struct ClosedGeometry {
    pub(super) vertices: Vec<[f32; 3]>,
    pub(super) min: Vec3,
    pub(super) max: Vec3,
}

pub(super) fn qualify_mesh(mesh: &Mesh) -> Option<ClosedGeometry> {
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
    for i in 0..count {
        let index = match indices {
            Some(Indices::U16(values)) => usize::from(*values.get(i)?),
            Some(Indices::U32(values)) => usize::try_from(*values.get(i)?).ok()?,
            None => i,
        };
        triangles.push(*positions.get(index)?);
    }
    qualify_triangles(triangles)
}

fn qualify_triangles(vertices: Vec<[f32; 3]>) -> Option<ClosedGeometry> {
    if vertices.is_empty() || vertices.len() % 3 != 0 || vertices.len() / 3 > MAX_STENCIL_TRIANGLES
    {
        return None;
    }
    // Exact-position weld handles split normals/UV seams without bridging a gap.
    let mut welded = HashMap::<[u32; 3], usize>::new();
    let mut edges = HashMap::<(usize, usize), (u32, i32)>::new();
    let mut links = HashMap::<usize, Vec<(usize, usize)>>::new();
    let mut faces = HashSet::new();
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for face in vertices.chunks_exact(3) {
        let p = [
            Vec3::from_array(face[0]),
            Vec3::from_array(face[1]),
            Vec3::from_array(face[2]),
        ];
        if p.iter().any(|p| !p.is_finite()) {
            return None;
        }
        let area = (p[1] - p[0])
            .as_dvec3()
            .cross((p[2] - p[0]).as_dvec3())
            .length_squared();
        if !area.is_finite() || area <= 0.0 {
            return None;
        }
        let mut ids = [0; 3];
        for (i, p) in p.into_iter().enumerate() {
            min = min.min(p);
            max = max.max(p);
            let key = p.to_array().map(|x| if x == 0.0 { 0 } else { x.to_bits() });
            let next = welded.len();
            ids[i] = *welded.entry(key).or_insert(next);
        }
        let mut unordered = ids;
        unordered.sort_unstable();
        if unordered[0] == unordered[1] || unordered[1] == unordered[2] || !faces.insert(unordered)
        {
            return None;
        }
        for i in 0..3 {
            let (a, b, c) = (ids[i], ids[(i + 1) % 3], ids[(i + 2) % 3]);
            let (key, sign) = if a < b { ((a, b), 1) } else { ((b, a), -1) };
            let edge = edges.entry(key).or_default();
            edge.0 += 1;
            edge.1 += sign;
            if edge.0 > 2 {
                return None;
            }
            links.entry(a).or_default().push((b, c));
        }
    }
    if edges
        .values()
        .any(|&(count, winding)| count != 2 || winding != 0)
    {
        return None;
    }
    // Every vertex link must be one cycle, not two shells pinched at a vertex.
    for link in links.values() {
        let mut neighbors = HashMap::<usize, Vec<usize>>::new();
        for &(a, b) in link {
            neighbors.entry(a).or_default().push(b);
            neighbors.entry(b).or_default().push(a);
        }
        if neighbors.values().any(|n| n.len() != 2) {
            return None;
        }
        let mut stack = vec![*neighbors.keys().next()?];
        let mut visited = HashSet::new();
        while let Some(node) = stack.pop() {
            if visited.insert(node) {
                stack.extend(neighbors.get(&node)?.iter().copied());
            }
        }
        if visited.len() != neighbors.len() {
            return None;
        }
    }
    // Disconnected shells (including nested shells with unknown cavity
    // orientation) are outside the trial contract, even if each is manifold.
    let mut connected = HashSet::new();
    let mut stack = vec![*links.keys().next()?];
    while let Some(node) = stack.pop() {
        if connected.insert(node) {
            for &(a, b) in links.get(&node)? {
                stack.extend([a, b]);
            }
        }
    }
    if connected.len() != welded.len() {
        return None;
    }
    if !super::embedded::embedded_shell(&vertices) {
        return None;
    }
    Some(ClosedGeometry { vertices, min, max })
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/viewport/section_box/cap_topology_tests.rs"]
mod tests;
