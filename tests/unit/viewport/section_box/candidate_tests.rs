use super::*;

#[test]
fn occlusion_rejects_applied_and_retiring_clip_projection() {
    let mut projection = SectionClipProjectionState::default();
    let entity = Entity::PLACEHOLDER;
    assert!(projection.occlusion_compatible());
    projection.last_clip_requested = true;
    assert!(!projection.occlusion_compatible());
    projection.last_clip_requested = false;
    projection.last_crop_transform = Some(Mat4::IDENTITY);
    assert!(!projection.occlusion_compatible());
    projection.last_crop_transform = None;
    projection.active_entities.insert(entity);
    assert!(!projection.occlusion_compatible());
    projection.active_entities.clear();
    projection.clipped_entities.insert(entity);
    assert!(!projection.occlusion_compatible());
    projection.clipped_entities.clear();
    projection.crop_outside.insert(entity);
    assert!(!projection.occlusion_compatible());
    projection.crop_outside.clear();
    projection.pending.extend([entity]);
    assert!(!projection.occlusion_compatible());
    projection.pending.clear();
    projection.section_meshes.insert(entity);
    assert!(!projection.occlusion_compatible());
    projection.section_meshes.clear();
    assert!(projection.occlusion_compatible());
}

#[test]
fn classification_does_not_conflate_outside_with_intersecting() {
    let mut intersecting = HashSet::new();
    let mut outside = HashSet::new();
    let entity = Entity::PLACEHOLDER;
    assert!(set_relation(
        &mut intersecting,
        &mut outside,
        entity,
        VolumeRelation::Outside
    ));
    assert!(!intersecting.contains(&entity));
    assert!(outside.contains(&entity));
    assert!(!set_relation(
        &mut intersecting,
        &mut outside,
        entity,
        VolumeRelation::Outside
    ));
    assert!(set_relation(
        &mut intersecting,
        &mut outside,
        entity,
        VolumeRelation::Intersecting
    ));
    assert!(intersecting.contains(&entity));
    assert!(!outside.contains(&entity));
    assert!(set_relation(
        &mut intersecting,
        &mut outside,
        entity,
        VolumeRelation::Inside
    ));
    assert!(intersecting.is_empty() && outside.is_empty());
}

#[test]
fn generated_source_is_not_excluded_by_reduced_bounds() {
    let mut pose = SectionBoxState::default();
    pose.clip_planes =
        super::super::super::SectionBoxClipPlanes::from_transform(Transform::IDENTITY);
    let global = GlobalTransform::from_translation(Vec3::splat(5.0));
    let bounds = Some((Vec3::ZERO, Vec3::splat(0.1)));
    assert_eq!(
        relation(Some(&pose), Some(&global), bounds, false),
        VolumeRelation::Outside
    );
    assert_eq!(
        relation(Some(&pose), Some(&global), bounds, true),
        VolumeRelation::Intersecting
    );
    assert_eq!(
        relation(Some(&pose), Some(&global), None, false),
        VolumeRelation::Intersecting
    );
}

#[test]
fn generated_source_pick_uses_both_current_volumes() {
    let mut projection = SectionClipProjectionState::default();
    let entity = Entity::PLACEHOLDER;
    projection.crop_candidates.insert(entity);
    projection.section_candidates.insert(entity);
    projection.last_crop_transform = Some(Mat4::from_translation(Vec3::new(0.5, 0.0, 0.0)));
    projection.last_clip_transform = Some(Mat4::IDENTITY);
    projection.crop_world_to_box = projection.last_crop_transform.and_then(qualified_inverse);
    projection.section_world_to_box = projection.last_clip_transform.and_then(qualified_inverse);
    assert!(projection.keeps_occurrence_point(entity, Vec3::new(0.25, 0.0, 0.0)));
    assert!(!projection.keeps_occurrence_point(entity, Vec3::new(-0.25, 0.0, 0.0)));
    assert!(!projection.keeps_occurrence_point(entity, Vec3::new(0.75, 0.0, 0.0)));
    projection.crop_outside.insert(entity);
    assert!(!projection.keeps_occurrence_point(entity, Vec3::new(0.25, 0.0, 0.0)));
}

#[test]
fn diagnostics_count_only_current_intersections() {
    let mut projection = SectionClipProjectionState::default();
    let entity = Entity::PLACEHOLDER;
    projection.crop_candidates.insert(entity);
    let mut diagnostics = SectionClipDiagnostics::default();
    diagnostics.unsupported_entities.insert(entity);
    assert_eq!(unsupported_count(&projection, &diagnostics), 1);
    projection.crop_candidates.clear();
    assert_eq!(unsupported_count(&projection, &diagnostics), 0);
}

