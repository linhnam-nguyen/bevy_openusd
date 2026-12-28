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

#[test]
fn ortho_perspective_roundtrip_succeeds_on_small_and_large_bounds_at_500m_offset() {
    use super::super::framing::{FramingOutcome, apply_framing_fit, frame_bounds_for_camera};

    let viewport = Vec2::new(1600.0, 900.0);
    let config = CameraNavigationConfig::default();
    let offset = Vec3::new(495.3, 12.5, -180.4);

    for half_extent in [0.01_f32, 0.05, 0.5, 49.1] {
        let mut memory = CameraProjectionMemory::default();
        let mut rig = ArcballCamera {
            yaw: 0.65,
            elevation: 0.42,
            ..Default::default()
        };
        let mut projection = Projection::Perspective(PerspectiveProjection::default());
        let mut transform = Transform::default();
        let min = offset - Vec3::splat(half_extent);
        let max = offset + Vec3::splat(half_extent);

        let FramingOutcome::Fit(fit) =
            frame_bounds_for_camera(Some((min, max)), &rig, &projection, Some(viewport), &config)
        else {
            panic!("initial framing failed for half_extent={half_extent}");
        };
        apply_framing_fit(
            fit,
            &mut rig,
            &mut transform,
            None,
            Some(&mut projection),
            Some(viewport),
        );
        if let Projection::Perspective(lens) = &mut projection {
            lens.near = adaptive_near(f64::from(rig.distance), &config);
            lens.far = adaptive_far(
                f64::from(rig.distance),
                f64::from(rig.distance),
                f64::from(half_extent) * 3.0_f64.sqrt(),
                lens.near,
                &config,
            );
            memory.perspective = Some(lens.clone());
        }

        let (ortho_proj, ortho_rig, ortho_tr) =
            switch_candidate(&projection, &rig, &transform, viewport, &memory, &config)
                .unwrap_or_else(|err| {
                    panic!(
                        "Perspective -> Orthographic failed for half_extent={half_extent}: {err}"
                    )
                });
        assert_eq!(
            projection_mode(&ortho_proj),
            Some(CameraProjectionMode::Orthographic)
        );

        let (persp_proj, persp_rig, _persp_tr) = switch_candidate(
            &ortho_proj,
            &ortho_rig,
            &ortho_tr,
            viewport,
            &memory,
            &config,
        )
        .unwrap_or_else(|err| {
            panic!("Orthographic -> Perspective failed for half_extent={half_extent}: {err}")
        });
        assert_eq!(
            projection_mode(&persp_proj),
            Some(CameraProjectionMode::Perspective)
        );
        assert!(
            (persp_rig.focus_dvec3() - rig.focus_dvec3()).length() < 1.0e-3,
            "roundtrip must preserve optical-axis focus at 500 m offset for half_extent={half_extent}"
        );
        assert!(
            (persp_rig.focus - offset).length() < half_extent * 2.0,
            "framed focus must stay anchored to 500 m target for half_extent={half_extent}, got {:?}",
            persp_rig.focus
        );
    }

    // Genuinely collapsed poses (distance far below f32 ULP at 1e8 m offset) must still reject.
    let extreme_offset = Vec3::new(1.0e8, 0.0, 0.0);
    let collapsed_rig = ArcballCamera {
        focus: extreme_offset,
        distance: 1.0e-4,
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let collapsed_tr = Transform::from_translation(extreme_offset);
    let ortho = Projection::Orthographic(OrthographicProjection {
        scaling_mode: ScalingMode::FixedVertical {
            viewport_height: 1.0,
        },
        scale: 1.0e-4,
        ..OrthographicProjection::default_3d()
    });
    assert!(
        switch_candidate(
            &ortho,
            &collapsed_rig,
            &collapsed_tr,
            viewport,
            &CameraProjectionMemory::default(),
            &config,
        )
        .is_err(),
        "collapsed pose at 1e8 m offset must still be rejected"
    );
}

#[test]
fn usable_viewport_framing_preserves_optical_axis_pivot_and_ortho_perspective_roundtrip() {
    use super::super::framing::{FramingOutcome, apply_framing_fit, framing_for_scene_extent};
    use crate::viewport::rendering::scene::extent::{
        SceneExtent, SceneFramingGeometry, compute_extent,
    };
    use bevy::camera::CameraProjection;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::InheritedVisibility;
    use usd_bevy::UsdPrimRef;

    let offset = Vec3::new(-286.0, 0.0, 404.0);
    let mut extent_app = App::new();
    extent_app
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .add_systems(Update, compute_extent);
    for (name, mn, mx) in [
        (
            "/World/Tower",
            offset + Vec3::new(-4.0, -16.0, 4.0),
            offset + Vec3::new(32.0, 15.0, 34.0),
        ),
        (
            "/World/Slab",
            offset + Vec3::new(-33.0, -16.0, -34.0),
            offset + Vec3::new(-2.0, -14.0, 26.0),
        ),
    ] {
        extent_app.world_mut().spawn((
            UsdPrimRef::new(name),
            Mesh3d::default(),
            Aabb::from_min_max(mn, mx),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    extent_app.update();

    let extent = *extent_app.world().resource::<SceneExtent>();
    let geometry = extent_app
        .world()
        .resource::<SceneFramingGeometry>()
        .clone();
    let config = CameraNavigationConfig::default();
    let viewport = Vec2::new(1120.0, 760.0);
    let mut memory = CameraProjectionMemory::default();
    let mut rig = ArcballCamera {
        yaw: 0.45,
        elevation: 25.0_f32.to_radians(),
        ..Default::default()
    };
    let mut persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: viewport.x / viewport.y,
        ..Default::default()
    };
    persp.update(viewport.x, viewport.y);
    let mut projection = Projection::Perspective(persp);
    let mut transform = Transform::default();

    let FramingOutcome::Fit(fit) = framing_for_scene_extent(
        &extent,
        Some(&geometry),
        &rig,
        &projection,
        Some(viewport),
        &config,
    ) else {
        panic!("usable-viewport framing failed");
    };
    apply_framing_fit(
        fit,
        &mut rig,
        &mut transform,
        None,
        Some(&mut projection),
        Some(viewport),
    );
    if let Projection::Perspective(lens) = &mut projection {
        lens.near = adaptive_near(f64::from(rig.distance), &config);
        lens.far = adaptive_far(
            f64::from(rig.distance),
            f64::from(rig.distance),
            60.0,
            lens.near,
            &config,
        );
        lens.update(viewport.x, viewport.y);
        memory.perspective = Some(lens.clone());
    }

    // Pivot must lie on the optical axis so pivot_depth succeeds cleanly.
    let initial_depth = pivot_depth(&rig, &transform)
        .expect("focus_f64 from usable-viewport framing must lie on optical axis");
    assert!((initial_depth - f64::from(rig.distance)).abs() < 1.0e-2);

    // Perspective -> Orthographic -> Perspective round-trip must succeed without focus/yaw/elevation drift.
    let (ortho_proj, ortho_rig, ortho_tr) =
        switch_candidate(&projection, &rig, &transform, viewport, &memory, &config)
            .expect("Perspective -> Orthographic must succeed after usable-viewport framing");
    let (roundtrip_proj, roundtrip_rig, roundtrip_tr) = switch_candidate(
        &ortho_proj,
        &ortho_rig,
        &ortho_tr,
        viewport,
        &memory,
        &config,
    )
    .expect("Orthographic -> Perspective must succeed after usable-viewport framing");

    assert_eq!(roundtrip_rig.yaw, rig.yaw);
    assert_eq!(roundtrip_rig.elevation, rig.elevation);
    assert!((roundtrip_rig.focus_dvec3() - rig.focus_dvec3()).length() < 1.0e-3);
    assert!((roundtrip_rig.distance - rig.distance).abs() < 1.0e-2);

    // Verify projected midpoint stays centered on both axes after round-trip.
    let usable_cx_frac = 0.50;
    let usable_cy_frac = 0.495;
    let view_from_world = roundtrip_tr.compute_affine().inverse();
    let clip_from_view = match &roundtrip_proj {
        Projection::Perspective(p) => p.get_clip_from_view(),
        _ => unreachable!(),
    };
    let (mut min_nx, mut max_nx) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_ny, mut max_ny) = (f64::INFINITY, f64::NEG_INFINITY);
    for &pt in geometry.points() {
        let clip = clip_from_view * view_from_world.transform_point3(pt).extend(1.0);
        let ndc = clip.truncate() / clip.w;
        min_nx = min_nx.min(f64::from(ndc.x));
        max_nx = max_nx.max(f64::from(ndc.x));
        min_ny = min_ny.min(f64::from(ndc.y));
        max_ny = max_ny.max(f64::from(ndc.y));
    }
    let cx_frac = 0.5 * (0.5 * (min_nx + max_nx) + 1.0);
    let cy_frac = 0.5 * (1.0 - 0.5 * (min_ny + max_ny));
    assert!(
        (cx_frac - usable_cx_frac).abs() <= 0.02,
        "post-roundtrip cx_frac={cx_frac:.4} drifted from usable center {usable_cx_frac:.4}"
    );
    assert!(
        (cy_frac - usable_cy_frac).abs() <= 0.02,
        "post-roundtrip cy_frac={cy_frac:.4} drifted from usable center {usable_cy_frac:.4}"
    );
}
