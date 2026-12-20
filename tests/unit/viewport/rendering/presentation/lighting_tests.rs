use super::*;

#[test]
fn default_light_is_upper_left_and_toward_observer() {
    let light = key_rotation(Quat::IDENTITY).unwrap();
    let expected = Vec3::new(-0.5, 0.5_f32.sqrt(), 0.5);
    assert!((light * Vec3::Z - expected).length() < 1e-5);
    assert!((light * Vec3::NEG_Z + expected).length() < 1e-5);
}

#[test]
fn key_follows_camera_yaw_pitch_and_roll() {
    let camera = Quat::from_euler(EulerRot::YXZ, 1.2, -0.5, 0.7);
    let identity = key_rotation(Quat::IDENTITY).unwrap();
    let moved = key_rotation(camera).unwrap();
    assert!((moved * Vec3::Z - camera * (identity * Vec3::Z)).length() < 1e-5);
}

#[test]
fn malformed_camera_basis_rejects_without_defaulting_to_world_light() {
    assert!(key_rotation(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0)).is_none());
    assert!(key_rotation(Quat::from_xyzw(0.0, 0.0, 0.0, 0.0)).is_none());
    assert!(key_rotation(Quat::from_xyzw(0.0, 0.0, 0.0, 2.0)).is_none());
}

#[test]
fn inactive_and_multicamera_states_do_not_mutate_source_lights() {
    use crate::viewport::rendering::occlusion::LightingAdmissionSet;
    #[derive(Resource, Default)]
    struct Observed(bool);
    fn observe(settings: Res<ViewerSettingsState>, mut observed: ResMut<Observed>) {
        observed.0 = settings.0.camera_relative_lighting_admitted;
    }
    let mut app = App::new();
    app.init_resource::<CameraRelativeLighting>()
        .init_resource::<ViewerSettingsState>()
        .init_resource::<DisplayToggles>()
        .init_resource::<CameraMount>()
        .init_resource::<Observed>()
        .add_systems(
            PostUpdate,
            sync_camera_relative_lighting.in_set(LightingAdmissionSet),
        )
        .add_systems(PostUpdate, observe.after(LightingAdmissionSet));
    let light = app
        .world_mut()
        .spawn(DirectionalLight {
            illuminance: 1234.0,
            shadow_maps_enabled: true,
            ..default()
        })
        .id();
    let primary = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Projection::default(),
            ArcballCamera::default(),
            Transform::IDENTITY,
        ))
        .id();
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .environment
        .camera_relative_lighting = true;
    app.update();
    assert!(app.world().resource::<Observed>().0);
    assert_eq!(
        app.world().resource::<CameraRelativeLighting>().camera,
        Some(primary)
    );
    let key = app
        .world()
        .resource::<CameraRelativeLighting>()
        .key_light
        .unwrap();
    assert!(app.world().get::<CameraRelativeKeyLight>(key).is_some());
    app.world_mut()
        .get_mut::<DirectionalLight>(light)
        .unwrap()
        .illuminance = 4321.0;
    // Mounting an authored camera retains the ArcballCamera component.
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Mounted {
        prim_path: "/AuthoredCamera".into(),
    };
    app.update();
    assert!(app.world().get::<ArcballCamera>(primary).is_some());
    assert!(!app.world().resource::<Observed>().0);
    assert!(
        app.world()
            .resource::<CameraRelativeLighting>()
            .camera
            .is_none()
    );
    assert!(
        !app.world()
            .resource::<ViewerSettingsState>()
            .0
            .camera_relative_lighting_admitted
    );
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Arcball;
    app.update();
    assert!(app.world().resource::<Observed>().0);
    assert_eq!(
        app.world().resource::<CameraRelativeLighting>().camera,
        Some(primary)
    );
    let key = app
        .world()
        .resource::<CameraRelativeLighting>()
        .key_light
        .unwrap();
    let other = app.world_mut().spawn(Camera3d::default()).id();
    app.update();
    assert!(!app.world().resource::<Observed>().0);
    assert!(
        app.world()
            .resource::<CameraRelativeLighting>()
            .camera
            .is_none()
    );
    assert!(app.world().get_entity(key).is_err());
    assert_eq!(
        app.world()
            .get::<DirectionalLight>(light)
            .unwrap()
            .illuminance,
        4321.0
    );
    app.world_mut().entity_mut(other).despawn();
    app.update();
    assert!(app.world().resource::<Observed>().0);
    assert_eq!(
        app.world().resource::<CameraRelativeLighting>().camera,
        Some(primary)
    );
    app.world_mut()
        .resource_mut::<ViewerSettingsState>()
        .0
        .environment
        .camera_relative_lighting = false;
    app.update();
    assert!(!app.world().resource::<Observed>().0);
    assert!(
        app.world()
            .resource::<CameraRelativeLighting>()
            .camera
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<DirectionalLight>(light)
            .unwrap()
            .illuminance,
        4321.0
    );
}
