use super::*;

fn prim(x: f32) -> ExtentPrim {
    ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(x, 0.0, 0.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-1.0, -1.0, -1.0],
            max: [1.0, 1.0, 1.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    }
}

fn recompute_scene_extent(prims: impl IntoIterator<Item = ExtentPrim>) -> SceneExtent {
    recompute_scene_extent_and_geometry(prims).0
}

#[test]
fn transformed_prim_recompute_keeps_unchanged_global_bounds() {
    let extent = recompute_scene_extent([prim(-100.0), prim(0.0), prim(100.0)]);
    let moved = prim(25.0);
    let updated = recompute_scene_extent([prim(-100.0), moved, prim(100.0)]);

    assert_eq!(extent.count, 3);
    assert_eq!(updated.count, 3);
    assert_eq!(updated.min, Vec3::new(-101.0, -1.0, -1.0));
    assert_eq!(updated.max, Vec3::new(101.0, 1.0, 1.0));
}

#[test]
fn add_and_remove_recompute_over_all_current_prims() {
    let added = prim(300.0);
    let with_added = recompute_scene_extent([prim(-100.0), prim(100.0), added]);
    let after_remove = recompute_scene_extent([prim(-100.0), added]);

    assert_eq!(with_added.count, 3);
    assert_eq!(with_added.max.x, 301.0);
    assert_eq!(after_remove.count, 2);
    assert_eq!(after_remove.min.x, -101.0);
    assert_eq!(after_remove.max.x, 301.0);
}

#[test]
fn removing_last_prim_returns_empty_extent() {
    let empty = recompute_scene_extent(std::iter::empty());

    assert_eq!(empty, SceneExtent::default());
}

#[test]
fn reload_replaces_previous_stage_bounds() {
    let reloaded = recompute_scene_extent([prim(-7.0), prim(12.0)]);

    assert_eq!(reloaded.count, 2);
    assert_eq!(reloaded.min.x, -8.0);
    assert_eq!(reloaded.max.x, 13.0);
    assert_eq!(reloaded.geometry_count, 2);
}

#[test]
fn local_extent_uses_world_transform_for_root_or_z_up_scene() {
    let mut root = prim(0.0);
    root.global = GlobalTransform::from(
        Transform::from_xyz(10.0, 20.0, 30.0)
            .with_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2)),
    );
    let extent = recompute_scene_extent([root]);

    assert_eq!(extent.count, 1);
    assert_eq!(extent.min, Vec3::new(9.0, 19.0, 29.0));
    assert_eq!(extent.max, Vec3::new(11.0, 21.0, 31.0));
}

