//! Preserve projected depth through the existing screen-space tessellator.
use emath::Pos2;
use epaint::Mesh;

#[derive(Clone, Copy)]
pub(crate) struct ProjectedPoint {
    pub pos: Pos2,
    pub depth: f32,
}

#[derive(Default)]
pub(crate) struct DepthMesh {
    pub mesh: Mesh,
    pub depths: Vec<f32>,
    pub invalid_projection: bool,
}

impl DepthMesh {
    pub(crate) fn invalid_projection() -> Self {
        Self {
            invalid_projection: true,
            ..Default::default()
        }
    }

    pub(crate) fn new(mesh: Mesh, points: &[ProjectedPoint], filled: bool, closed: bool) -> Self {
        let plane = filled.then(|| depth_plane(points)).flatten();
        let depths = mesh
            .vertices
            .iter()
            .map(|vertex| {
                plane
                    .map(|(origin, dx, dy)| {
                        let offset = vertex.pos - origin.pos;
                        origin.depth + dx * offset.x + dy * offset.y
                    })
                    .unwrap_or_else(|| nearest_segment_depth(points, vertex.pos, closed))
                    .clamp(0.0, 1.0)
            })
            .collect();
        Self {
            mesh,
            depths,
            invalid_projection: false,
        }
    }
}

/// NDC depth is affine over a projected planar polygon, including perspective.
/// Find a well-conditioned basis rather than extrapolate from a skinny triple.
fn depth_plane(points: &[ProjectedPoint]) -> Option<(ProjectedPoint, f32, f32)> {
    let origin = *points.first()?;
    let b = *points.iter().max_by(|a, b| {
        a.pos
            .distance_sq(origin.pos)
            .total_cmp(&b.pos.distance_sq(origin.pos))
    })?;
    let u = b.pos - origin.pos;
    let det = |p: &ProjectedPoint| {
        let v = p.pos - origin.pos;
        u.x * v.y - u.y * v.x
    };
    let c = *points
        .iter()
        .max_by(|a, b| det(a).abs().total_cmp(&det(b).abs()))?;
    let v = c.pos - origin.pos;
    let d = det(&c);
    if !d.is_finite() || d.abs() < 1.0e-5 {
        return None;
    }
    let du = b.depth - origin.depth;
    let dv = c.depth - origin.depth;
    let dx = (du * v.y - dv * u.y) / d;
    let dy = (u.x * dv - v.x * du) / d;
    (dx.is_finite() && dy.is_finite()).then_some((origin, dx, dy))
}

/// Expanded strokes and antialias fringe use depth of the nearest segment.
fn nearest_segment_depth(points: &[ProjectedPoint], position: Pos2, closed: bool) -> f32 {
    let mut best = (f32::INFINITY, points.first().map_or(0.0, |p| p.depth));
    let mut visit = |a: ProjectedPoint, b: ProjectedPoint| {
        let delta = b.pos - a.pos;
        let len = delta.length_sq();
        let t = if len > 0.0 {
            ((position - a.pos).dot(delta) / len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let distance = position.distance_sq(a.pos + delta * t);
        if distance < best.0 {
            best = (distance, a.depth + (b.depth - a.depth) * t);
        }
    };
    for pair in points.windows(2) {
        visit(pair[0], pair[1]);
    }
    if closed && let Some((last, first)) = points.last().zip(points.first()) {
        visit(*last, *first);
    }
    best.1
}

#[cfg(test)]
#[path = "../../../tests/unit/shape_depth_tests.rs"]
mod tests;
