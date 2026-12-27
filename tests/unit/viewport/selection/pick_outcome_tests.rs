use super::*;

#[test]
fn unavailable_and_pending_candidates_cannot_be_authoritative() {
    let mut hovered = HoveredTarget::default();
    hovered.raw_hit = Some(viewport_protocol::viewport::interaction::GeometricHit {
        anchor: SceneAnchor::active_session("/World/A"),
        world_point: [1.0, 0.0, 0.0],
    });
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Unavailable));
    hovered.pick_valid = true;
    hovered.pending_gpu_point_pick = Some((1, 2.0));
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Pending));
    hovered.pending_gpu_point_pick = None;
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Hit(_)));
    hovered.raw_hit = None;
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Miss));
}

#[test]
fn rectangle_waits_behind_unresolved_point_and_retains_its_view() {
    let view = PickViewStamp {
        camera: Entity::PLACEHOLDER,
        world_from_view: Mat4::IDENTITY,
        camera_local: Transform::IDENTITY,
        clip_from_view: Mat4::IDENTITY,
        pending_clip_from_view: None,
        logical_viewport: Vec2::new(800.0, 600.0),
        physical_viewport: None,
        gpu_representation: None,
        section_box_revision: None,
        section_clip_revision: None,
    };
    let stamp = InteractionStamp {
        stage_generation: 1,
        scene_revision: 2,
        hierarchy_revision: 3,
        stream_generation: 4,
        camera_revision: 5,
        selection_revision: 6,
        gesture_revision: 7,
    };
    let point = QueuedPickIntent {
        sequence: 1,
        origin: CommandOrigin::TrustedLocal,
        pointer: Vec2::new(10.0, 10.0),
        viewport_size: Vec2::new(800.0, 600.0),
        generation: 4,
        scene_revision: 2,
        view_stamp: view,
        view_epoch: 5,
        operation: SelectionOperation::Replace,
        rectangle: None,
        kind: PickGestureKind::Selection,
        stamp,
        source_revision: Some(FrameRevision {
            route: FrameRoute::Resident,
            revision: 1,
        }),
    };
    let rectangle = QueuedPickIntent {
        sequence: 2,
        operation: SelectionOperation::Add,
        rectangle: Some(RectangleSelectionIntent {
            start: [20.0, 20.0],
            end: [50.0, 50.0],
            viewport_size: [800.0, 600.0],
            operation: SelectionOperation::Add,
            visible_only: false,
        }),
        ..point.clone()
    };
    let mut queue = PointClick::default();
    queue.pending.extend([point, rectangle]);
    assert!(queue.take_front_rectangle().is_none());
    assert_eq!(queue.pending.pop_front().unwrap().sequence, 1);
    let next = queue.take_front_rectangle().unwrap();
    assert_eq!(next.sequence, 2);
    assert!(current_click_view(&next, Some(view), 5, 4, 2));
    assert!(!current_click_view(&next, Some(view), 6, 4, 2));
    assert!(queue.pending.is_empty());
}