#[test]
fn provisional_rectangle_is_rejected_for_either_clipping_volume() {
    let mut projection = SectionClipProjectionState::default();
    assert!(projection.bounds_rectangle_admitted());
    projection.last_crop_transform = Some(Mat4::IDENTITY);
    assert!(!projection.bounds_rectangle_admitted());
    projection.last_crop_transform = None;
    projection.last_clip_requested = true;
    assert!(!projection.bounds_rectangle_admitted());
    projection.last_clip_requested = false;
    assert!(projection.bounds_rectangle_admitted());
}

#[test]
fn shared_asset_change_reclassifies_even_with_stale_component_bounds() {
    use bevy::asset::{AssetApp, AssetPlugin, RenderAssetUsages};
    use bevy::mesh::PrimitiveTopology;
    #[derive(Resource)]
    struct TestCrop(SectionBoxState);
    fn classify(
        mut projection: ResMut<SectionClipProjectionState>,
        mut geometry: CropGeometry,
        pose: Res<TestCrop>,
        mut commands: Commands,
    ) {
        let mut affected = HashSet::new();
        reconcile(
            &mut projection,
            &mut geometry,
            Some(&pose.0),
            None,
            pose.is_changed(),
            false,
            &mut affected,
            &mut commands,
        );
    }
    let mut pose = SectionBoxState::default();
    pose.clip_planes =
        super::super::super::SectionBoxClipPlanes::from_transform(Transform::IDENTITY);
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .init_asset::<Mesh>()
        .insert_resource(TestCrop(pose))
        .init_resource::<SectionClipProjectionState>()
        .add_systems(Update, classify);
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[4.0, 0.0, 0.0], [4.2, 0.0, 0.0], [4.0, 0.2, 0.0]],
    );
    let handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let stale = Aabb::from_min_max(Vec3::new(4.0, 0.0, 0.0), Vec3::new(4.2, 0.2, 0.0));
    let explicit = RenderLayers::layer(3);
    let first = app
        .world_mut()
        .spawn((
            Mesh3d(handle.clone()),
            GlobalTransform::IDENTITY,
            stale.clone(),
            explicit.clone(),
            UsdPrimRef {
                path: "/World/A".to_owned(),
            },
        ))
        .id();
    let second = app
        .world_mut()
        .spawn((
            Mesh3d(handle.clone()),
            GlobalTransform::IDENTITY,
            stale.clone(),
            UsdPrimRef {
                path: "/World/B".to_owned(),
            },
        ))
        .id();
    app.update();
    for entity in [first, second] {
        assert!(
            app.world()
                .resource::<SectionClipProjectionState>()
                .is_excluded(entity)
        );
        assert_eq!(
            app.world().get::<RenderLayers>(entity),
            Some(&RenderLayers::none())
        );
    }
    app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .get_mut(&handle)
        .unwrap()
        .insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.0, 0.0, 0.0], [0.2, 0.0, 0.0], [0.0, 0.2, 0.0]],
        );
    // Deliver the normal asset lifecycle notification before this projection update.
    app.world_mut()
        .resource_mut::<bevy::ecs::message::Messages<AssetEvent<Mesh>>>()
        .write(AssetEvent::Modified { id: handle.id() });
    app.update();
    for entity in [first, second] {
        assert!(
            !app.world()
                .resource::<SectionClipProjectionState>()
                .is_excluded(entity)
        );
        let bounds = app.world().get::<Aabb>(entity).unwrap();
        assert_eq!(bounds.center, stale.center);
        assert_eq!(bounds.half_extents, stale.half_extents);
    }
    assert_eq!(app.world().get::<RenderLayers>(first), Some(&explicit));
    assert!(app.world().get::<RenderLayers>(second).is_none());
}

#[test]
fn parent_motion_reclassifies_before_visibility() {
    use bevy::asset::{AssetApp, AssetPlugin, RenderAssetUsages};
    use bevy::camera::visibility::VisibilitySystems;
    use bevy::mesh::PrimitiveTopology;
    use bevy::transform::{TransformPlugin, TransformSystems};

    #[derive(Resource)]
    struct TestCrop(SectionBoxState);
    fn classify(
        mut projection: ResMut<SectionClipProjectionState>,
        mut geometry: CropGeometry,
        pose: Res<TestCrop>,
        mut commands: Commands,
    ) {
        let mut affected = HashSet::new();
        reconcile(
            &mut projection,
            &mut geometry,
            Some(&pose.0),
            None,
            pose.is_changed(),
            false,
            &mut affected,
            &mut commands,
        );
    }
    let mut pose = SectionBoxState::default();
    pose.clip_planes =
        super::super::super::SectionBoxClipPlanes::from_transform(Transform::IDENTITY);
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins((AssetPlugin::default(), TransformPlugin))
        .init_asset::<Mesh>()
        .insert_resource(TestCrop(pose))
        .init_resource::<SectionClipProjectionState>()
        .add_systems(
            PostUpdate,
            classify
                .after(TransformSystems::Propagate)
                .before(VisibilitySystems::CheckVisibility),
        );
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0; 3], [0.2, 0.0, 0.0], [0.0, 0.2, 0.0]],
    );
    let handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let parent = app
        .world_mut()
        .spawn(Transform::from_xyz(4.0, 0.0, 0.0))
        .id();
    let original = RenderLayers::layer(3);
    let child = app
        .world_mut()
        .spawn((
            Mesh3d(handle),
            Transform::IDENTITY,
            ChildOf(parent),
            original.clone(),
            UsdPrimRef {
                path: "/World/Moving".to_owned(),
            },
        ))
        .id();
    app.update();
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(child)
    );
    assert_eq!(
        app.world().get::<RenderLayers>(child),
        Some(&RenderLayers::none())
    );
    app.world_mut()
        .get_mut::<Transform>(parent)
        .unwrap()
        .translation = Vec3::ZERO;
    app.update();
    assert!(
        !app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(child)
    );
    assert_eq!(app.world().get::<RenderLayers>(child), Some(&original));
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation(),
        Vec3::ZERO
    );
    app.world_mut()
        .get_mut::<Transform>(child)
        .unwrap()
        .translation = Vec3::new(4.0, 0.0, 0.0);
    app.update();
    assert!(
        app.world()
            .resource::<SectionClipProjectionState>()
            .is_excluded(child)
    );
    assert_eq!(
        app.world().get::<RenderLayers>(child),
        Some(&RenderLayers::none())
    );
}

