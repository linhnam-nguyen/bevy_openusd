use super::*;

#[test]
fn roundtrip_preserves_pivot_and_rotation() {
    let viewport = Vec2::new(1600.0, 900.0);
    let config = CameraNavigationConfig::default();
    let mut memory = CameraProjectionMemory::default();
    let mut rig = ArcballCamera::default();
    rig.focus = Vec3::ZERO;
    let mut transform = Transform::from_xyz(0.0, 0.0, 10.0);
    let lens = PerspectiveProjection::default();
    let mut projection = Projection::Perspective(lens.clone());
    memory.perspective = Some(lens);
    for _ in 0..20 {
        let (next, r, t) =
            switch_candidate(&projection, &rig, &transform, viewport, &memory, &config).unwrap();
        assert_eq!(r.focus, Vec3::ZERO);
        assert_eq!(t.rotation, Quat::IDENTITY);
        projection = next;
        rig = r;
        transform = t;
    }
    assert!((transform.translation.z - 10.0).abs() < 0.001);
    assert_eq!(
        projection_mode(&projection),
        Some(CameraProjectionMode::Perspective)
    );
}

#[test]
fn invalid_or_behind_pivot_is_not_a_valid_switch() {
    let mut rig = ArcballCamera::default();
    let transform = Transform::from_xyz(0.0, 0.0, 1.0);
    rig.focus = Vec3::new(0.0, 0.0, 2.0);
    assert!(
        switch_candidate(
            &Projection::Perspective(PerspectiveProjection::default()),
            &rig,
            &transform,
            Vec2::new(800.0, 600.0),
            &CameraProjectionMemory::default(),
            &CameraNavigationConfig::default()
        )
        .is_err()
    );
}

#[test]
fn suspended_view_is_retired_at_stage_or_camera_replacement() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let replacement = world.spawn_empty().id();
    let scope = CameraScope {
        entity: camera,
        stage_generation: 1,
    };
    let mut rig = ArcballCamera::default();
    rig.focus = Vec3::ZERO;
    rig.distance = 10.0;
    let transform = Transform::from_xyz(0.0, 0.0, 10.0);
    let projection = Projection::Perspective(PerspectiveProjection::default());
    let mut memory = CameraProjectionMemory::default();
    memory
        .suspend(scope, &projection, &transform, &rig)
        .unwrap();
    assert_eq!(memory.suspended.as_ref().unwrap().rig.distance, 10.0);
    assert_eq!(
        memory.suspended.as_ref().unwrap().transform.translation,
        transform.translation
    );
    memory.bind_scope(CameraScope {
        entity: camera,
        stage_generation: 2,
    });
    assert!(!memory.has_suspended_view());
    memory
        .suspend(scope, &projection, &transform, &rig)
        .unwrap();
    memory.bind_scope(CameraScope {
        entity: replacement,
        stage_generation: 1,
    });
    assert!(!memory.has_suspended_view());
}

#[test]
fn orthographic_zoom_changes_return_distance_without_moving_pivot() {
    let viewport = Vec2::new(1600.0, 900.0);
    let config = CameraNavigationConfig::default();
    let mut memory = CameraProjectionMemory::default();
    let mut rig = ArcballCamera::default();
    rig.focus = Vec3::ZERO;
    let transform = Transform::from_xyz(0.0, 0.0, 10.0);
    let lens = PerspectiveProjection::default();
    memory.perspective = Some(lens.clone());
    let (mut projection, rig, transform) = switch_candidate(
        &Projection::Perspective(lens),
        &rig,
        &transform,
        viewport,
        &memory,
        &config,
    )
    .unwrap();
    let Projection::Orthographic(ortho) = &mut projection else {
        panic!("expected orthographic");
    };
    ortho.scale *= 2.0;
    let (_, rig, transform) =
        switch_candidate(&projection, &rig, &transform, viewport, &memory, &config).unwrap();
    assert_eq!(rig.focus, Vec3::ZERO);
    assert!((transform.translation.z - 20.0).abs() < 0.002);
}

#[test]
fn free_lens_survives_stage_reload_but_not_camera_recreation() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let replacement = world.spawn_empty().id();
    let mut memory = CameraProjectionMemory::default();
    memory.bind_scope(CameraScope {
        entity,
        stage_generation: 1,
    });
    let lens = PerspectiveProjection {
        fov: 0.65,
        ..Default::default()
    };
    memory.perspective = Some(lens.clone());
    memory.retire_suspended_view();
    memory.bind_scope(CameraScope {
        entity,
        stage_generation: 2,
    });
    assert_eq!(memory.perspective.as_ref().unwrap().fov, lens.fov);
    memory.bind_scope(CameraScope {
        entity: replacement,
        stage_generation: 2,
    });
    assert!(memory.perspective.is_none());
}
