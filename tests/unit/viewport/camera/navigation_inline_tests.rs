use bevy::camera::{
    CameraProjection, OrthographicProjection, PerspectiveProjection, Projection, ScalingMode,
};

use super::super::framing::{
    FramingOutcome, apply_framing_fit, frame_bounds_for_camera, frame_point_for_camera,
    framing_for_scene_extent, orthographic_scale_bounds, validated_orthographic_projection,
};
use super::*;

fn assert_all_corners_in_perspective_ndc(
    min: Vec3,
    max: Vec3,
    cam: &ArcballCamera,
    projection: &PerspectiveProjection,
    config: &CameraNavigationConfig,
) {
    let mut tr = Transform::default();
    apply_rig(cam, &mut tr);
    let mut proj = projection.clone();
    proj.near = adaptive_near(f64::from(cam.distance), config);
    let radius = f64::from((max - min).length()) * 0.5;
    proj.far = adaptive_far(
        f64::from(cam.distance),
        f64::from(cam.distance),
        radius,
        proj.near,
        config,
    );
    assert!(proj.near.is_finite() && proj.near > 0.0);
    assert!(proj.far.is_finite() && proj.far > proj.near);

    let view_from_world = tr.compute_affine().inverse();
    let clip_from_view = proj.get_clip_from_view();
    for i in 0..8 {
        let corner = Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        let view = view_from_world.transform_point3(corner);
        let depth = -view.z;
        assert!(
            depth > proj.near && depth < proj.far,
            "corner {corner:?} depth {depth} outside ({}, {})",
            proj.near,
            proj.far
        );
        let clip = clip_from_view * view.extend(1.0);
        assert!(
            clip.w > 0.0,
            "corner {corner:?} behind camera: w={}",
            clip.w
        );
        let ndc = clip.truncate() / clip.w;
        assert!(
            ndc.x.abs() <= 1.0 + 1.0e-4 && ndc.y.abs() <= 1.0 + 1.0e-4,
            "corner {corner:?} clipped outside NDC [-1, 1]: ndc={ndc:?}"
        );
    }
}

#[test]
fn tiny_scene_gets_a_near_plane_below_the_legacy_floor() {
    let config = CameraNavigationConfig::default();
    let near = adaptive_near(0.01, &config);

    assert!(near.is_finite());
    assert!(near > 0.0);
    assert!(near < 0.001);
}

#[test]
fn large_scene_gets_a_far_plane_beyond_the_legacy_limit() {
    let config = CameraNavigationConfig::default();
    let near = adaptive_near(100_000.0, &config);
    let far = adaptive_far(100_000.0, 100_000.0, 50_000.0, near, &config);

    assert!(near.is_finite());
    assert!(far.is_finite());
    assert!(far > near);
    assert!(far > 10_000.0);
    assert!(f64::from(far) >= 100_000.0 + 50_000.0);
}

#[test]
fn empty_scene_uses_finite_ordered_clipping_fallbacks() {
    let config = CameraNavigationConfig::default();
    let near = adaptive_near(config.empty_scene_distance, &config);
    let far = adaptive_far(
        config.empty_scene_distance,
        config.empty_scene_distance,
        config.empty_scene_radius,
        near,
        &config,
    );

    assert!(near.is_finite() && near > 0.0);
    assert!(far.is_finite() && far > near);
}

#[test]
fn perspective_framing_contains_horizontal_box_at_narrow_portrait_aspect() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(-1.0, -0.05, -0.05);
    let max = Vec3::new(1.0, 0.05, 0.05);
    let mut cam = ArcballCamera {
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let perspective = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 0.5,
        ..default()
    };
    let projection = Projection::Perspective(perspective.clone());
    let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam,
        &projection,
        Some(Vec2::new(500.0, 1000.0)),
        &config,
    ) else {
        panic!("expected valid perspective fit");
    };
    cam.focus = fit.focus;
    cam.distance = fit.distance;
    assert_all_corners_in_perspective_ndc(min, max, &cam, &perspective, &config);
}

#[test]
fn perspective_framing_contains_vertical_box_at_narrow_fov() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(-0.05, -1.0, -0.05);
    let max = Vec3::new(0.05, 1.0, 0.05);
    let mut cam = ArcballCamera {
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let perspective = PerspectiveProjection {
        fov: 30.0_f32.to_radians(),
        aspect_ratio: 16.0 / 9.0,
        ..default()
    };
    let projection = Projection::Perspective(perspective.clone());
    let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam,
        &projection,
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    ) else {
        panic!("expected valid perspective fit");
    };
    cam.focus = fit.focus;
    cam.distance = fit.distance;
    assert_all_corners_in_perspective_ndc(min, max, &cam, &perspective, &config);
}

#[test]
fn perspective_framing_contains_rotated_asymmetric_box_and_adapts_to_aspect_resize() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(-4.0, -0.5, -1.5);
    let max = Vec3::new(4.0, 2.5, 1.5);
    let cam_base = ArcballCamera {
        yaw: 37.0_f32.to_radians(),
        elevation: 28.0_f32.to_radians(),
        ..Default::default()
    };

    let landscape_persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 16.0 / 9.0,
        ..default()
    };
    let FramingOutcome::Fit(landscape_fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam_base,
        &Projection::Perspective(landscape_persp.clone()),
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    ) else {
        panic!("expected landscape fit");
    };
    let mut landscape_cam = cam_base.clone();
    landscape_cam.focus = landscape_fit.focus;
    landscape_cam.distance = landscape_fit.distance;
    assert_all_corners_in_perspective_ndc(min, max, &landscape_cam, &landscape_persp, &config);

    let portrait_persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 0.5,
        ..default()
    };
    let FramingOutcome::Fit(portrait_fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam_base,
        &Projection::Perspective(portrait_persp.clone()),
        Some(Vec2::new(500.0, 1000.0)),
        &config,
    ) else {
        panic!("expected portrait fit");
    };
    assert!(
        portrait_fit.distance > landscape_fit.distance,
        "narrow portrait aspect must pull camera farther back for wide box"
    );
    let mut portrait_cam = cam_base;
    portrait_cam.focus = portrait_fit.focus;
    portrait_cam.distance = portrait_fit.distance;
    assert_all_corners_in_perspective_ndc(min, max, &portrait_cam, &portrait_persp, &config);
}

