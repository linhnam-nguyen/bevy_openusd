use super::*;
#[test]
fn crop_viewpoint_round_trip_and_validation() {
    let pose = CropBoxPose {
        center: [4., 5., 6.],
        half_extents: [1., 2., 3.],
        rotation_xyzw: [0., 0., 0., 2.],
    };
    let pose = pose.validated().unwrap();
    assert_eq!(pose.rotation_xyzw, [0., 0., 0., 1.]);
    let state = CropViewState {
        pose: Some(pose),
        section_caps_supported: false,
        surface_clipping_active: true,
        unsupported_surface_count: 0,
    };
    let encoded = serde_json::to_string(&state).unwrap();
    assert_eq!(
        serde_json::from_str::<CropViewState>(&encoded).unwrap(),
        state
    );
    assert!(
        CropBoxPose {
            half_extents: [0., 1., 2.],
            ..pose
        }
        .validated()
        .is_none()
    );
    assert!(
        CropBoxPose {
            rotation_xyzw: [0.; 4],
            ..pose
        }
        .validated()
        .is_none()
    );
    assert!(
        CropBoxPose {
            center: [f32::NAN, 1., 2.],
            ..pose
        }
        .validated()
        .is_none()
    );
}
