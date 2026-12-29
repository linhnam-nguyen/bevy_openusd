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

fn shift_ulp(mut value: f32, steps: i32) -> f32 {
    for _ in 0..steps.abs() {
        value = if steps > 0 {
            value.next_up()
        } else {
            value.next_down()
        };
    }
    value
}

fn crop_clip_extension_for_bounds(
    min: Vec3,
    max: Vec3,
) -> (ViewportCrop, super::super::clipping::SectionClipExtension) {
    use super::super::clipping::{
        SectionClipDiagnostics, SectionClipMaterial, SectionClipProjectionState,
        register_surface_observers, sync_section_box_clipping,
    };
    use crate::api::ViewerSettingsState;
    use crate::viewport::navigation::selection::HoveredTarget;
    use crate::viewport::rendering::scene::visualization::DisplayToggles;
    use bevy::asset::{AssetPlugin, RenderAssetUsages};
    use bevy::mesh::PrimitiveTopology;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::material::ProjectedSourceMaterial;

    let mut crop = ViewportCrop::default();
    crop.fit(1, min, max).expect("finite crop bounds");
    let fitted_crop = ViewportCrop {
        box_pose: crop.box_pose.clone(),
        stage_generation: crop.stage_generation,
    };

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<StandardMaterial>()
        .init_asset::<SectionClipMaterial>()
        .init_asset::<Mesh>()
        .insert_resource(SectionBoxState::default())
        .insert_resource(ViewerSettingsState::default())
        .insert_resource(DisplayToggles::default())
        .insert_resource(HoveredTarget::default())
        .insert_resource(SceneAnchorIndex::default())
        .insert_resource(SectionClipProjectionState::default())
        .insert_resource(SectionClipDiagnostics::default())
        .insert_resource(crop)
        .add_systems(Update, sync_section_box_clipping);
    register_surface_observers(&mut app);

    let center = min * 0.5 + max * 0.5;
    let span = (max - min).max(Vec3::ONE) * 4.0;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            (center - span).to_array(),
            (center + span).to_array(),
            (center + Vec3::new(span.x, -span.y, span.z)).to_array(),
        ],
    );
    let mesh = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let source = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let probe = app
        .world_mut()
        .spawn((
            Mesh3d(mesh),
            GlobalTransform::IDENTITY,
            MeshMaterial3d(source.clone()),
            ProjectedSourceMaterial(source),
            UsdPrimRef {
                path: "/World/CropProbe".to_owned(),
            },
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    let handle = app
        .world()
        .get::<MeshMaterial3d<SectionClipMaterial>>(probe)
        .expect("intersecting probe should receive SectionClipMaterial")
        .0
        .clone();
    let extension = app
        .world()
        .resource::<Assets<SectionClipMaterial>>()
        .get(&handle)
        .expect("SectionClipMaterial asset should exist")
        .extension
        .clone();
    (fitted_crop, extension)
}

fn assert_planes_keep_point(planes: &SectionBoxClipPlanes, point: Vec3) {
    for (index, plane) in planes.planes.iter().enumerate() {
        let signed_distance = plane.truncate().dot(point) + plane.w;
        assert!(
            signed_distance >= 0.0,
            "clip plane {index} rejected boundary point {point:?} (signed distance {signed_distance})"
        );
    }
}

fn assert_bounds_strictly_kept_with_ulp_margin(
    min: Vec3,
    max: Vec3,
    crop: &ViewportCrop,
    extension: &super::super::clipping::SectionClipExtension,
) {
    let planes = SectionBoxClipPlanes::from_transform(crop.box_pose.transform);
    let center = min * 0.5 + max * 0.5;
    let mut sample_points = Vec::with_capacity(14);
    for corner in 0..8 {
        sample_points.push(Vec3::new(
            if corner & 1 == 0 { min.x } else { max.x },
            if corner & 2 == 0 { min.y } else { max.y },
            if corner & 4 == 0 { min.z } else { max.z },
        ));
    }
    sample_points.extend([
        Vec3::new(min.x, center.y, center.z),
        Vec3::new(max.x, center.y, center.z),
        Vec3::new(center.x, min.y, center.z),
        Vec3::new(center.x, max.y, center.z),
        Vec3::new(center.x, center.y, min.z),
        Vec3::new(center.x, center.y, max.z),
    ]);

    for point in sample_points {
        assert!(
            extension.keeps_world_point(point),
            "fitted crop rejected exact boundary point {point:?} for bounds [{min:?}, {max:?}]"
        );
        assert_planes_keep_point(&planes, point);

        for axis in 0..3 {
            for steps in [-8, 8] {
                let mut perturbed = point;
                perturbed[axis] = shift_ulp(perturbed[axis], steps);
                assert!(
                    extension.keeps_world_point(perturbed),
                    "fitted crop rejected {steps:+} ULP axis-{axis} perturbation {perturbed:?} of {point:?}"
                );
                assert_planes_keep_point(&planes, perturbed);
            }
        }
    }
}

#[test]
fn fitted_crop_keeps_coplanar_mounting_plate_top_face_without_striping() {
    let min = Vec3::new(21.241_692, 2.311_925, -10.649_555);
    let max = Vec3::new(21.438_322, 2.42, -10.428_367);
    let top_plate_center = Vec3::new(21.340_008, 2.42, -10.538_961);

    let (crop, extension) = crop_clip_extension_for_bounds(min, max);
    let world_to_crop = crop
        .box_pose
        .transform
        .to_matrix()
        .as_dmat4()
        .inverse()
        .as_mat4();
    let crop_position = world_to_crop.transform_point3(top_plate_center);
    assert!(
        crop_position.cmpge(Vec3::splat(-0.5)).all() && crop_position.cmple(Vec3::splat(0.5)).all(),
        "top plate center mapped outside unit crop cube: {crop_position:?}"
    );
    assert!(
        extension.keeps_world_point(top_plate_center),
        "fitted crop shader/CPU test discarded coplanar top plate center {top_plate_center:?}"
    );
    assert_bounds_strictly_kept_with_ulp_margin(min, max, &crop, &extension);

    let raw_half = max * 0.5 - min * 0.5;
    let fitted_half = crop.box_pose.transform.scale * 0.5;
    let clearance = fitted_half - raw_half;
    assert!(
        clearance.cmpgt(Vec3::ZERO).all() && clearance.cmplt(Vec3::splat(0.0005)).all(),
        "fitted crop clearance must stay positive and tightly bounded (< 0.5 mm), got {clearance:?}"
    );
}

#[test]
fn fitted_crop_keeps_boundary_faces_across_scales_and_planar_quads() {
    let cases = [
        (
            "near-origin building",
            Vec3::new(-4.8, 0.0, -3.6),
            Vec3::new(4.8, 4.8, 3.6),
            Vec3::new(0.005, 0.002, 0.005),
        ),
        (
            "thin 1.9 cm plate at 2.42 m",
            Vec3::new(21.241_692, 2.401, -10.649_555),
            Vec3::new(21.438_322, 2.42, -10.428_367),
            Vec3::splat(0.0005),
        ),
        (
            "500 m large-offset component",
            Vec3::new(500.0, 2.31, -500.0),
            Vec3::new(500.1, 2.41, -499.9),
            Vec3::new(0.003, 0.0005, 0.003),
        ),
        (
            "5000 m civil-offset component",
            Vec3::new(5_000.0, 2.31, -3_000.0),
            Vec3::new(5_000.2, 2.42, -2_999.8),
            Vec3::new(0.025, 0.0005, 0.015),
        ),
        (
            "zero-thickness planar quad at 2.42 m",
            Vec3::new(21.241_692, 2.42, -10.649_555),
            Vec3::new(21.438_322, 2.42, -10.428_367),
            Vec3::splat(MIN_CROP_HALF_EXTENT + 1.0e-5),
        ),
        (
            "zero-thickness planar quad at 500 m",
            Vec3::new(500.0, 500.0, -500.0),
            Vec3::new(500.2, 500.0, -499.8),
            Vec3::splat(0.003),
        ),
    ];

    for (label, min, max, max_clearance) in cases {
        let (crop, extension) = crop_clip_extension_for_bounds(min, max);
        let pose = crop
            .read_model()
            .pose
            .expect("fitted crop must publish a pose");
        let expected_center = min * 0.5 + max * 0.5;
        assert_eq!(
            pose.center,
            expected_center.to_array(),
            "{label}: fitted center drifted"
        );
        assert_bounds_strictly_kept_with_ulp_margin(min, max, &crop, &extension);

        let raw_half = (max * 0.5 - min * 0.5).max(Vec3::ZERO);
        let fitted_half = Vec3::from_array(pose.half_extents);
        let clearance = fitted_half - raw_half;
        assert!(
            clearance.cmpgt(Vec3::ZERO).all(),
            "{label}: clearance must be strictly positive, got {clearance:?}"
        );
        assert!(
            clearance.cmple(max_clearance).all(),
            "{label}: clearance {clearance:?} exceeded tight bound {max_clearance:?}"
        );
    }
}

#[test]
fn restore_preserves_exact_crop_pose_without_adding_clearance() {
    let mut crop = ViewportCrop::default();
    let explicit_pose = CropBoxPose {
        center: [21.340_008, 2.365_962_5, -10.538_961],
        half_extents: [0.098_315_24, 0.054_037_57, 0.110_594_27],
        rotation_xyzw: Quat::from_rotation_y(0.7).normalize().to_array(),
    };
    let expected = explicit_pose.validated().expect("explicit pose is valid");

    crop.restore(3, explicit_pose)
        .expect("explicit crop pose restore must succeed");
    let restored = crop
        .read_model()
        .pose
        .expect("restored crop must publish pose");
    assert_eq!(
        restored.center.map(f32::to_bits),
        expected.center.map(f32::to_bits)
    );
    assert_eq!(
        restored.half_extents.map(f32::to_bits),
        expected.half_extents.map(f32::to_bits)
    );
    assert_eq!(
        crop.box_pose.transform.scale,
        Vec3::from_array(expected.half_extents) * 2.0
    );

    let min_extent_pose = CropBoxPose {
        center: [0.0, 2.42, 0.0],
        half_extents: [MIN_CROP_HALF_EXTENT; 3],
        rotation_xyzw: Quat::IDENTITY.to_array(),
    };
    crop.restore(4, min_extent_pose)
        .expect("minimum half-extent restore must succeed");
    let restored_min = crop
        .read_model()
        .pose
        .expect("restored min pose must be present");
    assert_eq!(
        restored_min.half_extents.map(f32::to_bits),
        min_extent_pose.half_extents.map(f32::to_bits)
    );
}
