use super::*;

#[test]
fn pole_rig_uses_a_stable_up_axis() {
    let cam = ArcballCamera {
        elevation: core::f32::consts::FRAC_PI_2,
        ..Default::default()
    };
    let mut transform = Transform::default();
    apply_rig(&cam, &mut transform);
    assert!(transform.rotation.is_finite());
}

#[test]
fn orientation_publisher_emits_initial_orientation_once_and_then_stays_idle() {
    let mut app = App::new();
    app.init_resource::<Time>()
        .init_resource::<CameraOrientationState>()
        .init_resource::<ViewportEventOutbox>()
        .add_systems(Update, publish_camera_orientation);
    app.world_mut()
        .spawn((Camera3d::default(), Transform::default()));

    app.update();
    let first = app
        .world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .pop()
        .expect("the initial live camera orientation is published");
    let expected = CameraOrientationReadModel {
        projection: Some(viewport_protocol::CameraProjectionMode::Perspective),
        ..CameraOrientationReadModel::default()
    };
    assert!(matches!(
        first.event,
        ViewportEvent::CameraOrientationChanged { orientation } if orientation == expected
    ));

    app.update();
    assert!(
        app.world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .is_none()
    );
}

#[test]
fn orientation_publisher_drops_nonfinite_camera_rotations() {
    let mut app = App::new();
    app.init_resource::<Time>()
        .init_resource::<CameraOrientationState>()
        .init_resource::<ViewportEventOutbox>()
        .add_systems(Update, publish_camera_orientation);
    app.world_mut().spawn((
        Camera3d::default(),
        Transform {
            rotation: Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0),
            ..Default::default()
        },
    ));

    app.update();
    assert!(
        app.world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .is_none()
    );
}

#[test]
fn pan_orbit_camera_preserves_focus_on_scroll_and_respects_ui_capture() {
    use crate::viewport::navigation::input::{HostUiInputCapture, ViewportNavigationInput};
    use bevy::camera::{Projection, RenderTargetInfo};

    let mut app = App::new();
    app.add_message::<bevy::window::RequestRedraw>();
    app.add_plugins(MinimalPlugins);
    app.init_resource::<CameraMount>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<HostUiInputCapture>()
        .init_resource::<PreparedCameraMotion>()
        .add_systems(
            PreUpdate,
            integrate_pan_orbit_camera
                .run_if(arcball_is_active)
                .in_set(SyncCameraPosition),
        )
        .add_systems(
            PreUpdate,
            sync_arcball_from_pan_orbit
                .run_if(arcball_is_active)
                .after(SyncCameraPosition),
        )
        .add_systems(Update, drive_pan_orbit_camera.run_if(arcball_is_active));

    let initial_arcball = ArcballCamera {
        focus: Vec3::new(1.0, 2.0, -3.0),
        distance: 10.0,
        ..Default::default()
    };
    let mut initial_transform = Transform::default();
    apply_rig(&initial_arcball, &mut initial_transform);

    let projection = Projection::Perspective(PerspectiveProjection {
        aspect_ratio: 1280.0 / 720.0,
        ..default()
    });
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1280, 720),
        scale_factor: 1.0,
    });
    camera.computed.clip_from_view = projection.get_clip_from_view();
    let pan_orbit = default_pan_orbit_camera(initial_arcball.distance);
    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            camera,
            projection,
            initial_transform,
            pan_orbit,
            initial_arcball,
        ))
        .id();

    app.update();

    // 1. Focus-centered scroll: zooming in must reduce distance while keeping focus invariant.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.focused = true;
        input.viewport_size = Vec2::new(1280.0, 720.0);
        input.wheel_delta = Vec2::new(0.0, 2.0);
    }
    app.update();
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .wheel_delta = Vec2::ZERO;
    app.update();
    let after_zoom = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(after_zoom.distance < 10.0, "scroll up must zoom closer");
    assert!(
        (after_zoom.focus - Vec3::new(1.0, 2.0, -3.0)).length() < 1e-3,
        "focus must remain invariant during scroll: {:?}",
        after_zoom.focus
    );
    let dist_after_zoom = after_zoom.distance;

    // 2. UI pointer capture must block camera motion.
    app.world_mut()
        .resource_mut::<HostUiInputCapture>()
        .wants_pointer = true;
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.wheel_delta = Vec2::new(0.0, 5.0);
    }
    app.update();
    app.update();
    let after_blocked = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (after_blocked.distance - dist_after_zoom).abs() < 0.05,
        "UI pointer capture must prevent scroll zoom"
    );

    // 3. Orbit + Pan via remote/native ViewportNavigationInput.
    app.world_mut()
        .resource_mut::<HostUiInputCapture>()
        .wants_pointer = false;
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.wheel_delta = Vec2::ZERO;
        input.record_button_state(viewport_protocol::PointerButtons {
            primary: true,
            secondary: true,
            ..Default::default()
        });
        input.pointer_delta = Vec2::new(40.0, 20.0);
    }
    app.update();
    app.update();
    let after_orbit = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (after_orbit.yaw - 0.0).abs() > 1e-3
            || (after_orbit.elevation - 25f32.to_radians()).abs() > 1e-3
    );
}