#[test]
fn nonfinite_prim_bounds_are_ignored_without_poisoning_scene_extent() {
    let bad = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(f32::NAN, 0.0, f32::INFINITY)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [f32::NEG_INFINITY, 0.0, 0.0],
            max: [1.0, 1.0, 1.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    let extent = recompute_scene_extent([prim(10.0), bad]);

    assert_eq!(extent.count, 1);
    assert!(extent.valid_bounds().is_some());
    assert_eq!(extent.min, Vec3::new(9.0, -1.0, -1.0));
    assert_eq!(extent.max, Vec3::new(11.0, 1.0, 1.0));
}

#[test]
fn visible_geometry_bounds_ignores_origin_non_geometry_and_hidden_meshes() {
    let origin_non_geometry = ExtentPrim {
        global: GlobalTransform::IDENTITY,
        local: None,
        aabb: None,
        is_geometry: false,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    let hidden_mesh = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(-1000.0, 0.0, 0.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-10.0, -10.0, -10.0],
            max: [10.0, 10.0, 10.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: false,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    let visible_mesh = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(495.3, 10.0, 0.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-40.0, -10.0, -20.0],
            max: [40.0, 10.0, 20.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };

    let extent = recompute_scene_extent([origin_non_geometry, hidden_mesh, visible_mesh]);
    assert_eq!(extent.visible_geometry_count, 1);
    let (vmin, vmax) = extent
        .visible_geometry_bounds()
        .expect("visible geometry bounds");
    assert!((vmin - Vec3::new(455.3, 0.0, -20.0)).length() < 1.0e-3);
    assert!((vmax - Vec3::new(535.3, 20.0, 20.0)).length() < 1.0e-3);
    assert_eq!(extent.framing_bounds(), Some((vmin, vmax)));

    // When zero visible geometry exists, framing_bounds falls back to valid_bounds.
    let only_non_geometry = recompute_scene_extent([origin_non_geometry]);
    assert!(only_non_geometry.visible_geometry_bounds().is_none());
    assert_eq!(
        only_non_geometry.framing_bounds(),
        only_non_geometry.valid_bounds()
    );
}

#[test]
fn scene_framing_geometry_tracks_visible_mesh_obb_corners_ignores_hidden_and_compacts_huge_scenes() {
    let hidden = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(-500.0, 200.0, 0.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-5.0, -5.0, -5.0],
            max: [5.0, 5.0, 5.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: false,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    let non_geometry = ExtentPrim {
        global: GlobalTransform::IDENTITY,
        local: None,
        aabb: None,
        is_geometry: false,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    // Asymmetric tower (tall front-right) + low courtyard slab (back-left).
    let tower = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(10.0, 15.0, 10.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-5.0, -15.0, -5.0],
            max: [5.0, 15.0, 5.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };
    let slab = ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(-15.0, 0.5, -15.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [-15.0, -0.5, -15.0],
            max: [15.0, 0.5, 15.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::AlwaysVisible,
    };

    let (extent, geometry) =
        recompute_scene_extent_and_geometry([hidden, non_geometry, tower, slab]);
    assert_eq!(extent.visible_geometry_count, 2);
    assert_eq!(geometry.mesh_count(), 2);
    assert_eq!(geometry.points().len(), 16);
    // None of the visible points may occupy the phantom back-top empty corner (-30, 30, -30)
    // or the hidden mesh region around x = -500.
    assert!(geometry.points().iter().all(|p| p.x > -40.0));
    assert!(
        !geometry
            .points()
            .iter()
            .any(|p| p.x < -10.0 && p.y > 5.0 && p.z < -10.0),
        "per-mesh OBB points must not synthesize phantom empty AABB air above the low slab"
    );

    // All-hidden or empty scene produces empty SceneFramingGeometry.
    let (_hidden_extent, hidden_geo) = recompute_scene_extent_and_geometry([hidden, non_geometry]);
    assert!(hidden_geo.is_empty());
    assert_eq!(hidden_geo.mesh_count(), 0);

    // Massive scene exceeding MAX_EXACT_FRAMING_MESHES compacts deterministically
    // while keeping every mesh point inside the compacted point hull.
    let huge_count = MAX_EXACT_FRAMING_MESHES + 256;
    let huge_prims = (0..huge_count).map(|i| {
        let fx = (i % 128) as f32 * 2.0;
        let fy = ((i / 128) % 16) as f32 * 1.5;
        let fz = (i / 2048) as f32 * 3.0;
        ExtentPrim {
            global: GlobalTransform::from(Transform::from_xyz(fx, fy, fz)),
            local: Some(usd_bevy::UsdLocalExtent {
                min: [-0.25, -0.25, -0.25],
                max: [0.25, 0.25, 0.25],
            }),
            aabb: None,
            is_geometry: true,
            is_visible: true,
            framing_kind: GeometryFramingKind::AlwaysVisible,
        }
    });
    let (huge_extent, huge_geo) = recompute_scene_extent_and_geometry(huge_prims);
    assert_eq!(huge_extent.visible_geometry_count as usize, huge_count);
    assert_eq!(huge_geo.mesh_count() as usize, huge_count);
    assert!(!huge_geo.is_empty());
    assert!(
        huge_geo.points().len() < huge_count * 8,
        "huge scene must compact points below exact 8*N count"
    );
    let mut cmin = Vec3::splat(f32::INFINITY);
    let mut cmax = Vec3::splat(f32::NEG_INFINITY);
    for &p in huge_geo.points() {
        cmin = cmin.min(p);
        cmax = cmax.max(p);
    }
    assert!((cmin - huge_extent.visible_geometry_min).length() < 1.0e-3);
    assert!((cmax - huge_extent.visible_geometry_max).length() < 1.0e-3);
}

#[test]
fn classify_local_mesh_planarity_handles_indexed_non_indexed_non_planar_and_zero_area() {
    use bevy::asset::RenderAssetUsages;

    // Unindexed (Indices::None) planar quad facing +Z.
    let unindexed_pos_z = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [-1.0, -1.0, 2.0],
                [1.0, -1.0, 2.0],
                [1.0, 1.0, 2.0],
                [-1.0, -1.0, 2.0],
                [1.0, 1.0, 2.0],
                [-1.0, 1.0, 2.0],
            ],
        );
    match classify_local_mesh_planarity(&unindexed_pos_z) {
        LocalMeshPlanarity::SingleSidedPlane {
            origin,
            tangent_u,
            tangent_v,
        } => {
            assert!((origin - Vec3::new(0.0, 0.0, 2.0)).length() < 1.0e-4);
            assert!((tangent_u.cross(tangent_v) - Vec3::Z).length() < 1.0e-4);
        }
        other => panic!("expected SingleSidedPlane for unindexed +Z quad, got {other:?}"),
    }

    // Indices::U16 planar quad facing -X.
    let u16_neg_x = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [0.0, -1.0, -1.0],
                [0.0, 1.0, -1.0],
                [0.0, 1.0, 1.0],
                [0.0, -1.0, 1.0],
            ],
        )
        .with_inserted_indices(Indices::U16(vec![0, 2, 1, 0, 3, 2]));
    match classify_local_mesh_planarity(&u16_neg_x) {
        LocalMeshPlanarity::SingleSidedPlane {
            tangent_u,
            tangent_v,
            ..
        } => {
            assert!((tangent_u.cross(tangent_v) - Vec3::NEG_X).length() < 1.0e-4);
        }
        other => panic!("expected SingleSidedPlane for U16 -X quad, got {other:?}"),
    }

    // Indices::U32 planar quad facing +Y.
    let u32_pos_y = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [-2.0, 3.0, -2.0],
                [-2.0, 3.0, 2.0],
                [2.0, 3.0, 2.0],
                [2.0, 3.0, -2.0],
            ],
        )
        .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
    match classify_local_mesh_planarity(&u32_pos_y) {
        LocalMeshPlanarity::SingleSidedPlane {
            origin,
            tangent_u,
            tangent_v,
        } => {
            assert!((origin - Vec3::new(0.0, 3.0, 0.0)).length() < 1.0e-4);
            assert!((tangent_u.cross(tangent_v) - Vec3::Y).length() < 1.0e-4);
        }
        other => panic!("expected SingleSidedPlane for U32 +Y quad, got {other:?}"),
    }

    // Two parallel offset quads with identical +Z normals are NOT coplanar.
    let parallel_sheets = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 0.0, 1.0],
                [1.0, 0.0, 1.0],
                [1.0, 1.0, 1.0],
            ],
        );
    assert_eq!(
        classify_local_mesh_planarity(&parallel_sheets),
        LocalMeshPlanarity::NonPlanar
    );

    // Closed 3D cuboid is non-planar.
    assert_eq!(
        classify_local_mesh_planarity(&Mesh::from(Cuboid::new(1.0, 1.0, 1.0))),
        LocalMeshPlanarity::NonPlanar
    );

    // Non-TriangleList topology and missing positions default conservatively to NonPlanar.
    let line_list = Mesh::new(PrimitiveTopology::LineList, RenderAssetUsages::default())
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]);
    assert_eq!(
        classify_local_mesh_planarity(&line_list),
        LocalMeshPlanarity::NonPlanar
    );
    let no_positions = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default());
    assert_eq!(
        classify_local_mesh_planarity(&no_positions),
        LocalMeshPlanarity::NonPlanar
    );

    // Degenerate collinear triangle classifies as ZeroArea.
    let collinear = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
        );
    assert_eq!(
        classify_local_mesh_planarity(&collinear),
        LocalMeshPlanarity::ZeroArea
    );
}

