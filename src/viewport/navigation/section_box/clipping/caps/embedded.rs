//! Conservative finite-precision separation certificates for the bounded trial.
//! No pair may intersect except at its exact welded common vertex or edge.
use bevy::math::DVec3;

// A wide angular margin rejects near-tangent and ill-conditioned certificates.
// This is deliberately not a general exact-predicate CAD solid validator.
const MARGIN: f64 = 1.0e-9;

fn unit(v: DVec3) -> Option<DVec3> {
    let length = v.length();
    (length.is_finite() && length > 0.0).then(|| v / length)
}

/// The unit constraints must lie in an open hemisphere. If a separating
/// direction exists, the nearest point of their convex hull to the origin
/// lies at a vertex, edge midpoint, or face plane. Enumerate these witnesses;
/// accept only a direction which strictly separates every constraint.
fn strictly_separable(vectors: &[DVec3]) -> bool {
    if vectors.is_empty() {
        return false;
    }
    let verifies =
        |axis: DVec3| unit(axis).is_some_and(|axis| vectors.iter().all(|v| axis.dot(*v) > MARGIN));
    if verifies(vectors.iter().copied().sum()) {
        return true;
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

fn pair_certified(a: [DVec3; 3], b: [DVec3; 3]) -> bool {
    // Exact separation along a coordinate axis is a cheap certificate for
    // disjoint bounds. Equality deliberately falls through to the strict test.
    let bounds = |p: [DVec3; 3]| (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
    let (a_min, a_max) = bounds(a);
    let (b_min, b_max) = bounds(b);
    if a_max.cmplt(b_min).any() || b_max.cmplt(a_min).any() {
        return true;
    }
    let common: Vec<_> = a.iter().copied().filter(|v| b.contains(v)).collect();
    let mut vectors = Vec::with_capacity(9);
    if common.is_empty() {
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
                if projected.length() <= 1.0e-5 {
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
    strictly_separable(&vectors)
}

/// The caller already bounds triangle count and checks topology. Exact-position
/// weld plus strict pairwise separation certifies the trial's embedded shell;
/// ambiguous or numerically marginal geometry is rejected, not repaired.
pub(super) fn embedded_shell(vertices: &[[f32; 3]]) -> bool {
    let faces: Vec<_> = vertices
        .chunks_exact(3)
        .map(|p| [as_double(p[0]), as_double(p[1]), as_double(p[2])])
        .collect();
    for (i, &face) in faces.iter().enumerate() {
        for &other in &faces[i + 1..] {
            if !pair_certified(face, other) {
                return false;
            }
        }
    }
    true
}

// Convert authored f32 coordinates to f64 before subtraction.
fn as_double(v: [f32; 3]) -> DVec3 {
    DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]))
}
