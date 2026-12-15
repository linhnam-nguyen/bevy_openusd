use super::*;

#[test]
fn world_space_box_plane_contract() {
    let planes = [Vec4::new(1.0, 0.0, 0.0, 0.0)];
    let test = |x| {
        classify_box(
            &planes,
            Mat4::from_translation(Vec3::new(x, 0.0, 0.0)),
            Vec3::ZERO,
            Vec3::ONE,
        )
    };
    assert_eq!(test(3.0), VolumeRelation::Inside);
    assert_eq!(test(-3.0), VolumeRelation::Outside);
    assert_eq!(test(-1.0), VolumeRelation::Intersecting);
    let scaled = Mat4::from_scale_rotation_translation(
        Vec3::new(4.0, 1.0, 1.0),
        bevy::math::Quat::IDENTITY,
        Vec3::new(-3.0, 0.0, 0.0),
    );
    assert_eq!(
        classify_box(&planes, scaled, Vec3::ZERO, Vec3::ONE),
        VolumeRelation::Intersecting
    );
}

#[test]
fn invalid_plane_does_not_remove_geometry() {
    assert_eq!(conservative_plane(Vec4::splat(f32::NAN)), Vec4::W);
    assert_eq!(
        classify_box(&[Vec4::ZERO], Mat4::IDENTITY, Vec3::ZERO, Vec3::ONE),
        VolumeRelation::Intersecting
    );
    assert_eq!(
        conservative_plane(Vec4::new(2.0, 0.0, 0.0, 4.0)),
        Vec4::new(1.0, 0.0, 0.0, 2.0)
    );
}