#[test]
fn negative_scale_reflection_and_degenerate_transform_update_planar_normal_and_zero_area() {
    use bevy::asset::RenderAssetUsages;

    // Local YZ quad with front normal +X.
    let yz_pos_x = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [0.0, -1.0, -1.0],
                [0.0, 1.0, -1.0],
                [0.0, 1.0, 1.0],
                [0.0, -1.0, 1.0],
            ],
        )
        .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
    let LocalMeshPlanarity::SingleSidedPlane {
        origin,
        tangent_u,
        tangent_v,
    } = classify_local_mesh_planarity(&yz_pos_x)
    else {
        panic!("expected SingleSidedPlane");
    };
    let kind = GeometryFramingKind::SingleSidedPlanar {
        origin,
        tangent_u,
        tangent_v,
    };
    let make_prim = |scale: Vec3| ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(5.0, 2.0, -3.0).with_scale(scale)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [0.0, -1.0, -1.0],
            max: [0.0, 1.0, 1.0],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: kind,
    };

    // Reflection flipping in-plane Y axis (det < 0) reverses winding -> normal flips to -X.
    let (_, reflected_y) = recompute_scene_extent_and_geometry([make_prim(Vec3::new(1.0, -1.0, 1.0))]);
    assert_eq!(reflected_y.single_sided_planar().len(), 1);
    assert!(
        (reflected_y.single_sided_planar()[0].front_normal() - Vec3::NEG_X).length() < 1.0e-4,
        "Y-reflection must flip YZ quad normal to -X, got {:?}",
        reflected_y.single_sided_planar()[0].front_normal()
    );

    // Reflection flipping out-of-plane X axis (det < 0) preserves YZ vertices -> normal stays +X.
    let (_, reflected_x) = recompute_scene_extent_and_geometry([make_prim(Vec3::new(-1.0, 1.0, 1.0))]);
    assert_eq!(reflected_x.single_sided_planar().len(), 1);
    assert!(
        (reflected_x.single_sided_planar()[0].front_normal() - Vec3::X).length() < 1.0e-4,
        "X-reflection must keep YZ quad normal at +X, got {:?}",
        reflected_x.single_sided_planar()[0].front_normal()
    );

    // Zero normal-axis scale (singular matrix) still yields exact +X normal without inversion.
    let (_, zero_normal_scale) =
        recompute_scene_extent_and_geometry([make_prim(Vec3::new(0.0, 2.0, 3.0))]);
    assert_eq!(zero_normal_scale.single_sided_planar().len(), 1);
    assert!(
        (zero_normal_scale.single_sided_planar()[0].front_normal() - Vec3::X).length() < 1.0e-4
    );

    // Zero in-plane scale collapses area to 0 -> omitted from initial fit, preserved in points().
    let (_, collapsed) = recompute_scene_extent_and_geometry([make_prim(Vec3::new(1.0, 0.0, 1.0))]);
    assert!(collapsed.single_sided_planar().is_empty());
    assert!(collapsed.always_visible_points().is_empty());
    assert!(collapsed.has_initial_fit_exclusions());
    assert_eq!(collapsed.points().len(), 8);
}

