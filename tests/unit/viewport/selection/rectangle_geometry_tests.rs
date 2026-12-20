use super::*;

fn rect(start: [f64; 2], end: [f64; 2]) -> SelectionRectangle {
    SelectionRectangle::from_content_pixels(
        DVec2::from_array(start),
        DVec2::from_array(end),
        DVec2::splat(100.0),
    )
    .unwrap()
}

fn query() -> GeometryQuery {
    GeometryQuery::new(rect([25.0, 25.0], [75.0, 75.0]), DMat4::IDENTITY, 100).unwrap()
}

fn triangle(xy: [[f64; 2]; 3]) -> [DVec3; 3] {
    xy.map(|[x, y]| DVec3::new(x, y, 0.5))
}

#[test]
fn directions_and_top_left_css_coordinates() {
    let window = rect([10.0, 20.0], [70.0, 80.0]);
    let crossing = rect([70.0, 80.0], [10.0, 20.0]);
    assert_eq!(window.direction, Direction::Window);
    assert_eq!(crossing.direction, Direction::Crossing);
    assert_eq!(window.min_ndc, crossing.min_ndc);
    assert_eq!(window.max_ndc, crossing.max_ndc);
    assert!((window.min_ndc - DVec2::new(-0.8, -0.6)).length() < 1e-12);
    assert!((window.max_ndc - DVec2::new(0.4, 0.6)).length() < 1e-12);
    let clamped = rect([10.0, 20.0], [120.0, -50.0]);
    assert_eq!(clamped.max_ndc, DVec2::ONE);
}

#[test]
fn invalid_rectangles_are_not_empty_successes() {
    for (start, end, size) in [
        (DVec2::ZERO, DVec2::ZERO, DVec2::ONE),
        (DVec2::splat(-1.0), DVec2::ONE, DVec2::ONE),
        (DVec2::ZERO, DVec2::ONE, DVec2::ZERO),
        (DVec2::new(f64::NAN, 0.0), DVec2::ONE, DVec2::ONE),
        (DVec2::ZERO, DVec2::new(0.0, 1.0), DVec2::ONE),
    ] {
        assert_eq!(
            SelectionRectangle::from_content_pixels(start, end, size).unwrap_err(),
            GeometryError::InvalidRectangle,
        );
    }
}

#[test]
fn actual_triangle_excludes_projected_aabb_false_positive() {
    // The AABB overlaps the upper-right rectangle corner, but x+y>=1.2
    // for the entire triangle while x+y<=1.0 for the rectangle.
    let mut query = query();
    let points = triangle([[0.2, 1.0], [1.0, 0.2], [1.0, 1.0]]);
    assert!(
        query
            .may_intersect_bounds(DVec3::new(0.2, 0.2, 0.5), DVec3::new(1.0, 1.0, 0.5), &[],)
            .unwrap()
    );
    assert_eq!(
        query.triangle(points, &[]).unwrap(),
        SurfaceRelation::Outside
    );
}

#[test]
fn crossing_does_not_require_any_original_vertex_inside() {
    let mut query = query();
    let points = triangle([[-2.0, -0.1], [2.0, -0.1], [0.0, 2.0]]);
    assert_eq!(
        query.triangle(points, &[]).unwrap(),
        SurfaceRelation::Intersecting
    );
}

#[test]
fn retained_geometry_and_multipart_containment() {
    let mut query = query();
    let inside = triangle([[-0.2, -0.2], [0.2, -0.2], [0.0, 0.2]]);
    let outside = triangle([[0.8, -0.2], [0.9, -0.2], [0.9, 0.2]]);
    let mut coverage = OccurrenceCoverage::default();
    coverage.include(query.triangle(inside, &[]).unwrap());
    assert!(coverage.qualifies(Direction::Window));
    assert!(coverage.qualifies(Direction::Crossing));
    coverage.include(query.triangle(outside, &[]).unwrap());
    assert!(!coverage.qualifies(Direction::Window));
    assert!(coverage.qualifies(Direction::Crossing));
    let mut clipped = OccurrenceCoverage::default();
    let plane = DVec4::new(-1.0, 0.0, 0.0, 0.4);
    clipped.include(query.triangle(inside, &[plane]).unwrap());
    clipped.include(query.triangle(outside, &[plane]).unwrap());
    assert!(clipped.qualifies(Direction::Window));
    let mut empty = OccurrenceCoverage::default();
    empty.include(query.triangle(outside, &[plane]).unwrap());
    assert!(!empty.qualifies(Direction::Window));
    assert!(!empty.qualifies(Direction::Crossing));
}

