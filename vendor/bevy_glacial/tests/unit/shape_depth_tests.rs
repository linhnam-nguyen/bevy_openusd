use super::*;

fn point(x: f32, y: f32, depth: f32) -> ProjectedPoint {
    ProjectedPoint {
        pos: Pos2::new(x, y),
        depth,
    }
}

#[test]
fn depth_varies_across_a_projected_face() {
    let points = [
        point(0., 0., 0.2),
        point(10., 0., 0.4),
        point(10., 10., 0.6),
        point(0., 10., 0.4),
    ];
    let (origin, dx, dy) = depth_plane(&points).unwrap();
    assert!((origin.depth + 5. * dx + 5. * dy - 0.4).abs() < 1e-5);
}

#[test]
fn stroke_fringe_uses_the_nearest_segment_depth() {
    let points = [point(0., 0., 0.1), point(10., 0., 0.9)];
    assert!((nearest_segment_depth(&points, Pos2::new(5., 2.), false) - 0.5).abs() < 1e-5);
}

#[test]
fn invalid_projection_is_distinct_from_empty_shape() {
    let empty = DepthMesh::default();
    let invalid = DepthMesh::invalid_projection();
    assert!(!empty.invalid_projection);
    assert!(invalid.invalid_projection);
    assert!(invalid.mesh.indices.is_empty());
}