#[test]
fn orthographic_framing_fits_all_corners_across_varied_aspects() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(-3.0, -1.0, -0.5);
    let max = Vec3::new(3.0, 1.0, 0.5);
    let cam_base = ArcballCamera {
        yaw: 20.0_f32.to_radians(),
        elevation: 15.0_f32.to_radians(),
        ..Default::default()
    };

    for (viewport, mode) in [
        (Vec2::new(1280.0, 720.0), ScalingMode::WindowSize),
        (Vec2::new(400.0, 1000.0), ScalingMode::WindowSize),
        (
            Vec2::new(400.0, 1000.0),
            ScalingMode::FixedVertical {
                viewport_height: 2.0,
            },
        ),
    ] {
        let mut ortho = OrthographicProjection {
            scaling_mode: mode,
            ..OrthographicProjection::default_3d()
        };
        ortho.update(viewport.x, viewport.y);
        let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
            Some((min, max)),
            &cam_base,
            &Projection::Orthographic(ortho.clone()),
            Some(viewport),
            &config,
        ) else {
            panic!("expected orthographic fit for viewport {viewport:?} mode {mode:?}");
        };
        let scale = fit
            .orthographic
            .expect("orthographic fit must produce projection state")
            .scale;
        ortho.scale = scale;
        ortho.update(viewport.x, viewport.y);

        let mut cam = cam_base.clone();
        cam.focus = fit.focus;
        cam.distance = fit.distance;
        let mut tr = Transform::default();
        apply_rig(&cam, &mut tr);
        let view_from_world = tr.compute_affine().inverse();
        for i in 0..8 {
            let corner = Vec3::new(
                if i & 1 == 0 { min.x } else { max.x },
                if i & 2 == 0 { min.y } else { max.y },
                if i & 4 == 0 { min.z } else { max.z },
            );
            let view = view_from_world.transform_point3(corner);
            assert!(
                view.x >= ortho.area.min.x - 1.0e-4
                    && view.x <= ortho.area.max.x + 1.0e-4
                    && view.y >= ortho.area.min.y - 1.0e-4
                    && view.y <= ortho.area.max.y + 1.0e-4,
                "orthographic corner {corner:?} view={view:?} outside area {:?}",
                ortho.area
            );
        }
    }
}

#[test]
fn framing_for_tiny_valid_extent_has_no_two_metre_floor() {
    let config = CameraNavigationConfig::default();
    let tiny = SceneExtent {
        min: Vec3::splat(-5.0e-5),
        max: Vec3::splat(5.0e-5),
        count: 1,
        geometry_min: Vec3::splat(-5.0e-5),
        geometry_max: Vec3::splat(5.0e-5),
        geometry_count: 1,
        visible_geometry_min: Vec3::splat(-5.0e-5),
        visible_geometry_max: Vec3::splat(5.0e-5),
        visible_geometry_count: 1,
    };
    let mut cam = ArcballCamera::default();
    let perspective = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 16.0 / 9.0,
        ..default()
    };
    let FramingOutcome::Fit(fit) = framing_for_scene_extent(
        &tiny,
        None,
        &cam,
        &Projection::Perspective(perspective.clone()),
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    ) else {
        panic!("expected tiny extent fit");
    };
    assert!(
        fit.focus.abs().max_element() < 5.0e-5,
        "tiny cube focus must remain inside the 0.1 mm cube bounds, got {:?}",
        fit.focus
    );
    assert!(
        fit.distance > 1.0e-4 && fit.distance < 1.0e-3,
        "0.1 mm cube should frame near sub-millimetre distance, got {}",
        fit.distance
    );
    cam.focus = fit.focus;
    cam.distance = fit.distance;
    assert_all_corners_in_perspective_ndc(tiny.min, tiny.max, &cam, &perspective, &config);
}

#[test]
fn framing_for_degenerate_nonfinite_inverted_and_zero_viewport_is_safe() {
    let config = CameraNavigationConfig::default();
    let cam = ArcballCamera::default();
    let projection = Projection::Perspective(PerspectiveProjection {
        aspect_ratio: 16.0 / 9.0,
        ..default()
    });

    // Zero-sized viewport must defer rather than guessing.
    assert_eq!(
        frame_bounds_for_camera(
            Some((Vec3::NEG_ONE, Vec3::ONE)),
            &cam,
            &projection,
            Some(Vec2::ZERO),
            &config,
        ),
        FramingOutcome::Deferred
    );

    // Zero-extent point keeps its exact center and frames a finite fallback region.
    let zero_extent = SceneExtent {
        min: Vec3::new(3.0, 4.0, 5.0),
        max: Vec3::new(3.0, 4.0, 5.0),
        count: 1,
        ..Default::default()
    };
    let FramingOutcome::Fit(point_fit) = framing_for_scene_extent(
        &zero_extent,
        None,
        &cam,
        &projection,
        Some(Vec2::new(1280.0, 720.0)),
        &config,
    ) else {
        panic!("expected safe point fallback fit");
    };
    assert_eq!(point_fit.focus, Vec3::new(3.0, 4.0, 5.0));
    assert!(point_fit.distance.is_finite() && point_fit.distance > 1.0);

    // NaN and inverted bounds fall back safely to origin without poisoning.
    for bad in [
        SceneExtent {
            min: Vec3::new(f32::NAN, 0.0, 0.0),
            max: Vec3::new(1.0, 1.0, 1.0),
            count: 1,
            ..Default::default()
        },
        SceneExtent {
            min: Vec3::new(5.0, 5.0, 5.0),
            max: Vec3::new(-5.0, -5.0, -5.0),
            count: 1,
            ..Default::default()
        },
    ] {
        let FramingOutcome::Fit(fallback) = framing_for_scene_extent(
            &bad,
            None,
            &cam,
            &projection,
            Some(Vec2::new(1280.0, 720.0)),
            &config,
        ) else {
            panic!("expected finite fallback for invalid extent");
        };
        assert_eq!(fallback.focus, Vec3::ZERO);
        assert!(fallback.distance.is_finite() && fallback.distance > 0.0);
    }
}

#[test]
fn apply_fly_to_rejects_nonfinite_targets_without_poisoning_camera() {
    let mut app = App::new();
    app.init_resource::<Time>()
        .insert_resource(FlyTo {
            target_focus: Vec3::new(f32::NAN, 0.0, 0.0),
            target_distance: f32::INFINITY,
            remaining: 0.4,
            duration: 0.4,
            start_focus: Vec3::ZERO,
            start_distance: 4.0,
            ..Default::default()
        })
        .add_systems(Update, apply_fly_to);

    let cam_entity = app
        .world_mut()
        .spawn((Transform::default(), ArcballCamera::default()))
        .id();
    app.update();

    let cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .expect("camera exists");
    assert!(cam.focus.is_finite());
    assert!(cam.distance.is_finite() && cam.distance > 0.0);
    assert_eq!(app.world().resource::<FlyTo>().remaining, 0.0);
}

#[test]
fn over_envelope_deep_orthographic_box_returns_unrepresentable() {
    let config = CameraNavigationConfig::default();
    let cam = ArcballCamera {
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let mut ortho = OrthographicProjection {
        scaling_mode: ScalingMode::Fixed {
            width: 2.0,
            height: 2.0,
        },
        ..OrthographicProjection::default_3d()
    };
    ortho.update(1000.0, 1000.0);
    let outcome = frame_bounds_for_camera(
        Some((Vec3::new(-1.0, -1.0, -2.0e12), Vec3::new(1.0, 1.0, 2.0e12))),
        &cam,
        &Projection::Orthographic(ortho),
        Some(Vec2::new(1000.0, 1000.0)),
        &config,
    );
    assert_eq!(
        outcome,
        FramingOutcome::Unrepresentable,
        "over-envelope orthographic depth must never clamp and return a false Fit"
    );
}

#[test]
fn quantized_perspective_at_large_offset_never_returns_false_fit() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(1.0e8, -0.1, -0.1);
    let max = Vec3::new(1.0e8, 0.1, 0.1);
    let mut cam = ArcballCamera {
        yaw: core::f32::consts::FRAC_PI_2,
        elevation: 0.0,
        ..Default::default()
    };
    let perspective = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 16.0 / 9.0,
        ..default()
    };
    let outcome = frame_bounds_for_camera(
        Some((min, max)),
        &cam,
        &Projection::Perspective(perspective.clone()),
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    );
    match outcome {
        FramingOutcome::Fit(fit) => {
            cam.focus = fit.focus;
            cam.distance = fit.distance;
            assert_all_corners_in_perspective_ndc(min, max, &cam, &perspective, &config);
        }
        FramingOutcome::Unrepresentable => {}
        FramingOutcome::Deferred => panic!("valid viewport must not defer"),
    }
}

