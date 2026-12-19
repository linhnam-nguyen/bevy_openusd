use super::*;
#[test]
fn crop_fit_is_independent_and_restore_is_validated() {
    let mut crop = ViewportCrop::default();
    let mut section = SectionBoxState::default();
    section.enabled = true;
    crop.fit(4, Vec3::new(-2., -1., 0.), Vec3::new(4., 3., 2.))
        .unwrap();
    let pose = crop.read_model().pose.unwrap();
    assert_eq!(pose.center, [1., 1., 1.]);
    section.transform.translation = Vec3::splat(100.);
    assert_eq!(crop.read_model().pose, Some(pose));
    assert!(
        crop.restore(
            4,
            CropBoxPose {
                half_extents: [0.; 3],
                ..pose
            }
        )
        .is_err()
    );
    assert_eq!(crop.read_model().pose, Some(pose));
    crop.retire_unless(Some(5));
    assert!(!crop.enabled());
    assert!(section.enabled);
    crop.restore(5, pose).unwrap();
    assert_eq!(crop.read_model().pose, Some(pose));
    crop.clear();
    assert!(!crop.enabled());
    assert!(section.enabled);
}
