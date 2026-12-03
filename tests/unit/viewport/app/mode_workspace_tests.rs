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