#[test]
fn tiny_orthographic_object_frames_without_physical_floor_across_modes() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::splat(-5.0e-5);
    let max = Vec3::splat(5.0e-5);
    let cam_base = ArcballCamera {
        yaw: 15.0_f32.to_radians(),
        elevation: 20.0_f32.to_radians(),
        ..Default::default()
    };
    for (viewport, mode) in [
        (Vec2::new(1280.0, 720.0), ScalingMode::WindowSize),
        (Vec2::new(500.0, 1000.0), ScalingMode::WindowSize),
        (
            Vec2::new(1280.0, 720.0),
            ScalingMode::FixedVertical {
                viewport_height: 2.0,
            },
        ),
    ] {
        let mut ortho = OrthographicProjection {
            scaling_mode: mode,
            ..OrthographicProjection::default_3d()
        };
        ortho.update(viewport.x, viewport.y);
        let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
            Some((min, max)),
            &cam_base,
            &Projection::Orthographic(ortho.clone()),
            Some(viewport),
            &config,
        ) else {
            panic!("expected tiny orthographic fit for {viewport:?} {mode:?}");
        };
        assert!(
            fit.distance < 1.0e-3,
            "0.1 mm ortho framing must not impose a physical floor: {}",
            fit.distance
        );
        let scale = fit.orthographic.expect("ortho state required").scale;
        ortho.scale = scale;
        ortho.update(viewport.x, viewport.y);
        let mut cam = cam_base.clone();
        cam.focus = fit.focus;
        cam.distance = fit.distance;
        let mut tr = Transform::default();
        apply_rig(&cam, &mut tr);
        let far = adaptive_far(
            f64::from(cam.distance),
            f64::from(cam.distance),
            f64::from((max - min).length()) * 0.5,
            0.0,
            &config,
        );
        let view_from_world = tr.compute_affine().inverse();
        for i in 0..8 {
            let corner = Vec3::new(
                if i & 1 == 0 { min.x } else { max.x },
                if i & 2 == 0 { min.y } else { max.y },
                if i & 4 == 0 { min.z } else { max.z },
            );
            let view = view_from_world.transform_point3(corner);
            let depth = -view.z;
            assert!(
                depth > 0.0 && depth < far,
                "tiny ortho corner {corner:?} depth {depth} outside (0, {far})"
            );
            assert!(
                view.x >= ortho.area.min.x - 1.0e-6
                    && view.x <= ortho.area.max.x + 1.0e-6
                    && view.y >= ortho.area.min.y - 1.0e-6
                    && view.y <= ortho.area.max.y + 1.0e-6
            );
        }
    }
}

#[test]
fn high_res_tiny_orthographic_square_attains_sub_1e7_scale_and_tight_world_height() {
    let config = CameraNavigationConfig::default();
    let min = Vec3::new(-5.0e-5, -5.0e-5, -5.0e-5);
    let max = Vec3::new(5.0e-5, 5.0e-5, 5.0e-5);
    let viewport = Vec2::new(3840.0, 2160.0);
    let cam = ArcballCamera {
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let mut ortho = OrthographicProjection {
        scaling_mode: ScalingMode::WindowSize,
        ..OrthographicProjection::default_3d()
    };
    ortho.update(viewport.x, viewport.y);

    let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam,
        &Projection::Orthographic(ortho.clone()),
        Some(viewport),
        &config,
    ) else {
        panic!("expected tight orthographic fit for 0.1 mm square on 3840x2160");
    };
    let ortho_fit = fit.orthographic.expect("ortho state required");
    let scale = ortho_fit.scale;
    // Usable viewport chrome insets on 3840x2160 are clamped to top=68px, bottom=82px,
    // with 1.12 breathing margin inside the usable rect.
    let expected_height = 1.0e-4_f32 / ((1.0 - (68.0 + 82.0) / 2160.0) / 1.12);
    let expected_scale = expected_height / 2160.0;
    assert!(
        scale < 1.0e-7 && (scale - expected_scale).abs() / expected_scale < 1.0e-3,
        "expected scale ~{expected_scale}, got {scale}"
    );
    let updated = validated_orthographic_projection(f64::from(scale), &ortho, Some(viewport))
        .expect("fitted ortho projection must be valid and finite");
    assert_eq!(updated.area, ortho_fit.area);
    assert!(
        (updated.area.height() - expected_height).abs() / expected_height < 1.0e-3,
        "world height must match ~{expected_height} m, got {}",
        updated.area.height()
    );
    assert!(
        updated
            .get_clip_from_view()
            .to_cols_array()
            .iter()
            .all(|v| v.is_finite())
    );
}

#[test]
fn point_framing_preserves_depth_defers_invalid_view_and_handles_extreme_offset() {
    let config = CameraNavigationConfig::default();
    let cam = ArcballCamera {
        focus: Vec3::ZERO,
        distance: 7.5,
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let persp = Projection::Perspective(PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: 16.0 / 9.0,
        ..default()
    });

    // Zero viewport must defer rather than returning an unvalidated point fit.
    assert_eq!(
        frame_point_for_camera(
            Vec3::new(1.0, 2.0, 3.0),
            &cam,
            &persp,
            Some(Vec2::ZERO),
            &config
        ),
        FramingOutcome::Deferred
    );

    // Valid point preserves current camera distance.
    let FramingOutcome::Fit(fit) = frame_point_for_camera(
        Vec3::new(1.0, 2.0, 3.0),
        &cam,
        &persp,
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    ) else {
        panic!("expected valid point fit");
    };
    assert_eq!(fit.focus, Vec3::new(1.0, 2.0, 3.0));
    assert!((fit.distance - 7.5).abs() < 1.0e-5);

    // Extreme-offset point where tiny current distance would round to focus
    // must either adjust to a non-collapsed representable depth or reject.
    let tiny_dist_cam = ArcballCamera {
        distance: 0.01,
        yaw: core::f32::consts::FRAC_PI_2,
        elevation: 0.0,
        ..Default::default()
    };
    let extreme_origin = Vec3::new(1.0e8, 0.0, 0.0);
    match frame_point_for_camera(
        extreme_origin,
        &tiny_dist_cam,
        &persp,
        Some(Vec2::new(1600.0, 900.0)),
        &config,
    ) {
        FramingOutcome::Fit(adj) => {
            let mut c = tiny_dist_cam;
            c.focus = adj.focus;
            c.distance = adj.distance;
            let mut tr = Transform::default();
            apply_rig(&c, &mut tr);
            assert!(
                (tr.translation - extreme_origin).length() > 0.0,
                "fitted point pose must not collapse onto origin"
            );
        }
        FramingOutcome::Unrepresentable => {}
        FramingOutcome::Deferred => panic!("valid viewport must not defer"),
    }
}

