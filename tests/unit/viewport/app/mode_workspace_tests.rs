use super::{CameraPose, ProjectionPose};
use viewport_protocol::CameraSource;

fn pose() -> CameraPose {
    CameraPose { focus: [0.0; 3], translation: [0.0, 0.0, 5.0], rotation: [0.0, 0.0, 0.0, 1.0],
        yaw: 0.0, elevation: 0.0, distance: 5.0,
        projection: ProjectionPose::Perspective { fov: 1.0 }, source: CameraSource::Arcball }
}

#[test]
fn transferable_camera_round_trips_without_changing_pose() {
    let original = pose();
    let recovered: CameraPose = serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
    recovered.validate().unwrap();
    assert_eq!(recovered.focus, original.focus);
    assert_eq!(recovered.translation, original.translation);
    assert_eq!(recovered.rotation, original.rotation);
    assert_eq!(recovered.distance, original.distance);
}

#[test]
fn invalid_camera_cannot_authorize_workspace_transfer() {
    let mut invalid = pose();
    invalid.rotation = [0.0; 4];
    assert!(invalid.validate().is_err());
    invalid = pose();
    invalid.distance = f32::NAN;
    assert!(invalid.validate().is_err());
    invalid = pose();
    invalid.projection = ProjectionPose::Orthographic { scale: 0.0 };
    assert!(invalid.validate().is_err());
}

#[test]
fn applied_camera_must_still_match_at_the_final_receipt_boundary() {
    use bevy::{camera::{PerspectiveProjection, Projection}, prelude::*};
    use crate::viewport::navigation::camera::{ArcballCamera, CameraMount};
    let mut world = World::new();
    world.insert_resource(CameraMount::Arcball);
    let original = pose();
    let entity = world.spawn((ArcballCamera::default(), Transform::IDENTITY,
        Projection::Perspective(PerspectiveProjection::default()))).id();
    original.apply(&mut world).expect("apply authoritative pose");
    assert!(original.matches(&mut world).expect("inspect actual camera"));
    world.entity_mut(entity).get_mut::<Transform>().unwrap().translation.x += 1.0;
    assert!(!original.matches(&mut world).expect("detect changed camera"));
    original.apply(&mut world).unwrap();
    assert!(original.matches(&mut world).unwrap());
}