#[test]
fn crop_and_section_planes_intersect_the_retained_geometry() {
    let mut query = query();
    let source = triangle([[-0.9, -0.4], [0.9, -0.4], [0.0, 0.4]]);
    let crop = DVec4::new(1.0, 0.0, 0.0, 0.3); // x>=-0.3
    let section = DVec4::new(-1.0, 0.0, 0.0, 0.3); // x<=0.3
    assert_eq!(
        query.triangle(source, &[]).unwrap(),
        SurfaceRelation::Intersecting
    );
    assert_eq!(
        query.triangle(source, &[crop, section]).unwrap(),
        SurfaceRelation::Contained
    );
    assert_eq!(
        query
            .triangle(source, &[DVec4::new(0.0, 1.0, 0.0, -0.8)])
            .unwrap(),
        SurfaceRelation::Empty
    );
}

#[test]
fn reverse_z_near_clipping_precedes_projection() {
    // Infinite reverse-Z perspective with near=1: clip=[x,y,1,-z].
    let perspective = DMat4::from_cols(DVec4::X, DVec4::Y, -DVec4::W, DVec4::Z);
    let mut query = GeometryQuery::new(rect([25.0, 25.0], [75.0, 75.0]), perspective, 10).unwrap();
    let points = [
        DVec3::new(0.0, 0.0, 0.2),
        DVec3::new(-0.2, -0.2, -2.0),
        DVec3::new(0.2, -0.2, -2.0),
    ];
    assert_eq!(
        query.triangle(points, &[]).unwrap(),
        SurfaceRelation::Contained
    );
    let behind = points.map(|point| DVec3::new(point.x, point.y, 0.5));
    assert_eq!(query.triangle(behind, &[]).unwrap(), SurfaceRelation::Empty);
}

#[test]
fn depth_and_offscreen_geometry_are_distinguished() {
    let mut query = query();
    let inside = triangle([[-0.2, -0.2], [0.2, -0.2], [0.0, 0.2]]);
    let far = inside.map(|p| DVec3::new(p.x, p.y, -0.1));
    assert_eq!(query.triangle(far, &[]).unwrap(), SurfaceRelation::Empty);
    let offscreen = triangle([[1.1, -0.2], [1.2, -0.2], [1.2, 0.2]]);
    assert_eq!(
        query.triangle(offscreen, &[]).unwrap(),
        SurfaceRelation::Outside
    );
    assert!(
        !query
            .may_intersect_bounds(DVec3::new(1.1, -0.2, 0.5), DVec3::new(1.2, 0.2, 0.5), &[])
            .unwrap()
    );
}

#[test]
fn boundary_contact_and_qualified_segments() {
    let mut query = query();
    let touching = triangle([[0.5, 0.0], [0.9, -0.2], [0.9, 0.2]]);
    assert_eq!(
        query.triangle(touching, &[]).unwrap(),
        SurfaceRelation::Intersecting
    );
    let segment = [DVec3::new(-0.9, 0.0, 0.5), DVec3::new(0.9, 0.0, 0.5)];
    assert_eq!(
        query.segment(segment, &[]).unwrap(),
        SurfaceRelation::Intersecting
    );
    let planes = [
        DVec4::new(1.0, 0.0, 0.0, 0.25),
        DVec4::new(-1.0, 0.0, 0.0, 0.25),
    ];
    assert_eq!(
        query.segment(segment, &planes).unwrap(),
        SurfaceRelation::Contained
    );
}

#[test]
fn invalid_geometry_planes_and_exhausted_budget_are_errors() {
    let rect = rect([25.0, 25.0], [75.0, 75.0]);
    assert_eq!(
        GeometryQuery::new(rect, DMat4::ZERO, 10).unwrap_err(),
        GeometryError::InvalidView
    );
    let mut query = GeometryQuery::new(rect, DMat4::IDENTITY, 3).unwrap();
    let inside = triangle([[-0.2, -0.2], [0.2, -0.2], [0.0, 0.2]]);
    assert_eq!(
        query
            .triangle([DVec3::splat(f64::NAN), inside[1], inside[2]], &[])
            .unwrap_err(),
        GeometryError::InvalidGeometry
    );
    assert_eq!(
        query.triangle(inside, &[DVec4::ZERO]).unwrap_err(),
        GeometryError::InvalidPlane
    );
    assert_eq!(
        query.triangle(inside, &[]).unwrap(),
        SurfaceRelation::Contained
    );
    assert_eq!(
        query.triangle(inside, &[]).unwrap_err(),
        GeometryError::BudgetExceeded
    );
}

#[test]
fn multipart_coverage_only_early_exits_when_result_is_final() {
    let mut coverage = OccurrenceCoverage::default();
    coverage.include(SurfaceRelation::Contained);
    assert!(!coverage.decided(Direction::Window));
    assert!(coverage.decided(Direction::Crossing));
    coverage.include(SurfaceRelation::Outside);
    assert!(coverage.decided(Direction::Window));
    assert!(!coverage.qualifies(Direction::Window));
    assert!(coverage.qualifies(Direction::Crossing));
    let mut coverage = OccurrenceCoverage::default();
    coverage.include(SurfaceRelation::Empty);
    assert!(!coverage.decided(Direction::Window));
    assert!(!coverage.decided(Direction::Crossing));
}