#[test]
fn apply_framing_fit_commits_validated_ortho_area_for_none_viewport_fallbacks() {
    let config = CameraNavigationConfig::default();

    // 1. Fixed 2x2 with stale initial scale=0.1, area=±0.1 and viewport=None.
    let mut fixed_ortho = OrthographicProjection {
        scaling_mode: ScalingMode::Fixed {
            width: 2.0,
            height: 2.0,
        },
        scale: 0.1,
        area: Rect::new(-0.1, -0.1, 0.1, 0.1),
        ..OrthographicProjection::default_3d()
    };
    let mut cam = ArcballCamera {
        yaw: 0.0,
        elevation: 0.0,
        ..Default::default()
    };
    let min = Vec3::new(-1.0, -1.0, -0.05);
    let max = Vec3::new(1.0, 1.0, 0.05);
    let FramingOutcome::Fit(fit) = frame_bounds_for_camera(
        Some((min, max)),
        &cam,
        &Projection::Orthographic(fixed_ortho.clone()),
        None,
        &config,
    ) else {
        panic!("expected valid Fixed 2x2 ortho fit with viewport=None");
    };
    let mut tr = Transform::default();
    let mut proj = Projection::Orthographic(fixed_ortho.clone());
    apply_framing_fit(fit, &mut cam, &mut tr, None, Some(&mut proj), None);

    let Projection::Orthographic(committed) = proj else {
        panic!("expected ortho projection");
    };
    let expected_scale = 1.12_f32 / 0.835;
    assert!(
        (committed.scale - expected_scale).abs() < 1.0e-3,
        "expected usable-viewport fallback scale ~{expected_scale}, got {}",
        committed.scale
    );
    assert!(
        (committed.area.min.x + expected_scale).abs() < 1.0e-3
            && (committed.area.max.x - expected_scale).abs() < 1.0e-3
            && (committed.area.min.y + expected_scale).abs() < 1.0e-3
            && (committed.area.max.y - expected_scale).abs() < 1.0e-3,
        "apply_framing_fit must commit updated area even with viewport=None: {:?}",
        committed.area
    );
    assert!(
        committed
            .get_clip_from_view()
            .to_cols_array()
            .iter()
            .all(|v| v.is_finite())
    );

    // 2. WindowSize fallback with viewport=None derives consistent base dimensions
    // across a changed fit scale (no stale area poisoning subsequent fits).
    let mut win_ortho = OrthographicProjection {
        scaling_mode: ScalingMode::WindowSize,
        scale: 0.01,
        ..OrthographicProjection::default_3d()
    };
    win_ortho.update(1000.0, 500.0);
    let mut win_proj = Projection::Orthographic(win_ortho);
    let FramingOutcome::Fit(fit1) =
        frame_bounds_for_camera(Some((min, max)), &cam, &win_proj, None, &config)
    else {
        panic!("expected WindowSize fallback fit");
    };
    apply_framing_fit(fit1, &mut cam, &mut tr, None, Some(&mut win_proj), None);
    let FramingOutcome::Fit(fit2) =
        frame_bounds_for_camera(Some((min, max)), &cam, &win_proj, None, &config)
    else {
        panic!("expected consistent second WindowSize fallback fit");
    };
    let s1 = fit1.orthographic.expect("ortho").scale;
    let s2 = fit2.orthographic.expect("ortho").scale;
    assert!(
        (s1 - s2).abs() / s1 < 1.0e-4,
        "subsequent WindowSize None-viewport fit must derive identical scale: s1={s1}, s2={s2}"
    );
    fixed_ortho.area = committed.area;
    assert!(fixed_ortho.area.width() > 2.0);
}

#[test]
fn validated_orthographic_projection_rejects_invalid_depth_and_round_trips_endpoints() {
    let viewport = Vec2::new(1920.0, 1080.0);
    let mut base = OrthographicProjection {
        scaling_mode: ScalingMode::WindowSize,
        scale: 1.0,
        ..OrthographicProjection::default_3d()
    };
    base.update(viewport.x, viewport.y);

    // NaN near or reversed far must return None — never repair on a scratch copy.
    let mut nan_near = base.clone();
    nan_near.near = f32::NAN;
    assert!(validated_orthographic_projection(1.0, &nan_near, Some(viewport)).is_none());

    let mut reversed_depth = base.clone();
    reversed_depth.near = 10.0;
    reversed_depth.far = 5.0;
    assert!(validated_orthographic_projection(1.0, &reversed_depth, Some(viewport)).is_none());

    // Qualified scale endpoints must round-trip cleanly through f32 representation.
    let (min_scale, max_scale) =
        orthographic_scale_bounds(&base, Some(viewport)).expect("valid scale bounds");
    for endpoint in [min_scale, max_scale] {
        let committed = validated_orthographic_projection(endpoint, &base, Some(viewport))
            .expect("endpoint scale must validate");
        let revalidated = validated_orthographic_projection(
            f64::from(committed.scale),
            &committed,
            Some(viewport),
        )
        .expect("committed f32 endpoint scale must revalidate cleanly");
        assert_eq!(revalidated.scale, committed.scale);
        assert!(
            revalidated
                .get_clip_from_view()
                .to_cols_array()
                .iter()
                .all(|v| v.is_finite())
        );
    }
}

