use super::*;

#[test]
fn geometric_face_normal_handles_nonuniform_scaling() {
    let tri = [Vec3::ZERO, Vec3::new(2., 0., 1.), Vec3::new(0., 3., 1.)];
    let normal = face_normal(tri).unwrap();
    assert!(normal.dot(tri[1] - tri[0]).abs() < 1e-6);
    assert!(normal.dot(tri[2] - tri[0]).abs() < 1e-6);
    assert!(face_normal([Vec3::ZERO; 3]).is_none());
}

#[test]
fn alignment_preserves_projection_and_centres_pick() {
    let rig = ArcballCamera {
        distance: 4.,
        ..Default::default()
    };
    let transform = Transform::from_xyz(0., 0., 10.);
    let point = Vec3::new(2., 1., 0.);
    let perspective = Projection::Perspective(PerspectiveProjection::default());
    let next = aligned_rig(&rig, &transform, &perspective, point, Vec3::NEG_Z).unwrap();
    assert_eq!(next.focus, point);
    assert_eq!(next.distance, 10.);
    let mut result = Transform::IDENTITY;
    crate::viewport::navigation::camera::apply_rig(&next, &mut result);
    assert!(result.forward().as_vec3().dot(Vec3::NEG_Z) > 0.9999);
    let ortho = Projection::Orthographic(OrthographicProjection::default_3d());
    assert_eq!(
        aligned_rig(&rig, &transform, &ortho, point, Vec3::Y)
            .unwrap()
            .distance,
        4.
    );
    assert!(aligned_rig(&rig, &transform, &perspective, Vec3::Z * 11., Vec3::Z).is_none());
}