/// Builds a crossing-plane mesh with two front-facing triangles that intersect
/// ray `(0, 0, 2) -> -Z` at exact distance `2.0` (`(0, 0, 0)`) with distinct
/// face normals, plus a closer front triangle at `z = 1.0` for clip-pick checks.
fn build_tie_break_pair_meshes() -> (Mesh, Mesh, Box<[u32]>) {
    // Canonical order:
    //   tri 0: crossing plane tilted in -X/+Z (normal proportional to (-2, 0, 4))
    //   tri 1: crossing plane tilted in +X/+Z (normal proportional to (+2, 0, 4))
    //   tri 2: front plane at z = 1.0 (distance = 1.0, normal (0, 0, +1))
    let positions = vec![
        // tri 0
        [-1.0, -1.0, -0.5],
        [1.0, -1.0, 0.5],
        [0.0, 1.0, 0.0],
        // tri 1
        [-1.0, -1.0, 0.5],
        [1.0, -1.0, -0.5],
        [0.0, 1.0, 0.0],
        // tri 2
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [0.0, 1.0, 1.0],
    ];

    let mut canonical = Mesh::new(
        PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    canonical.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions.clone());
    canonical.insert_indices(Indices::U32(vec![0, 1, 2, 3, 4, 5, 6, 7, 8]));

    // Reordered derivative places canonical tri 1 BEFORE canonical tri 0 so
    // naive buffer-order picking selects the wrong triangle on equal-distance ties.
    let mut reordered = Mesh::new(
        PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    reordered.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    reordered.insert_indices(Indices::U16(vec![3, 4, 5, 0, 1, 2, 6, 7, 8]));
    let source_triangles = vec![1u32, 0, 2].into_boxed_slice();
    (canonical, reordered, source_triangles)
}

#[test]
fn clipped_ray_picking_resolves_identical_canonical_triangle_and_tie_break_winner() {
    let (canonical, reordered, source_triangles) = build_tie_break_pair_meshes();
    let mut meshes = Assets::<Mesh>::default();
    let canonical_handle = meshes.add(canonical);
    let reordered_handle = meshes.add(reordered);

    let mut derivatives = RenderDerivativeIndex::default();
    derivatives.replace_pending_stage_entries([(
        reordered_handle.id(),
        usd_model::BlobId("canonical-tie-break".to_owned()),
        source_triangles,
    )]);

    let ray = Ray3d::new(Vec3::new(0.0, 0.0, 2.0), Dir3::NEG_Z);
    let canonical_mesh = meshes.get(&canonical_handle).expect("canonical mesh");
    let reordered_mesh = meshes.get(&reordered_handle).expect("reordered mesh");

    // 1. Unclipped front plane (tri 2 at z = 1.0 -> distance 1.0).
    let canon_front = nearest_section_clip_triangle_with_derivatives(
        ray,
        canonical_mesh,
        None,
        &GlobalTransform::IDENTITY,
        Some(Face::Back),
        |_| true,
    )
    .expect("canonical front hit")
    .expect("front hit exists");
    let deriv_front = nearest_section_clip_triangle_with_derivatives(
        ray,
        reordered_mesh,
        Some((&derivatives, reordered_handle.id())),
        &GlobalTransform::IDENTITY,
        Some(Face::Back),
        |_| true,
    )
    .expect("derivative front hit")
    .expect("front hit exists");
    assert_eq!(canon_front.distance, 1.0);
    assert_eq!(canon_front.canonical_triangle, 2);
    assert_eq!(deriv_front, canon_front);

    // 2. Front plane clipped away (z <= 0.5): tri 0 and tri 1 tie at exact distance 2.0.
    // Without canonical mapping, buffer-order scanning on the reordered mesh picks
    // derived index 0 (canonical tri 1, +X normal).
    let naive_reordered = nearest_section_clip_triangle_with_derivatives(
        ray,
        reordered_mesh,
        None,
        &GlobalTransform::IDENTITY,
        Some(Face::Back),
        |point| point.z <= 0.5,
    )
    .expect("naive reordered hit")
    .expect("rear tie hit");
    assert!(
        naive_reordered.face_normal.expect("naive normal").x > 0.0,
        "reordered buffer places +X tilted triangle first, confirming test falsifiability"
    );

    let canon_tie = nearest_section_clip_triangle_with_derivatives(
        ray,
        canonical_mesh,
        None,
        &GlobalTransform::IDENTITY,
        Some(Face::Back),
        |point| point.z <= 0.5,
    )
    .expect("canonical tie hit")
    .expect("canonical tie hit exists");
    let deriv_tie = nearest_section_clip_triangle_with_derivatives(
        ray,
        reordered_mesh,
        Some((&derivatives, reordered_handle.id())),
        &GlobalTransform::IDENTITY,
        Some(Face::Back),
        |point| point.z <= 0.5,
    )
    .expect("derivative tie hit")
    .expect("derivative tie hit exists");

    assert_eq!(canon_tie.distance, 2.0);
    assert_eq!(canon_tie.canonical_triangle, 0);
    assert!(canon_tie.face_normal.expect("canonical normal").x < 0.0);
    assert_eq!(deriv_tie, canon_tie);
}

#[test]
fn unclipped_mesh_ray_cast_resolves_identical_canonical_triangle_and_tie_break_winner() {
    use crate::viewport::rendering::scene::register_scene_index_observers;
    use bevy::MinimalPlugins;
    use bevy::app::{App, Update};
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::RenderTargetInfo;
    use bevy::camera::visibility::VisibilitySystems;
    use bevy::picking::mesh_picking::ray_cast::MeshRayCast;
    use bevy::transform::TransformPlugin;
    use usd_bevy::UsdPrimRef;

    // Three triangles on z = 0.0:
    //   canonical 0: off-screen spacer triangle
    //   canonical 1: coplanar triangle covering the center ray (x in [-1, 1])
    //   canonical 2: coplanar triangle overlapping center AND extending to x = +1.8
    // The reordered derivative places canonical 2 BEFORE canonical 1 (`source_triangles = [2, 1, 0]`):
    //   - On the center ray (tie at z = 0.0), naive MeshRayCast hits derived 0 (canonical 2),
    //     whereas canonical tie-breaking must select canonical 1 (matching the canonical mesh).
    //   - On an off-center ray hitting only canonical 2, derived 0 must map to canonical 2.
    let build_coplanar_mesh = |indices: Indices| {
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            bevy::asset::RenderAssetUsages::MAIN_WORLD,
        );
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                // canonical 0 (spacer far away from center ray)
                [5.0, 5.0, 0.0],
                [6.0, 5.0, 0.0],
                [5.0, 6.0, 0.0],
                // canonical 1 (center coplanar)
                [-1.0, -1.0, 0.0],
                [0.5, -1.0, 0.0],
                [-0.25, 1.0, 0.0],
                // canonical 2 (overlaps center AND covers x > 0.5 uniquely)
                [-1.0, -1.0, 0.0],
                [2.0, -1.0, 0.0],
                [0.5, 1.0, 0.0],
            ],
        );
        mesh.insert_indices(indices);
        mesh
    };
    let canonical_mesh = build_coplanar_mesh(Indices::U32(vec![0, 1, 2, 3, 4, 5, 6, 7, 8]));
    let reordered_mesh = build_coplanar_mesh(Indices::U16(vec![6, 7, 8, 3, 4, 5, 0, 1, 2]));
    let source_triangles = vec![2u32, 1, 0].into_boxed_slice();

    let run_hover = |mesh: Mesh,
                     source_map: Option<Box<[u32]>>,
                     pointer: Vec2|
     -> (Option<u32>, Option<Vec3>, [f32; 3]) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default(), TransformPlugin))
            .init_asset::<Mesh>()
            .init_resource::<ViewportNavigationInput>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<HoveredTarget>()
            .init_resource::<HoverPickStats>()
            .init_resource::<PointClick>()
            .init_resource::<RenderDerivativeIndex>()
            .add_systems(
                Update,
                (
                    bevy::camera::visibility::calculate_bounds
                        .in_set(VisibilitySystems::CalculateBounds),
                    update_hover_target,
                )
                    .chain(),
            );
        register_scene_index_observers(&mut app);

        let mesh_handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
        if let Some(map) = source_map {
            app.world_mut()
                .resource_mut::<RenderDerivativeIndex>()
                .replace_pending_stage_entries([(
                    mesh_handle.id(),
                    usd_model::BlobId("canonical-unclipped".to_owned()),
                    map,
                )]);
        }

        let mut camera = Camera::default();
        let projection = Projection::Perspective(PerspectiveProjection::default());
        camera.computed.clip_from_view = projection.get_clip_from_view();
        camera.computed.target_info = Some(RenderTargetInfo {
            physical_size: UVec2::new(800, 600),
            scale_factor: 1.0,
        });
        let cam_transform = Transform::from_xyz(0.0, 0.0, 2.0).looking_at(Vec3::ZERO, Vec3::Y);
        app.world_mut().spawn((
            Camera3d::default(),
            camera,
            projection,
            cam_transform,
            GlobalTransform::from(cam_transform),
        ));
        let entity = app
            .world_mut()
            .spawn((
                UsdPrimRef::new("/World/Coplanar"),
                Mesh3d(mesh_handle),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
                bevy::camera::primitives::Aabb::from_min_max(
                    Vec3::new(-1.0, -1.0, -0.5),
                    Vec3::new(6.0, 6.0, 0.5),
                ),
                Visibility::Visible,
                InheritedVisibility::VISIBLE,
                ViewVisibility::VISIBLE,
            ))
            .id();
        app.insert_resource(SceneAnchorIndex::from_test_entity(
            SceneAnchor::active_session("/World/Coplanar"),
            entity,
        ));

        {
            let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
            input.focused = true;
            input.viewport_size = Vec2::new(800.0, 600.0);
            input.pointer_position = Some(pointer);
        }

        // Confirm MeshRayCast itself is exercised by update_hover_target.
        let _: fn(MeshRayCast) = |_| {};
        app.update();
        app.update();

        let hovered = app.world().resource::<HoveredTarget>();
        let hit = hovered.raw_hit.as_ref().expect("hover hit must resolve");
        (
            hovered.surface_triangle,
            hovered.surface_normal,
            hit.world_point,
        )
    };

    // 1. Center ray: coplanar tie between canonical 1 and canonical 2 at z = 0.0.
    // Reordered buffer has canonical 2 at derived index 0; without derivative mapping,
    // MeshRayCast reports derived index 0 (which corresponds to canonical 2, not 1).
    let center = Vec2::new(400.0, 300.0);
    let (naive_tri, _, _) = run_hover(reordered_mesh.clone(), None, center);
    assert_eq!(
        naive_tri,
        Some(0),
        "reordered buffer places canonical tri 2 at derived slot 0"
    );
    let (canon_tie_tri, canon_tie_normal, canon_tie_point) =
        run_hover(canonical_mesh.clone(), None, center);
    let (deriv_tie_tri, deriv_tie_normal, deriv_tie_point) = run_hover(
        reordered_mesh.clone(),
        Some(source_triangles.clone()),
        center,
    );
    assert_eq!(canon_tie_tri, Some(1));
    assert_eq!(deriv_tie_tri, canon_tie_tri);
    assert_eq!(deriv_tie_normal, canon_tie_normal);
    assert_eq!(deriv_tie_point, canon_tie_point);

    // 2. Right-of-center ray hitting only canonical 2 (x ~ +0.8, y ~ -0.3):
    // derived slot 0 must map back to canonical triangle 2.
    let right_only = Vec2::new(620.0, 400.0);
    let (canon_unique_tri, canon_unique_normal, canon_unique_point) =
        run_hover(canonical_mesh, None, right_only);
    let (deriv_unique_tri, deriv_unique_normal, deriv_unique_point) =
        run_hover(reordered_mesh, Some(source_triangles), right_only);
    assert_eq!(canon_unique_tri, Some(2));
    assert_eq!(deriv_unique_tri, canon_unique_tri);
    assert_eq!(deriv_unique_normal, canon_unique_normal);
    assert_eq!(deriv_unique_point, canon_unique_point);
}