#[test]
fn fit_camera_once_reframes_on_stage_switch_ignores_origin_and_hidden_and_respects_mounts() {
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use crate::viewport::stage::StageInfo;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::InheritedVisibility;

    let mut app = App::new();
    app.init_resource::<CameraMount>()
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<FlyTo>()
        .init_resource::<StageInfo>()
        .add_systems(Update, (compute_extent, fit_camera_once).chain());

    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Transform::default(),
            ArcballCamera::default(),
            Projection::Perspective(PerspectiveProjection::default()),
        ))
        .id();

    // Stage 1: origin non-geometry prims (Xform/Material/Camera) + hidden mesh + distant visible mesh at (495.3, 10, 0).
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    let origin_xform = app
        .world_mut()
        .spawn((UsdPrimRef::new("/World"), GlobalTransform::IDENTITY))
        .id();
    let hidden_mesh = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/HiddenFar"),
            Mesh3d::default(),
            Aabb::from_min_max(Vec3::splat(-10.0), Vec3::splat(10.0)),
            GlobalTransform::from(Transform::from_xyz(-1000.0, 0.0, 0.0)),
            InheritedVisibility::HIDDEN,
        ))
        .id();
    let visible_mesh = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/NoriaMesh"),
            Mesh3d::default(),
            Aabb::from_min_max(Vec3::new(-40.0, -10.0, -20.0), Vec3::new(40.0, 10.0, 20.0)),
            GlobalTransform::from(Transform::from_xyz(495.3, 10.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();

    // Run enough frames for settle wait.
    for _ in 0..4 {
        app.update();
    }
    let stage1_cam = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (stage1_cam.focus.x - 495.3).abs() < 0.1
            && (stage1_cam.focus - Vec3::new(495.3, 10.0, 0.0)).length() < 10.0,
        "Stage 1 initial view must frame visible geometry around (495.3, 10, 0), not origin/hidden: got {:?}",
        stage1_cam.focus
    );
    assert!(
        stage1_cam.distance < 250.0,
        "Stage 1 distance must frame the ~98 m visible bounds without origin contamination, got {}",
        stage1_cam.distance
    );

    // Stage 2 switch: replace geometry with a stage near (-20, 5, 10) and increment activation_generation.
    app.world_mut().despawn(origin_xform);
    app.world_mut().despawn(hidden_mesh);
    app.world_mut().despawn(visible_mesh);
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    let stage2_mesh = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/Stage2/Building"),
            Mesh3d::default(),
            Aabb::from_min_max(Vec3::splat(-5.0), Vec3::splat(5.0)),
            GlobalTransform::from(Transform::from_xyz(-20.0, 5.0, 10.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();

    for _ in 0..4 {
        app.update();
    }
    let stage2_cam = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (stage2_cam.focus.x - (-20.0)).abs() < 0.1
            && (stage2_cam.focus - Vec3::new(-20.0, 5.0, 10.0)).length() < 2.0,
        "Stage 2 switch must reset fit_camera_once and frame (-20, 5, 10), got {:?}",
        stage2_cam.focus
    );

    // Stage 3 switch with explicit mounted USD camera: must NOT overwrite the mounted camera!
    app.world_mut().despawn(stage2_mesh);
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 3;
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Mounted {
        prim_path: "/Stage3/ShotCam".to_owned(),
    };
    let before_mounted_focus = app.world().get::<ArcballCamera>(cam_entity).unwrap().focus;
    app.world_mut().spawn((
        UsdPrimRef::new("/Stage3/Prop"),
        Mesh3d::default(),
        Aabb::from_min_max(Vec3::splat(-2.0), Vec3::splat(2.0)),
        GlobalTransform::from(Transform::from_xyz(300.0, 0.0, 0.0)),
        InheritedVisibility::VISIBLE,
    ));
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world().get::<ArcballCamera>(cam_entity).unwrap().focus,
        before_mounted_focus,
        "mounted authored USD camera must never be overridden by fit_camera_once"
    );

    // Stage 4 switch with an active bookmark/FlyTo transition: must NOT override restored view!
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 4;
    *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Arcball;
    app.world_mut().resource_mut::<FlyTo>().remaining = 0.5;
    app.world_mut().resource_mut::<FlyTo>().target_focus = Vec3::new(12.0, 34.0, 56.0);
    let before_bookmark_focus = app.world().get::<ArcballCamera>(cam_entity).unwrap().focus;
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(
        app.world().get::<ArcballCamera>(cam_entity).unwrap().focus,
        before_bookmark_focus,
        "active FlyTo / restored bookmark must never be overridden by fit_camera_once"
    );
}

#[test]
fn fit_camera_once_waits_for_post_update_propagation_before_latching_bounds() {
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use crate::viewport::stage::StageInfo;
    use bevy::camera::CameraProjectionPlugin;
    use bevy::camera::visibility::VisibilityPlugin;
    use bevy::transform::TransformPlugin;

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        TransformPlugin,
        VisibilityPlugin,
        CameraProjectionPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<Image>()
    .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
    .init_resource::<CameraMount>()
    .init_resource::<SceneExtent>()
    .init_resource::<SceneFramingGeometry>()
    .init_resource::<CameraNavigationConfig>()
    .init_resource::<FlyTo>()
    .init_resource::<StageInfo>()
    .add_systems(Update, (compute_extent, fit_camera_once).chain());

    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            Transform::default(),
            ArcballCamera::default(),
            Projection::Perspective(PerspectiveProjection::default()),
        ))
        .id();

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::from(Cuboid::new(80.0, 20.0, 40.0)));

    // Run Startup / PostStartup before spawning stage entities so Stage 1
    // exercises the real runtime path where LiveStage spawns during Update
    // ahead of PostUpdate transform/AABB/visibility propagation.
    app.update();

    // Stage 1: spawn real ECS components without pre-seeding GlobalTransform,
    // Aabb, or InheritedVisibility::VISIBLE (matching real LiveStage spawns).
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    let origin = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World"),
            Transform::IDENTITY,
            Visibility::Inherited,
        ))
        .id();
    let distant = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/DistantBuilding"),
            Mesh3d(mesh_handle.clone()),
            Transform::from_xyz(495.3, 10.0, 0.0),
            Visibility::Inherited,
        ))
        .id();

    // Tick 1 runs Update before PostUpdate has propagated GlobalTransform/Aabb/Visibility.
    // fit_camera_once must not latch (0, 0, 0) on tick 1; after PostUpdate propagates,
    // subsequent ticks must frame the true distant building bounds.
    for _ in 0..5 {
        app.update();
    }
    let cam = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (cam.focus.x - 495.3).abs() < 0.1
            && (cam.focus - Vec3::new(495.3, 10.0, 0.0)).length() < 10.0,
        "fit_camera_once must wait for PostUpdate propagation and frame (495.3, 10, 0), got {:?}",
        cam.focus
    );
    assert!(
        cam.distance > 20.0 && cam.distance < 250.0,
        "framed distance must enclose the 80x20x40 m mesh without origin contamination, got {}",
        cam.distance
    );

    // Stage 2: genuinely all-hidden scene must still terminate bounded fallback framing
    // after waiting for PostUpdate rather than stalling forever.
    app.world_mut().despawn(origin);
    app.world_mut().despawn(distant);
    *app.world_mut().resource_mut::<SceneExtent>() = SceneExtent::default();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut().spawn((
        UsdPrimRef::new("/HiddenOnly/Box"),
        Mesh3d(mesh_handle),
        Transform::from_xyz(-30.0, 4.0, 12.0),
        Visibility::Hidden,
    ));

    for _ in 0..5 {
        app.update();
    }
    let hidden_cam = app.world().get::<ArcballCamera>(cam_entity).unwrap();
    assert!(
        (hidden_cam.focus.x - (-30.0)).abs() < 0.1
            && (hidden_cam.focus - Vec3::new(-30.0, 4.0, 12.0)).length() < 10.0,
        "all-hidden stage must still complete bounded fallback framing near (-30, 4, 12), got {:?}",
        hidden_cam.focus
    );
}

