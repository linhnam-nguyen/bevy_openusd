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
        ..Default::default()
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

#[test]
fn crop_view_state_preserves_uncapped_surface_count_and_defaults_legacy_payloads() {
    let legacy_json = r#"{"pose":null,"section_caps_supported":true,"surface_clipping_active":true,"unsupported_surface_count":1}"#;
    let legacy: CropViewState = serde_json::from_str(legacy_json).expect("decode legacy payload");
    let legacy_value = serde_json::to_value(legacy).expect("serialize legacy state");
    assert_eq!(
        legacy_value.get("uncapped_surface_count"),
        Some(&serde_json::json!(0)),
        "missing uncapped_surface_count in legacy JSON must default to 0"
    );

    let with_uncapped_json = r#"{"pose":null,"section_caps_supported":true,"surface_clipping_active":true,"unsupported_surface_count":0,"uncapped_surface_count":3}"#;
    let decoded: CropViewState =
        serde_json::from_str(with_uncapped_json).expect("decode uncapped payload");
    let round_trip = serde_json::to_value(decoded).expect("re-encode uncapped payload");
    assert_eq!(
        round_trip.get("uncapped_surface_count"),
        Some(&serde_json::json!(3)),
        "uncapped_surface_count must round-trip through CropViewState"
    );
}
