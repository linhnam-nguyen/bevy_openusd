//! BVH-accelerated finite-precision separation certificates for embedded shells.
//! No pair may intersect except at its exact welded common vertex or edge.
use bevy::math::DVec3;

// A wide angular margin rejects near-tangent and ill-conditioned certificates.
const MARGIN: f64 = 1.0e-9;
const SHARED_EDGE_MIN_PERP: f64 = 1.0e-7;
const LEAF_TRIANGLES: usize = 8;
const MAX_SEPARATION_PAIR_CHECKS: usize = 10_000_000;

#[derive(Debug, Clone)]
pub(super) struct BvhNode {
    pub(super) min: DVec3,
    pub(super) max: DVec3,
    max_face_index: usize,
    pub(super) kind: BvhNodeKind,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum BvhNodeKind {
    Internal { left: usize, right: usize },
    Leaf { start: usize, len: usize },
}

#[derive(Debug, Clone)]
pub(super) struct TriangleBvh {
    pub(super) nodes: Vec<BvhNode>,
    pub(super) order: Vec<usize>,
}

impl TriangleBvh {
    fn build(bounds: &[(DVec3, DVec3)]) -> Self {
        let count = bounds.len();
        let mut centroids = Vec::with_capacity(count);
        for &(min, max) in bounds {
            centroids.push((min + max) * 0.5);
        }
        let mut order: Vec<usize> = (0..count).collect();
        let mut nodes = Vec::with_capacity(count.saturating_mul(2).max(1));
        if count > 0 {
            build_node(bounds, &centroids, &mut order, 0, count, &mut nodes);
        }
        Self { nodes, order }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

fn build_node(
    bounds: &[(DVec3, DVec3)],
    centroids: &[DVec3],
    order: &mut [usize],
    start: usize,
    end: usize,
    nodes: &mut Vec<BvhNode>,
) -> usize {
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    let mut c_min = DVec3::splat(f64::INFINITY);
    let mut c_max = DVec3::splat(f64::NEG_INFINITY);
    let mut max_face_index = 0usize;
    for &idx in &order[start..end] {
        let (b_min, b_max) = bounds[idx];
        min = min.min(b_min);
        max = max.max(b_max);
        let c = centroids[idx];
        c_min = c_min.min(c);
        c_max = c_max.max(c);
        max_face_index = max_face_index.max(idx);
    }

    let node_index = nodes.len();
    let len = end - start;
    let extent = c_max - c_min;
    if len <= LEAF_TRIANGLES || extent.max_element() <= 0.0 {
        nodes.push(BvhNode {
            min,
            max,
            max_face_index,
            kind: BvhNodeKind::Leaf { start, len },
        });
        return node_index;
    }

    let axis = if extent.x >= extent.y && extent.x >= extent.z {
        0
    } else if extent.y >= extent.z {
        1
    } else {
        2
    };
    let mid = start + len / 2;
    order[start..end].select_nth_unstable_by(mid - start, |&lhs, &rhs| {
        centroids[lhs][axis]
            .total_cmp(&centroids[rhs][axis])
            .then_with(|| lhs.cmp(&rhs))
    });

    nodes.push(BvhNode {
        min,
        max,
        max_face_index,
        kind: BvhNodeKind::Leaf { start, len: 0 },
    });
    let left = build_node(bounds, centroids, order, start, mid, nodes);
    let right = build_node(bounds, centroids, order, mid, end, nodes);
    nodes[node_index].kind = BvhNodeKind::Internal { left, right };
    node_index
}

fn unit(v: DVec3) -> Option<DVec3> {
    let length = v.length();
    (length.is_finite() && length > 0.0).then(|| v / length)
}

/// The unit constraints must lie in an open hemisphere. If a separating
/// direction exists, the nearest point of their convex hull to the origin
/// lies at a vertex, edge midpoint, or face plane. Enumerate these witnesses;
/// accept only a direction which strictly separates every constraint.
fn strictly_separable(vectors: &[DVec3], hints: &[DVec3]) -> bool {
    if vectors.is_empty() {
        return false;
    }
    let verifies =
        |axis: DVec3| unit(axis).is_some_and(|axis| vectors.iter().all(|v| axis.dot(*v) > MARGIN));
    if verifies(vectors.iter().copied().sum()) {
        return true;
    }
    for &hint in hints {
        if verifies(hint) || verifies(-hint) {
            return true;
        }
    }
    for (i, &a) in vectors.iter().enumerate() {
        if verifies(a) {
            return true;
        }
        for (j, &b) in vectors.iter().enumerate().skip(i + 1) {
            if verifies(a + b) {
                return true;
            }
            for &c in vectors.iter().skip(j + 1) {
                let normal = (b - a).cross(c - a);
                if verifies(normal) || verifies(-normal) {
                    return true;
                }
            }
        }
    }
    false
}

fn pair_certified(
    a: [DVec3; 3],
    (a_min, a_max): (DVec3, DVec3),
    b: [DVec3; 3],
    (b_min, b_max): (DVec3, DVec3),
) -> bool {
    // Exact separation along a coordinate axis is a cheap certificate for
    // disjoint bounds. Equality deliberately falls through to the strict test.
    if a_max.cmplt(b_min).any() || b_max.cmplt(a_min).any() {
        return true;
    }
    let mut common = [DVec3::ZERO; 3];
    let mut common_len = 0usize;
    for &v in &a {
        if b.contains(&v) {
            common[common_len] = v;
            common_len += 1;
        }
    }
    let common = &common[..common_len];
    let mut vectors = Vec::with_capacity(9);
    let mut hints = [DVec3::ZERO; 2];
    let mut hint_len = 0usize;
    if common.is_empty() {
        // Face normals are the fastest separating-axis witnesses for disjoint triangles.
        hints[0] = (a[1] - a[0]).cross(a[2] - a[0]);
        hints[1] = (b[1] - b[0]).cross(b[2] - b[0]);
        hint_len = 2;
        // A strict separator for the Minkowski differences proves disjointness.
        for x in a {
            for y in b {
                let Some(v) = unit(x - y) else {
                    return false;
                };
                vectors.push(v);
            }
        }
    } else if common.len() <= 2 {
        // Through a shared vertex or edge: every other vertex must be strictly
        // on its own side. For an edge, solve in the perpendicular plane.
        let origin = common[0];
        let edge = if common.len() == 2 {
            unit(common[1] - origin)
        } else {
            None
        };
        if common.len() == 2 && edge.is_none() {
            return false;
        }
        for (triangle, sign) in [(a, 1.0), (b, -1.0)] {
            for point in triangle.into_iter().filter(|p| !common.contains(p)) {
                let Some(direction) = unit((point - origin) * sign) else {
                    return false;
                };
                let projected = edge.map_or(direction, |e| direction - e * direction.dot(e));
                // Near-parallel points cannot certify a shared-edge separation.
                if projected.length() <= SHARED_EDGE_MIN_PERP {
                    return false;
                }
                let Some(v) = unit(projected) else {
                    return false;
                };
                vectors.push(v);
            }
        }
    } else {
        return false;
    }
    strictly_separable(&vectors, &hints[..hint_len])
}

/// Certifies strict pairwise triangle separation using an AABB BVH (`O(N log N)`
/// on well-formed meshes) and returns the built BVH for downstream ray queries.
pub(super) fn build_embedded_bvh(vertices: &[[f32; 3]]) -> Option<TriangleBvh> {
    let faces: Vec<[DVec3; 3]> = vertices
        .chunks_exact(3)
        .map(|p| [as_double(p[0]), as_double(p[1]), as_double(p[2])])
        .collect();
    let bounds: Vec<(DVec3, DVec3)> = faces
        .iter()
        .map(|face| {
            (
                face[0].min(face[1]).min(face[2]),
                face[0].max(face[1]).max(face[2]),
            )
        })
        .collect();
    let bvh = TriangleBvh::build(&bounds);
    if bvh.is_empty() {
        return Some(bvh);
    }
    let mut stack = Vec::with_capacity(64);
    let mut pair_checks = 0usize;
    for (i, &face) in faces.iter().enumerate() {
        let (a_min, a_max) = bounds[i];
        stack.clear();
        stack.push(0usize);
        while let Some(node_idx) = stack.pop() {
            let node = &bvh.nodes[node_idx];
            if node.max_face_index <= i
                || a_max.cmplt(node.min).any()
                || node.max.cmplt(a_min).any()
            {
                continue;
            }
            match node.kind {
                BvhNodeKind::Internal { left, right } => {
                    stack.push(left);
                    stack.push(right);
                }
                BvhNodeKind::Leaf { start, len } => {
                    for &j in &bvh.order[start..start + len] {
                        if j <= i {
                            continue;
                        }
                        let b_bounds = bounds[j];
                        if a_max.cmplt(b_bounds.0).any() || b_bounds.1.cmplt(a_min).any() {
                            continue;
                        }
                        pair_checks += 1;
                        if pair_checks > MAX_SEPARATION_PAIR_CHECKS {
                            return None;
                        }
                        if !pair_certified(face, (a_min, a_max), faces[j], b_bounds) {
                            return None;
                        }
                    }
                }
            }
        }
    }
    Some(bvh)
}

// Convert authored f32 coordinates to f64 before subtraction.
pub(super) fn as_double(v: [f32; 3]) -> DVec3 {
    DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]))
}