#[test]
fn compute_extent_reacts_to_mesh_and_material_asset_changes_without_steady_state_churn() {
    use bevy::asset::RenderAssetUsages;

    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .init_resource::<crate::diagnostics::performance::RendererCounters>()
        .add_systems(Update, compute_extent);

    let planar_mesh = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default())
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [0.0, -1.0, -1.0],
                [0.0, 1.0, -1.0],
                [0.0, 1.0, 1.0],
                [0.0, -1.0, 1.0],
            ],
        )
        .with_inserted_indices(Indices::U16(vec![0, 2, 1, 0, 3, 2]));
    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(planar_mesh);
    let mat_handle = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });

    let entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Sheet"),
            Mesh3d(mesh_handle.clone()),
            MeshMaterial3d(mat_handle.clone()),
            GlobalTransform::IDENTITY,
            usd_bevy::UsdLocalExtent {
                min: [0.0, -1.0, -1.0],
                max: [0.0, 1.0, 1.0],
            },
            InheritedVisibility::VISIBLE,
        ))
        .id();

    // Tick 1 runs on Added<UsdPrimRef> and flushes AssetEvent::Added in PostUpdate;
    // Tick 2 drains that Added event.
    app.update();
    app.update();
    let calls_after_initial = app
        .world()
        .resource::<crate::diagnostics::performance::RendererCounters>()
        .grid_compute_extent_calls;
    {
        let geo = app.world().resource::<SceneFramingGeometry>();
        assert_eq!(geo.single_sided_planar().len(), 1);
        assert!(geo.always_visible_points().is_empty());
        assert_eq!(geo.points().len(), 8);
    }

    // Steady-state ticks must NOT recompute.
    app.update();
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .resource::<crate::diagnostics::performance::RendererCounters>()
            .grid_compute_extent_calls,
        calls_after_initial,
        "steady-state render ticks must not trigger compute_extent"
    );

    // Mutating StandardMaterial asset to double-sided flushes AssetEvent::Modified in PostUpdate,
    // triggering recompute on the next Update and promoting corners to always_visible.
    {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let mut mat = materials.get_mut(&mat_handle).expect("material asset");
        mat.double_sided = true;
        mat.cull_mode = None;
    }
    app.update();
    app.update();
    let calls_after_mat_edit = app
        .world()
        .resource::<crate::diagnostics::performance::RendererCounters>()
        .grid_compute_extent_calls;
    assert_eq!(calls_after_mat_edit, calls_after_initial + 1);
    {
        let geo = app.world().resource::<SceneFramingGeometry>();
        assert!(geo.single_sided_planar().is_empty());
        assert_eq!(geo.always_visible_points().len(), 8);
        assert!(!geo.has_initial_fit_exclusions());
    }

    // Steady-state ticks after material edit must NOT recompute.
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .resource::<crate::diagnostics::performance::RendererCounters>()
            .grid_compute_extent_calls,
        calls_after_mat_edit
    );

    // Revert material to single-sided AND replace Mesh asset with a 3D Cuboid -> NonPlanar.
    {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let mut mat = materials.get_mut(&mat_handle).expect("material asset");
        mat.double_sided = false;
        mat.cull_mode = Some(Face::Back);
    }
    {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let mut mesh = meshes.get_mut(&mesh_handle).expect("mesh asset");
        *mesh = Mesh::from(Cuboid::new(1.0, 1.0, 1.0));
    }
    app.update();
    app.update();
    let calls_after_mesh_edit = app
        .world()
        .resource::<crate::diagnostics::performance::RendererCounters>()
        .grid_compute_extent_calls;
    assert_eq!(calls_after_mesh_edit, calls_after_mat_edit + 1);
    {
        let geo = app.world().resource::<SceneFramingGeometry>();
        assert!(geo.single_sided_planar().is_empty());
        assert_eq!(geo.always_visible_points().len(), 8);
    }

    // Steady-state ticks after mesh edit must NOT recompute.
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .resource::<crate::diagnostics::performance::RendererCounters>()
            .grid_compute_extent_calls,
        calls_after_mesh_edit
    );

    // Removing MeshMaterial3d triggers recompute cleanly, followed by steady-state silence.
    app.world_mut()
        .entity_mut(entity)
        .remove::<MeshMaterial3d<StandardMaterial>>();
    app.update();
    let calls_after_remove = app
        .world()
        .resource::<crate::diagnostics::performance::RendererCounters>()
        .grid_compute_extent_calls;
    assert_eq!(calls_after_remove, calls_after_mesh_edit + 1);
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .resource::<crate::diagnostics::performance::RendererCounters>()
            .grid_compute_extent_calls,
        calls_after_remove
    );
}

#[test]
fn single_sided_planar_overflow_beyond_max_exact_promotes_into_always_visible_points() {
    let overflow_count = 32usize;
    let total = MAX_EXACT_FRAMING_MESHES + overflow_count;
    let prims = (0..total).map(|i| ExtentPrim {
        global: GlobalTransform::from(Transform::from_xyz(i as f32 * 0.5, 0.0, 0.0)),
        local: Some(usd_bevy::UsdLocalExtent {
            min: [0.0, -0.25, -0.25],
            max: [0.0, 0.25, 0.25],
        }),
        aabb: None,
        is_geometry: true,
        is_visible: true,
        framing_kind: GeometryFramingKind::SingleSidedPlanar {
            origin: Vec3::ZERO,
            tangent_u: Vec3::Z,
            tangent_v: Vec3::Y,
        },
    });
    let (extent, geo) = recompute_scene_extent_and_geometry(prims);
    assert_eq!(extent.visible_geometry_count as usize, total);
    assert_eq!(geo.single_sided_planar().len(), MAX_EXACT_FRAMING_MESHES);
    assert_eq!(geo.always_visible_points().len(), overflow_count * 8);
    assert!(geo.has_initial_fit_exclusions());
}