#[test]
fn qualified_inverse_preserves_rotated_large_offset_precision_and_rejects_invalid_matrices() {
    use bevy::math::DVec3;

    let rotated_y = Transform {
        translation: Vec3::new(5_000.0, 2.42, -3_000.0),
        rotation: Quat::from_rotation_y(0.7),
        scale: Vec3::new(0.2, 0.02, 0.2),
    };
    let matrix = rotated_y.to_matrix();
    let world_to_box = qualified_inverse(matrix).expect("rotated thin box must be invertible");
    let reference = matrix.as_dmat4().inverse();
    assert_eq!(
        world_to_box.to_cols_array().map(f32::to_bits),
        reference.as_mat4().to_cols_array().map(f32::to_bits),
        "qualified_inverse must match f64 inversion without f32 cofactor drift"
    );

    let top_face_center = rotated_y.transform_point(Vec3::new(0.0, 0.5, 0.0));
    let local_top = world_to_box.transform_point3(top_face_center);
    assert!(
        (local_top.y - 0.5).abs() < 1.0e-4,
        "rotated large-offset +Y face center drifted from 0.5: {local_top:?}"
    );
    assert!(
        local_top.x.abs() < 5.0e-3 && local_top.z.abs() < 5.0e-3,
        "rotated large-offset +Y face center lateral coords drifted from 0.0: {local_top:?}"
    );

    // Also verify a 3D tilt that couples the thin 0.02 m axis with the 5000 m offset.
    let tilted = Transform {
        translation: Vec3::new(5_000.0, 2.42, -3_000.0),
        rotation: Quat::from_rotation_z(0.7) * Quat::from_rotation_x(0.35),
        scale: Vec3::new(0.2, 0.02, 0.2),
    };
    let tilted_matrix = tilted.to_matrix();
    let tilted_inverse =
        qualified_inverse(tilted_matrix).expect("tilted large-offset box must be invertible");
    let tilted_reference = tilted_matrix.as_dmat4().inverse();
    assert_eq!(
        tilted_inverse.to_cols_array().map(f32::to_bits),
        tilted_reference.as_mat4().to_cols_array().map(f32::to_bits),
        "tilted large-offset inverse must match f64 inversion bit-for-bit"
    );
    let tilted_top_world = tilted_matrix
        .as_dmat4()
        .transform_point3(DVec3::new(0.0, 0.5, 0.0));
    let tilted_top_local = tilted_inverse.as_dmat4().transform_point3(tilted_top_world);
    assert!(
        (tilted_top_local.y - 0.5).abs() < 2.0e-2,
        "tilted large-offset +Y face center drifted excessively: {tilted_top_local:?}"
    );

    // Singular, zero-scale, NaN, infinite, and overflow-to-infinite matrices must return None.
    assert!(qualified_inverse(Mat4::ZERO).is_none());
    assert!(qualified_inverse(Mat4::from_scale(Vec3::new(1.0, 0.0, 1.0))).is_none());
    assert!(qualified_inverse(Mat4::from_scale(Vec3::new(1.0e-40, 1.0, 1.0))).is_none());
    assert!(qualified_inverse(Mat4::from_translation(Vec3::new(f32::NAN, 0.0, 0.0))).is_none());
    assert!(
        qualified_inverse(Mat4::from_translation(Vec3::new(f32::INFINITY, 0.0, 0.0))).is_none()
    );
    assert!(
        qualified_inverse(Mat4::from_translation(Vec3::new(
            0.0,
            f32::NEG_INFINITY,
            0.0
        )))
        .is_none()
    );
}