#[test]
fn retired_controller_cannot_apply_queued_pan_or_synchronous_wheel() {
    use bevy::camera::RenderTargetInfo;
    use bevy::ecs::schedule::Schedule;
    use viewport_protocol::PointerButtons;

    use crate::app::hosts::native::{NativeControl, NativePresentation, NativeRequest};
    use crate::viewport::navigation::interaction::NativeInteractionController;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_message::<bevy::window::RequestRedraw>()
        .init_resource::<crate::api::RenderServerInterface>()
        .init_resource::<CameraMount>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<PreparedCameraMotion>()
        .insert_resource(NativePresentation)
        .insert_resource(FlyTo {
            remaining: 1.0,
            ..default()
        });
    app.update();
    let world = app.world_mut();
    let bus = world
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    let (a, _, a_id) = NativeControl::open_for_authority_test_on(bus.clone());
    world.insert_resource(NativeInteractionController(a.clone()));
    let arcball = ArcballCamera::default();
    let projection = Projection::Perspective(PerspectiveProjection::default());
    let mut camera = Camera::default();
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let mut original = Transform::IDENTITY;
    apply_rig(&arcball, &mut original);
    let entity = world
        .spawn((
            Camera3d::default(),
            camera,
            projection,
            original,
            default_pan_orbit_camera(arcball.distance),
            arcball,
        ))
        .id();
    let prepare_pan = |world: &mut World, origin| {
        let mut input = world.resource_mut::<ViewportNavigationInput>();
        input.bind_command_origin(origin);
        input.focused = true;
        input.viewport_size = Vec2::new(800.0, 600.0);
        input.enable_ordered_camera();
        input.pointer_position = Some(Vec2::new(400.0, 300.0));
        input.record_button_state(PointerButtons {
            auxiliary: true,
            ..default()
        });
        input.record_ordered_position(Some(Vec2::new(450.0, 310.0)));
        assert!(input.authorize_navigation_head(true));
    };
    let mut drive = Schedule::default();
    drive.add_systems(drive_pan_orbit_camera);
    let mut integrate = Schedule::default();
    integrate.add_systems(integrate_pan_orbit_camera);
    prepare_pan(world, CommandOrigin::Controller(a_id.clone()));
    drive.run(world);
    assert_eq!(*world.get::<Transform>(entity).unwrap(), original);
    assert_eq!(world.resource::<FlyTo>().remaining, 1.0);
    assert!(matches!(
        world.get::<PanOrbitCamera>(entity).unwrap().current_motion,
        CurrentMotion::UserControlled { .. }
    ));

    a.dispatch(NativeRequest::Retire { session: a_id }).unwrap();
    // Keep the already-drained ECS input bound to A until after integration.
    integrate.run(world);
    {
        let mut input = world.resource_mut::<ViewportNavigationInput>();
        input.record_button_state(PointerButtons::default());
        input.record_ordered_scroll(Vec2::new(0.0, 4.0));
        assert!(input.authorize_navigation_head(true));
    }
    drive.run(world);
    assert_eq!(*world.get::<Transform>(entity).unwrap(), original);
    assert_eq!(world.resource::<FlyTo>().remaining, 1.0);
    assert!(matches!(
        world.get::<PanOrbitCamera>(entity).unwrap().current_motion,
        CurrentMotion::Stationary
    ));

    let (b, _, b_id) = NativeControl::open_for_authority_test_on(bus);
    world.insert_resource(NativeInteractionController(b));
    prepare_pan(world, CommandOrigin::Controller(b_id));
    drive.run(world);
    integrate.run(world);
    assert_ne!(*world.get::<Transform>(entity).unwrap(), original);
    assert_eq!(world.resource::<FlyTo>().remaining, 0.0);
}

#[test]
fn arcball_camera_preserves_dvec3_orbit_pivot_at_500m_offset() {
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use bevy::camera::RenderTargetInfo;

    let mut app = App::new();
    app.add_message::<bevy::window::RequestRedraw>()
        .add_plugins(MinimalPlugins)
        .init_resource::<CameraMount>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<PreparedCameraMotion>()
        .add_systems(
            PreUpdate,
            (
                integrate_pan_orbit_camera
                    .run_if(arcball_is_active)
                    .in_set(SyncCameraPosition),
                sync_arcball_from_pan_orbit
                    .run_if(arcball_is_active)
                    .after(SyncCameraPosition),
            ),
        )
        .add_systems(Update, drive_pan_orbit_camera.run_if(arcball_is_active));

    let exact_pivot = DVec3::new(495.312500123456, 10.123456789, -180.987654321);
    let mut initial_arcball = ArcballCamera {
        distance: 80.0,
        zoom_target: 80.0,
        ..Default::default()
    };
    initial_arcball.set_focus_dvec3(exact_pivot);
    let mut initial_transform = Transform::default();
    apply_rig(&initial_arcball, &mut initial_transform);

    let projection = Projection::Perspective(PerspectiveProjection {
        aspect_ratio: 1600.0 / 900.0,
        ..default()
    });
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1600, 900),
        scale_factor: 1.0,
    });
    camera.computed.clip_from_view = projection.get_clip_from_view();
    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            camera,
            projection,
            initial_transform,
            default_pan_orbit_camera(initial_arcball.distance),
            initial_arcball,
        ))
        .id();

    app.update();

    // Perform a multi-frame ~180-degree orbit around the 500 m offset pivot.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.focused = true;
        input.viewport_size = Vec2::new(1600.0, 900.0);
        input.record_button_state(viewport_protocol::PointerButtons {
            primary: true,
            secondary: true,
            ..Default::default()
        });
    }
    for _ in 0..45 {
        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .pointer_delta = Vec2::new(12.0, 2.0);
        app.update();
    }
    // End orbit cleanly.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.pointer_delta = Vec2::ZERO;
        input.record_button_state(viewport_protocol::PointerButtons::default());
    }
    app.update();

    let after = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (after.focus_dvec3() - exact_pivot).length() < 1.0e-12,
        "180-degree orbit at ~500 m offset must preserve exact DVec3 pivot with zero drift: before={exact_pivot:?}, after={:?}",
        after.focus_dvec3()
    );
}