#[test]
fn usable_viewport_framing_centers_asymmetric_500m_building_across_projections_angles_and_viewports()
 {
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use bevy::camera::CameraProjection;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::InheritedVisibility;

    let offset = Vec3::new(-286.0, 0.0, 404.0);
    // Asymmetric multi-mesh building: tall front-right tower + low back-left courtyard slab.
    let tower_min = offset + Vec3::new(-4.0, -16.0, 4.0);
    let tower_max = offset + Vec3::new(32.0, 15.0, 34.0);
    let slab_min = offset + Vec3::new(-33.0, -16.0, -34.0);
    let slab_max = offset + Vec3::new(-2.0, -14.0, 26.0);

    let mut extent_app = App::new();
    extent_app
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .add_systems(Update, compute_extent);
    for (name, mn, mx) in [
        ("/World/Tower", tower_min, tower_max),
        ("/World/Slab", slab_min, slab_max),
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
    let framing_geometry = extent_app
        .world()
        .resource::<SceneFramingGeometry>()
        .clone();
    let mesh_corners = framing_geometry.points().to_vec();
    assert_eq!(mesh_corners.len(), 16);
    let (scene_min, scene_max) = extent.visible_geometry_bounds().expect("visible bounds");
    let config = CameraNavigationConfig::default();

    for viewport in [Vec2::new(1120.0, 760.0), Vec2::new(820.0, 620.0)] {
        let usable_cx_frac = 0.50;
        let usable_cy_frac = 0.495;

        for yaw_deg in [0.0_f32, 60.0_f32] {
            let base_cam = ArcballCamera {
                yaw: yaw_deg.to_radians(),
                elevation: 25.0_f32.to_radians(),
                ..default()
            };

            let mut persp = PerspectiveProjection {
                fov: 45.0_f32.to_radians(),
                aspect_ratio: viewport.x / viewport.y,
                ..default()
            };
            persp.update(viewport.x, viewport.y);
            let mut ortho = OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 1.0,
                },
                ..OrthographicProjection::default_3d()
            };
            ortho.update(viewport.x, viewport.y);

            for (label, mut projection) in [
                ("perspective", Projection::Perspective(persp)),
                ("orthographic", Projection::Orthographic(ortho)),
            ] {
                let FramingOutcome::Fit(fit) = framing_for_scene_extent(
                    &extent,
                    Some(&framing_geometry),
                    &base_cam,
                    &projection,
                    Some(viewport),
                    &config,
                ) else {
                    panic!("expected fit for {label} viewport={viewport:?} yaw={yaw_deg}");
                };

                let mut cam = base_cam.clone();
                let mut tr = Transform::default();
                apply_framing_fit(
                    fit,
                    &mut cam,
                    &mut tr,
                    None,
                    Some(&mut projection),
                    Some(viewport),
                );
                assert_eq!(cam.yaw, base_cam.yaw);
                assert_eq!(cam.elevation, base_cam.elevation);

                // Sync clipping for perspective matching runtime.
                if let Projection::Perspective(ref mut p) = projection {
                    p.near = adaptive_near(f64::from(cam.distance), &config);
                    p.far = adaptive_far(
                        f64::from(cam.distance),
                        f64::from(cam.distance),
                        f64::from((scene_max - scene_min).length() * 0.5),
                        p.near,
                        &config,
                    );
                    p.update(viewport.x, viewport.y);
                }

                let view_from_world = tr.compute_affine().inverse();
                let clip_from_view = match &projection {
                    Projection::Perspective(p) => p.get_clip_from_view(),
                    Projection::Orthographic(o) => o.get_clip_from_view(),
                    Projection::Custom(_) => unreachable!(),
                };
                let mut min_nx = f64::INFINITY;
                let mut max_nx = f64::NEG_INFINITY;
                let mut min_ny = f64::INFINITY;
                let mut max_ny = f64::NEG_INFINITY;
                for &pt in &mesh_corners {
                    let view = view_from_world.transform_point3(pt);
                    assert!(view.z < 0.0, "{label}: point behind camera view={view:?}");
                    let clip = clip_from_view * view.extend(1.0);
                    let ndc = clip.truncate() / clip.w;
                    assert!(
                        ndc.x.abs() <= 1.0 && ndc.y.abs() <= 1.0,
                        "{label}: point clipped ndc={ndc:?}"
                    );
                    min_nx = min_nx.min(f64::from(ndc.x));
                    max_nx = max_nx.max(f64::from(ndc.x));
                    min_ny = min_ny.min(f64::from(ndc.y));
                    max_ny = max_ny.max(f64::from(ndc.y));
                }

                let sy_top = (1.0 - max_ny) * 0.5 * f64::from(viewport.y);
                let sy_bot = (1.0 - min_ny) * 0.5 * f64::from(viewport.y);
                let cx_frac = 0.5 * (0.5 * (min_nx + max_nx) + 1.0);
                let cy_frac = 0.5 * (sy_top + sy_bot) / f64::from(viewport.y);
                let top_clearance = sy_top - 56.0;
                let footer_clearance = (f64::from(viewport.y) - 48.0) - sy_bot;

                assert!(
                    (cx_frac - usable_cx_frac).abs() <= 0.02,
                    "{label} {viewport:?} yaw={yaw_deg}: cx_frac={cx_frac:.4} vs usable={usable_cx_frac:.4}"
                );
                assert!(
                    (cy_frac - usable_cy_frac).abs() <= 0.02,
                    "{label} {viewport:?} yaw={yaw_deg}: cy_frac={cy_frac:.4} vs usable={usable_cy_frac:.4}"
                );
                assert!(
                    top_clearance > 20.0,
                    "{label} {viewport:?} yaw={yaw_deg}: top_clearance={top_clearance:.1}px must exceed 20px"
                );
                assert!(
                    footer_clearance > 25.0,
                    "{label} {viewport:?} yaw={yaw_deg}: footer_clearance={footer_clearance:.1}px must exceed 25px"
                );
            }
        }
    }
}

#[test]
fn usable_viewport_framing_preserves_balanced_fill_on_near_origin_symmetric_scene() {
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use bevy::camera::CameraProjection;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::InheritedVisibility;

    let min = Vec3::new(-4.0, 0.0, -3.0);
    let max = Vec3::new(4.0, 5.0, 3.0);
    let mut extent_app = App::new();
    extent_app
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .add_systems(Update, compute_extent);
    extent_app.world_mut().spawn((
        UsdPrimRef::new("/World/House"),
        Mesh3d::default(),
        Aabb::from_min_max(min, max),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    extent_app.update();
    let extent = *extent_app.world().resource::<SceneExtent>();
    let geometry = extent_app
        .world()
        .resource::<SceneFramingGeometry>()
        .clone();
    let corners = geometry.points().to_vec();
    let viewport = Vec2::new(1120.0, 760.0);
    let config = CameraNavigationConfig::default();
    let base_cam = ArcballCamera::default();

    let mut persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: viewport.x / viewport.y,
        ..default()
    };
    persp.update(viewport.x, viewport.y);
    let mut ortho = OrthographicProjection {
        scaling_mode: ScalingMode::FixedVertical {
            viewport_height: 1.0,
        },
        ..OrthographicProjection::default_3d()
    };
    ortho.update(viewport.x, viewport.y);

    for (label, mut projection) in [
        ("perspective", Projection::Perspective(persp)),
        ("orthographic", Projection::Orthographic(ortho)),
    ] {
        let FramingOutcome::Fit(fit) = framing_for_scene_extent(
            &extent,
            Some(&geometry),
            &base_cam,
            &projection,
            Some(viewport),
            &config,
        ) else {
            panic!("expected fit for near-origin symmetric scene ({label})");
        };
        let mut cam = base_cam.clone();
        let mut tr = Transform::default();
        apply_framing_fit(
            fit,
            &mut cam,
            &mut tr,
            None,
            Some(&mut projection),
            Some(viewport),
        );
        if let Projection::Perspective(ref mut p) = projection {
            p.near = adaptive_near(f64::from(cam.distance), &config);
            p.far = adaptive_far(
                f64::from(cam.distance),
                f64::from(cam.distance),
                10.0,
                p.near,
                &config,
            );
            p.update(viewport.x, viewport.y);
        }
        let view_from_world = tr.compute_affine().inverse();
        let clip_from_view = match &projection {
            Projection::Perspective(p) => p.get_clip_from_view(),
            Projection::Orthographic(o) => o.get_clip_from_view(),
            Projection::Custom(_) => unreachable!(),
        };
        let (mut min_ny, mut max_ny) = (f64::INFINITY, f64::NEG_INFINITY);
        for &pt in &corners {
            let clip = clip_from_view * view_from_world.transform_point3(pt).extend(1.0);
            let ndc = clip.truncate() / clip.w;
            min_ny = min_ny.min(f64::from(ndc.y));
            max_ny = max_ny.max(f64::from(ndc.y));
        }
        let height_frac = 0.5 * (max_ny - min_ny);
        assert!(
            height_frac > 0.55,
            "{label}: near-origin symmetric scene must not be over-shrunk (height_frac={height_frac:.3})"
        );
    }
}

#[test]
fn initial_fit_planar_culling_matrix_preserves_3d_double_sided_front_facing_and_fallback() {
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use crate::viewport::stage::StageInfo;
    use bevy::asset::RenderAssetUsages;
    use bevy::camera::CameraProjection;
    use bevy::camera::RenderTargetInfo;
    use bevy::camera::primitives::Aabb;
    use bevy::camera::visibility::InheritedVisibility;
    use bevy::mesh::{Indices, PrimitiveTopology};
    use bevy::pbr::{MeshMaterial3d, StandardMaterial};
    use bevy::render::render_resource::Face;

    fn yz_quad(x: f32, y0: f32, y1: f32, z0: f32, z1: f32, positive_x: bool) -> Mesh {
        let indices = if positive_x {
            vec![0, 1, 2, 0, 2, 3]
        } else {
            vec![0, 2, 1, 0, 3, 2]
        };
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[x, y0, z0], [x, y1, z0], [x, y1, z1], [x, y0, z1]],
        )
        .with_inserted_indices(Indices::U32(indices))
    }

    fn xy_quad_pos_z(x0: f32, x1: f32, y0: f32, y1: f32, z: f32) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[x0, y0, z], [x1, y0, z], [x1, y1, z], [x0, y1, z]],
        )
        .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]))
    }

    fn xz_floor_pos_y(x0: f32, x1: f32, y: f32, z0: f32, z1: f32) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[x0, y, z0], [x0, y, z1], [x1, y, z1], [x1, y, z0]],
        )
        .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]))
    }

    fn zero_area_mesh(center: Vec3) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [center.x, center.y, center.z],
                [center.x, center.y, center.z],
                [center.x, center.y, center.z],
            ],
        )
        .with_inserted_indices(Indices::U32(vec![0, 1, 2]))
    }

    fn run_initial_fit(
        projection: Projection,
        spawn_scene: impl FnOnce(&mut World, &mut Assets<Mesh>, &mut Assets<StandardMaterial>),
    ) -> (ArcballCamera, SceneExtent, SceneFramingGeometry) {
        let viewport = Vec2::new(1120.0, 760.0);
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<StandardMaterial>()
            .init_resource::<CameraMount>()
            .init_resource::<SceneExtent>()
            .init_resource::<SceneFramingGeometry>()
            .init_resource::<CameraNavigationConfig>()
            .init_resource::<FlyTo>()
            .insert_resource(StageInfo {
                activation_generation: 1,
                ..default()
            })
            .add_systems(Update, (compute_extent, fit_camera_once).chain());

        let mut meshes = std::mem::take(app.world_mut().resource_mut::<Assets<Mesh>>().as_mut());
        let mut materials = std::mem::take(
            app.world_mut()
                .resource_mut::<Assets<StandardMaterial>>()
                .as_mut(),
        );
        spawn_scene(app.world_mut(), &mut meshes, &mut materials);
        *app.world_mut().resource_mut::<Assets<Mesh>>() = meshes;
        *app.world_mut().resource_mut::<Assets<StandardMaterial>>() = materials;

        let mut camera = Camera::default();
        camera.computed.target_info = Some(RenderTargetInfo {
            physical_size: UVec2::new(1120, 760),
            scale_factor: 1.0,
        });
        let cam_entity = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                camera,
                Transform::default(),
                ArcballCamera::default(),
                projection,
            ))
            .id();

        for _ in 0..4 {
            app.update();
        }
        let cam = app
            .world()
            .get::<ArcballCamera>(cam_entity)
            .unwrap()
            .clone();
        let extent = *app.world().resource::<SceneExtent>();
        let geo = app.world().resource::<SceneFramingGeometry>().clone();
        let _ = viewport;
        (cam, extent, geo)
    }

    let make_persp = || {
        let mut p = PerspectiveProjection {
            fov: 45.0_f32.to_radians(),
            aspect_ratio: 1120.0 / 760.0,
            ..default()
        };
        p.update(1120.0, 760.0);
        Projection::Perspective(p)
    };
    let make_ortho = || {
        let mut o = OrthographicProjection {
            scaling_mode: ScalingMode::FixedVertical {
                viewport_height: 1.0,
            },
            ..OrthographicProjection::default_3d()
        };
        o.update(1120.0, 760.0);
        Projection::Orthographic(o)
    };

    let house_min = Vec3::new(-6.68, -0.36, -3.41);
    let house_max = Vec3::new(1.72, 4.40, 2.79);
    let outlier_min = Vec3::new(-15.49, -5.0, 12.61);
    let outlier_max = Vec3::new(-15.49, 4.40, 13.41);
    let spawn_house =
        |world: &mut World, meshes: &mut Assets<Mesh>, materials: &mut Assets<StandardMaterial>| {
            let mat = materials.add(StandardMaterial {
                double_sided: false,
                cull_mode: Some(Face::Back),
                ..default()
            });
            let mesh = meshes.add(Cuboid::new(1.0, 1.0, 1.0));
            world.spawn((
                UsdPrimRef::new("/World/House"),
                Mesh3d(mesh),
                MeshMaterial3d(mat),
                GlobalTransform::IDENTITY,
                Aabb::from_min_max(house_min, house_max),
                InheritedVisibility::VISIBLE,
            ));
        };

    // Baseline: house alone.
    let (house_only_cam, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        spawn_house(w, m, mat);
    });

    // Case 2: real disconnected 3D component at (-15.49, 0, +13.0) MUST be preserved.
    let (with_3d_outlier, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        spawn_house(w, m, mat);
        let box_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let box_mesh = m.add(Cuboid::new(1.0, 1.0, 1.0));
        w.spawn((
            UsdPrimRef::new("/World/DisconnectedBox"),
            Mesh3d(box_mesh),
            MeshMaterial3d(box_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(Vec3::new(-15.99, -0.5, 12.5), Vec3::new(-14.99, 0.5, 13.5)),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        with_3d_outlier.focus.x < house_only_cam.focus.x - 2.0
            && with_3d_outlier.distance > house_only_cam.distance * 1.2,
        "real 3D disconnected component must be preserved in initial fit: got {:?} vs house {:?}",
        with_3d_outlier.focus,
        house_only_cam.focus
    );

    // Case 3: disconnected double-sided planar sheet at (-15.49, 0, +13.0) MUST be preserved.
    let (with_double_sided, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        spawn_house(w, m, mat);
        let ds_mat = mat.add(StandardMaterial {
            double_sided: true,
            cull_mode: None,
            ..default()
        });
        let sheet = m.add(yz_quad(-15.49, -5.0, 4.4, 12.61, 13.41, false));
        w.spawn((
            UsdPrimRef::new("/World/DoubleSidedSheet"),
            Mesh3d(sheet),
            MeshMaterial3d(ds_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(outlier_min, outlier_max),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        with_double_sided.focus.x < house_only_cam.focus.x - 2.0
            && with_double_sided.distance > house_only_cam.distance * 1.2,
        "double-sided planar sheet must be preserved in initial fit: got {:?} vs house {:?}",
        with_double_sided.focus,
        house_only_cam.focus
    );

    // Case 4a: disconnected single-sided planar sheet facing +Z toward camera MUST be preserved.
    let (with_pos_z_sheet, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        spawn_house(w, m, mat);
        let ss_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let sheet = m.add(xy_quad_pos_z(-15.9, -15.1, -5.0, 4.4, 13.0));
        w.spawn((
            UsdPrimRef::new("/World/FrontFacingPosZSheet"),
            Mesh3d(sheet),
            MeshMaterial3d(ss_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(Vec3::new(-15.9, -5.0, 13.0), Vec3::new(-15.1, 4.4, 13.0)),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        with_pos_z_sheet.focus.x < house_only_cam.focus.x - 2.0
            && with_pos_z_sheet.distance > house_only_cam.distance * 1.2,
        "single-sided +Z planar sheet facing camera must be preserved: got {:?} vs house {:?}",
        with_pos_z_sheet.focus,
        house_only_cam.focus
    );

    // Case 4b: disconnected single-sided planar sheet facing +X toward perspective eye MUST be preserved.
    let (with_pos_x_sheet, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        spawn_house(w, m, mat);
        let ss_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let sheet = m.add(yz_quad(-15.49, -5.0, 4.4, 12.61, 13.41, true));
        w.spawn((
            UsdPrimRef::new("/World/FrontFacingPosXSheet"),
            Mesh3d(sheet),
            MeshMaterial3d(ss_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(outlier_min, outlier_max),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        with_pos_x_sheet.focus.x < house_only_cam.focus.x - 2.0
            && with_pos_x_sheet.distance > house_only_cam.distance * 1.2,
        "single-sided +X planar sheet facing perspective eye must be preserved: got {:?} vs house {:?}",
        with_pos_x_sheet.focus,
        house_only_cam.focus
    );

    // Case 5: scene containing ONLY backface-culled planar mesh(es) MUST fall back cleanly to all geometry.
    let (backface_only_cam, _, _) = run_initial_fit(make_persp(), |w, m, mat| {
        let ss_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let sheet = m.add(yz_quad(-15.49, -5.0, 4.4, 12.61, 13.41, false));
        w.spawn((
            UsdPrimRef::new("/World/OnlyBackfaceSheet"),
            Mesh3d(sheet),
            MeshMaterial3d(ss_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(outlier_min, outlier_max),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        (backface_only_cam.focus.x - (-15.49)).abs() < 0.25
            && (backface_only_cam.focus.z - 13.01).abs() < 1.0,
        "backface-only scene must fall back cleanly to framing all visible geometry: got {:?}",
        backface_only_cam.focus
    );

    // Case 6: Orthographic initial fit excludes strictly edge-on/back-facing single-sided planar
    // outlier while keeping +Y planar floor.
    let floor_min = Vec3::new(-9.0, -0.36, -5.0);
    let floor_max = Vec3::new(4.0, -0.36, 4.5);
    let (ortho_house_and_floor, _, _) = run_initial_fit(make_ortho(), |w, m, mat| {
        spawn_house(w, m, mat);
        let ss_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let floor = m.add(xz_floor_pos_y(
            floor_min.x,
            floor_max.x,
            floor_min.y,
            floor_min.z,
            floor_max.z,
        ));
        w.spawn((
            UsdPrimRef::new("/World/Floor"),
            Mesh3d(floor),
            MeshMaterial3d(ss_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(floor_min, floor_max),
            InheritedVisibility::VISIBLE,
        ));
    });
    let (ortho_with_outlier, _, _) = run_initial_fit(make_ortho(), |w, m, mat| {
        spawn_house(w, m, mat);
        let ss_mat = mat.add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });
        let floor = m.add(xz_floor_pos_y(
            floor_min.x,
            floor_max.x,
            floor_min.y,
            floor_min.z,
            floor_max.z,
        ));
        let outlier = m.add(yz_quad(-15.49, -5.0, 4.4, 12.61, 13.41, false));
        w.spawn((
            UsdPrimRef::new("/World/Floor"),
            Mesh3d(floor),
            MeshMaterial3d(ss_mat.clone()),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(floor_min, floor_max),
            InheritedVisibility::VISIBLE,
        ));
        w.spawn((
            UsdPrimRef::new("/World/EdgeOnOutlier"),
            Mesh3d(outlier),
            MeshMaterial3d(ss_mat),
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(outlier_min, outlier_max),
            InheritedVisibility::VISIBLE,
        ));
    });
    assert!(
        (ortho_with_outlier.focus - ortho_house_and_floor.focus).length() < 1.0e-3
            && (ortho_with_outlier.distance - ortho_house_and_floor.distance).abs() < 1.0e-3,
        "orthographic initial fit must exclude edge-on/back-facing planar outlier while keeping +Y floor: got ({:?}, {}) vs ({:?}, {})",
        ortho_with_outlier.focus,
        ortho_with_outlier.distance,
        ortho_house_and_floor.focus,
        ortho_house_and_floor.distance
    );

    // Case 7: Degenerate zero-area mesh omitted from initial fit, preserved in explicit Frame All.
    let (with_zero_area, zero_area_extent, zero_area_geo) =
        run_initial_fit(make_persp(), |w, m, mat| {
            spawn_house(w, m, mat);
            let ss_mat = mat.add(StandardMaterial {
                double_sided: false,
                cull_mode: Some(Face::Back),
                ..default()
            });
            let degen = m.add(zero_area_mesh(Vec3::new(-50.0, 0.0, 50.0)));
            w.spawn((
                UsdPrimRef::new("/World/Degenerate"),
                Mesh3d(degen),
                MeshMaterial3d(ss_mat),
                GlobalTransform::IDENTITY,
                Aabb::from_min_max(Vec3::new(-50.5, -0.5, 49.5), Vec3::new(-49.5, 0.5, 50.5)),
                InheritedVisibility::VISIBLE,
            ));
        });
    assert!(
        (with_zero_area.focus - house_only_cam.focus).length() < 1.0e-3
            && (with_zero_area.distance - house_only_cam.distance).abs() < 1.0e-3,
        "zero-area mesh must be omitted from initial fit: got ({:?}, {}) vs house ({:?}, {})",
        with_zero_area.focus,
        with_zero_area.distance,
        house_only_cam.focus,
        house_only_cam.distance
    );
    let FramingOutcome::Fit(explicit_fit) = framing_for_scene_extent(
        &zero_area_extent,
        Some(&zero_area_geo),
        &ArcballCamera::default(),
        &make_persp(),
        Some(Vec2::new(1120.0, 760.0)),
        &CameraNavigationConfig::default(),
    ) else {
        panic!("explicit Frame All must succeed with degenerate zero-area mesh");
    };
    assert!(
        explicit_fit.focus.x < house_only_cam.focus.x - 10.0
            && explicit_fit.distance > house_only_cam.distance * 2.0,
        "explicit Frame All must still include zero-area mesh bounds: got ({:?}, {})",
        explicit_fit.focus,
        explicit_fit.distance
    );
}
