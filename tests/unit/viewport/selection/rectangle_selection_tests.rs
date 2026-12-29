use super::*;

#[test]
fn rectangle_operations_preserve_existing_selection_on_overflow() {
    let prior: Vec<_> = (0..MAX_SELECTION_TARGETS)
        .map(|index| SceneAnchor::active_session(format!("/item{index}")))
        .collect();
    let next = SceneAnchor::active_session("/new");
    assert!(matches!(
        checked_targets(vec![next.clone()], SelectionOperation::Add, &prior),
        Err(RectangleError::Capacity)
    ));
    assert!(
        checked_targets(vec![prior[0].clone()], SelectionOperation::Add, &prior)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        checked_targets(
            vec![prior[0].clone(), next.clone()],
            SelectionOperation::Remove,
            &prior
        )
        .unwrap(),
        vec![prior[0].clone()]
    );
    assert_eq!(
        checked_targets(vec![next.clone()], SelectionOperation::Replace, &prior).unwrap(),
        vec![next]
    );
    assert!(
        checked_targets(vec![], SelectionOperation::Replace, &prior)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn invalid_late_index_is_rejected_before_geometric_early_exit() {
    use bevy::asset::RenderAssetUsages;
    use bevy::mesh::Indices;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.5], [0.2, 0.0, 0.5], [0.0, 0.2, 0.5]],
    );
    mesh.insert_indices(Indices::U32(vec![0, 1, 2, 0, 1, 99]));
    let mut vertices = 20;
    let mut indices = 20;
    assert!(matches!(
        source_bounds(&mesh, &mut vertices, &mut indices),
        Err(RectangleError::Geometry(GeometryError::InvalidGeometry))
    ));
}

#[test]
fn crossing_terminates_after_first_qualified_triangle() {
    use bevy::asset::RenderAssetUsages;
    use bevy::math::DVec2;
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [-0.1, -0.1, 0.5],
            [0.1, -0.1, 0.5],
            [0.0, 0.1, 0.5],
            [0.8, 0.8, 0.5],
            [0.9, 0.8, 0.5],
            [0.8, 0.9, 0.5],
        ],
    );
    let mut vertices = 20;
    let mut indices = 20;
    source_bounds(&mesh, &mut vertices, &mut indices).unwrap();
    let rect = SelectionRectangle::from_content_pixels(
        DVec2::new(60.0, 40.0),
        DVec2::new(40.0, 60.0),
        DVec2::splat(100.0),
    )
    .unwrap();
    let mut query = GeometryQuery::new(rect, DMat4::IDENTITY, 1).unwrap();
    let mut coverage = OccurrenceCoverage::default();
    mesh_relations(
        &mesh,
        Part {
            transform: DMat4::IDENTITY,
            planes: &[],
            coverage: &mut coverage,
        },
        &mut query,
    )
    .unwrap();
    assert!(coverage.qualifies(super::super::rectangle_geometry::Direction::Crossing));
}

fn evaluate_unsupported_layout(
    crossing: bool,
    same_anchor: bool,
    offset: f32,
) -> Result<Vec<SceneAnchor>, RectangleError> {
    use bevy::asset::RenderAssetUsages;
    use bevy::math::DVec2;

    let mesh = |topology, offset: f32| {
        let mut mesh = Mesh::new(topology, RenderAssetUsages::MAIN_WORLD);
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [offset - 0.1, -0.1, 0.5],
                [offset + 0.1, -0.1, 0.5],
                [offset, 0.1, 0.5],
            ],
        );
        mesh
    };
    let supported = mesh(PrimitiveTopology::TriangleList, 0.0);
    let unsupported = mesh(PrimitiveTopology::TriangleStrip, offset);
    let selected = SceneAnchor::active_session("/Selected");
    let other = if same_anchor {
        selected.clone()
    } else {
        SceneAnchor::active_session("/Other")
    };
    let (start, end) = if crossing {
        (DVec2::new(60.0, 40.0), DVec2::new(40.0, 60.0))
    } else {
        (DVec2::new(40.0, 40.0), DVec2::new(60.0, 60.0))
    };
    let rect = SelectionRectangle::from_content_pixels(start, end, DVec2::splat(100.0))?;
    let mut query = GeometryQuery::new(rect, DMat4::IDENTITY, 8)?;
    let mut work = CoverageWork::default();
    for (anchor, mesh) in [(&selected, &supported), (&other, &unsupported)] {
        let bounds = source_bounds(
            mesh,
            &mut work.remaining_vertices,
            &mut work.remaining_indices,
        )?;
        work.part(
            anchor,
            DMat4::IDENTITY,
            bounds,
            &[],
            &query,
            GeometrySource::Mesh(mesh),
        )?;
    }
    work.evaluate(&mut query)
}

#[test]
fn disjoint_unsupported_layout_does_not_veto_other_occurrences() {
    let expected = vec![SceneAnchor::active_session("/Selected")];
    assert_eq!(
        evaluate_unsupported_layout(true, false, 0.8).unwrap(),
        expected
    );
    assert_eq!(
        evaluate_unsupported_layout(false, false, 0.8).unwrap(),
        expected
    );
    assert_eq!(
        evaluate_unsupported_layout(true, true, 0.8).unwrap(),
        expected
    );
}

#[test]
fn contributing_unsupported_layout_is_rejected_before_geometric_early_exit() {
    assert!(matches!(
        evaluate_unsupported_layout(true, true, 0.0),
        Err(RectangleError::UnsupportedMesh)
    ));
    assert!(matches!(
        evaluate_unsupported_layout(false, true, 0.8),
        Err(RectangleError::UnsupportedMesh)
    ));
}

fn setup_canonical_selection_app(stage: openusd::usd::Stage) -> anyhow::Result<App> {
    let live = usd_bevy::LiveStage::new(stage);
    let candidate =
        crate::cache::scene::hierarchy::build_logical_hierarchy_from_stage(&live.stage, None)?;
    let mut index = SceneAnchorIndex::default();
    let _projection = index.install_canonical_logical_hierarchy(candidate, 1, &live, None);

    let mut app = App::new();
    app.init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<Image>>()
        .insert_resource(usd_bevy::SchemaRegistry::builtin())
        .insert_resource(usd_bevy::DisplayPurposes::default())
        .insert_resource(usd_bevy::StageTime::default())
        .insert_resource(SelectedTargets::default())
        .insert_resource(index)
        .insert_non_send(live)
        .add_plugins(crate::viewport::rendering::residency::ResidencyPlugin);

    let mut ready = false;
    for _ in 0..4096 {
        app.update();
        let world = app.world();
        let authority = world.resource::<ResidencyAuthority>();
        let live = world.non_send::<usd_bevy::LiveStage>();
        let index = world.resource::<SceneAnchorIndex>();
        if authority.canonical_spatial_stamp(live, index).is_some() {
            ready = true;
            break;
        }
    }
    anyhow::ensure!(ready, "canonical spatial population did not settle");
    Ok(app)
}

fn canonical_scene_world_bounds(app: &App) -> (DVec3, DVec3) {
    let world = app.world();
    let authority = world.resource::<ResidencyAuthority>();
    let live = world.non_send::<usd_bevy::LiveStage>();
    let index = world.resource::<SceneAnchorIndex>();
    let stamp = authority
        .canonical_spatial_stamp(live, index)
        .expect("canonical stamp ready");
    let huge = [
        DVec4::new(1.0, 0.0, 0.0, 1.0e12),
        DVec4::new(-1.0, 0.0, 0.0, 1.0e12),
        DVec4::new(0.0, 1.0, 0.0, 1.0e12),
        DVec4::new(0.0, -1.0, 0.0, 1.0e12),
        DVec4::new(0.0, 0.0, 1.0, 1.0e12),
        DVec4::new(0.0, 0.0, -1.0, 1.0e12),
    ];
    let (members, _unresolved) = authority
        .canonical_rectangle_candidates(stamp, huge, MAX_PARTS)
        .expect("all canonical members");
    let mut lo = DVec3::splat(f64::INFINITY);
    let mut hi = DVec3::splat(f64::NEG_INFINITY);
    for member in members {
        for part in &member.parts {
            if let Some(bounds) = part.bounds {
                lo = lo.min(DVec3::from_array(bounds.min));
                hi = hi.max(DVec3::from_array(bounds.max));
            }
        }
    }
    (lo, hi)
}

fn framed_camera_for_bounds(
    bounds_min: DVec3,
    bounds_max: DVec3,
    orthographic: bool,
) -> (Camera, GlobalTransform) {
    use bevy::camera::{RenderTargetInfo, ScalingMode};

    let center = ((bounds_min + bounds_max) * 0.5).as_vec3();
    let extents = (bounds_max - bounds_min).as_vec3();
    let radius = (extents.length() * 0.5).max(0.5);
    let distance = radius * 4.0 + 2.0;
    let transform = Transform::from_translation(center + Vec3::new(0.0, 0.0, distance))
        .looking_at(center, Vec3::Y);
    let mut projection = if orthographic {
        let mut ortho = OrthographicProjection::default_3d();
        ortho.scaling_mode = ScalingMode::FixedVertical {
            viewport_height: radius * 3.0,
        };
        ortho.near = 0.01;
        ortho.far = distance * 4.0 + radius * 4.0;
        Projection::Orthographic(ortho)
    } else {
        let mut persp = PerspectiveProjection::default();
        persp.near = (distance * 0.01).clamp(0.01, 1.0);
        persp.far = distance * 4.0 + radius * 4.0;
        Projection::Perspective(persp)
    };
    projection.update(800.0, 600.0);
    let mut camera = Camera::default();
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    (camera, GlobalTransform::from(transform))
}

fn run_canonical_select(
    app: &mut App,
    camera: &Camera,
    camera_transform: &GlobalTransform,
    start: [f32; 2],
    end: [f32; 2],
    operation: SelectionOperation,
) -> Result<Vec<SceneAnchor>, RectangleError> {
    use bevy::ecs::system::SystemState;

    let camera_entity = app
        .world_mut()
        .spawn((Camera3d::default(), camera.clone(), *camera_transform))
        .id();
    let intent = RectangleSelectionIntent {
        start,
        end,
        viewport_size: [800.0, 600.0],
        operation,
        visible_only: false,
    };
    let mut state = SystemState::<RectangleSources>::new(app.world_mut());
    let result = {
        let world = app.world();
        let sources = state.get(world).expect("rectangle sources");
        let index = world.resource::<SceneAnchorIndex>();
        let selection = world.resource::<SelectedTargets>();
        sources.select(
            FrameRoute::Canonical,
            camera_entity,
            camera,
            camera_transform,
            intent,
            index,
            selection,
            None,
            None,
        )
    };
    app.world_mut().despawn(camera_entity);
    result
}

#[test]
fn canonical_marquee_selects_near_origin_and_large_offset_meshes_across_projections()
-> anyhow::Result<()> {
    let stage = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
(
    upAxis = "Y"
    metersPerUnit = 1
)
def Xform "World" {
    def Mesh "UnitNearOrigin" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(0.0, 0.0, 0.0), (0.4, 0.0, 0.0), (0.0, 0.4, 0.0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
    }
    def Xform "MillimeterRoot" {
        double3 xformOp:scale = (0.001, 0.001, 0.001)
        uniform token[] xformOpOrder = ["xformOp:scale"]
        def Mesh "FarOffOrigin" {
            double3 xformOp:translate = (495300.0, 0.0, 10000.0)
            uniform token[] xformOpOrder = ["xformOp:translate"]
            uniform token subdivisionScheme = "none"
            point3f[] points = [(0.0, 0.0, 0.0), (2000.0, 0.0, 0.0), (0.0, 2000.0, 0.0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    )
    .open_stage()?;
    let mut app = setup_canonical_selection_app(stage)?;

    for orthographic in [false, true] {
        // Near-origin small mesh (magnitude < 1.0 on every axis)
        let (cam, tr) = framed_camera_for_bounds(
            DVec3::new(0.0, 0.0, -0.1),
            DVec3::new(0.4, 0.4, 0.1),
            orthographic,
        );
        let window_hits = run_canonical_select(
            &mut app,
            &cam,
            &tr,
            [10.0, 10.0],
            [790.0, 590.0],
            SelectionOperation::Replace,
        )
        .unwrap_or_else(|err| panic!("near-origin Window (ortho={orthographic}) failed: {err}"));
        assert_eq!(
            window_hits,
            vec![SceneAnchor::active_session("/World/UnitNearOrigin")],
            "near-origin Window (ortho={orthographic})"
        );
        let crossing_hits = run_canonical_select(
            &mut app,
            &cam,
            &tr,
            [790.0, 10.0],
            [10.0, 590.0],
            SelectionOperation::Replace,
        )
        .unwrap_or_else(|err| panic!("near-origin Crossing (ortho={orthographic}) failed: {err}"));
        assert_eq!(
            crossing_hits,
            vec![SceneAnchor::active_session("/World/UnitNearOrigin")],
            "near-origin Crossing (ortho={orthographic})"
        );

        // Large off-origin millimeter-scaled mesh (~495 m offset)
        let (far_cam, far_tr) = framed_camera_for_bounds(
            DVec3::new(495.3, 0.0, 10.0),
            DVec3::new(497.3, 2.0, 10.0),
            orthographic,
        );
        let far_window = run_canonical_select(
            &mut app,
            &far_cam,
            &far_tr,
            [10.0, 10.0],
            [790.0, 590.0],
            SelectionOperation::Replace,
        )
        .unwrap_or_else(|err| panic!("large-offset Window (ortho={orthographic}) failed: {err}"));
        assert_eq!(
            far_window,
            vec![SceneAnchor::active_session(
                "/World/MillimeterRoot/FarOffOrigin"
            )],
            "large-offset Window (ortho={orthographic})"
        );

        // Empty-space rectangle returns empty selection
        let empty = run_canonical_select(
            &mut app,
            &cam,
            &tr,
            [5.0, 5.0],
            [20.0, 20.0],
            SelectionOperation::Replace,
        )
        .unwrap_or_else(|err| panic!("empty-space (ortho={orthographic}) failed: {err}"));
        assert!(empty.is_empty(), "empty space should clear selection");
    }
    Ok(())
}

fn testspaces_fixture_path(relative_path: &str) -> Option<std::path::PathBuf> {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|workspace| workspace.join("TestSpaces").join(relative_path))
}

fn assert_fixture_stage_canonical_selection(
    label: &str,
    relative_fixture_path: &str,
    focus_bounds: Option<(DVec3, DVec3)>,
) -> anyhow::Result<()> {
    let Some(path) = testspaces_fixture_path(relative_fixture_path) else {
        return Ok(());
    };
    if !path.is_file() {
        return Ok(());
    }
    let stage = usd_bevy::LiveStage::open_authoritative(&path)?;
    let mut app = setup_canonical_selection_app(stage)?;
    {
        let world = app.world();
        let authority = world.resource::<ResidencyAuthority>();
        let index = world.resource::<SceneAnchorIndex>();
        assert!(
            !authority.canonical_requires_resident_route(index, MAX_PARTS),
            "{label} should qualify on the canonical route without resident fallback"
        );
    }

    let (lo, hi) = focus_bounds.unwrap_or_else(|| canonical_scene_world_bounds(&app));
    for orthographic in [false, true] {
        let (cam, tr) = framed_camera_for_bounds(lo, hi, orthographic);
        let window = run_canonical_select(
            &mut app,
            &cam,
            &tr,
            [10.0, 10.0],
            [790.0, 590.0],
            SelectionOperation::Replace,
        );
        let crossing = run_canonical_select(
            &mut app,
            &cam,
            &tr,
            [790.0, 10.0],
            [10.0, 590.0],
            SelectionOperation::Replace,
        );
        assert!(
            !window
                .unwrap_or_else(|e| panic!("{label} Window (ortho={orthographic}) failed: {e}"))
                .is_empty(),
            "{label} Window (ortho={orthographic}) should select geometry"
        );
        assert!(
            !crossing
                .unwrap_or_else(|e| panic!("{label} Crossing (ortho={orthographic}) failed: {e}"))
                .is_empty(),
            "{label} Crossing (ortho={orthographic}) should select geometry"
        );
    }
    Ok(())
}

#[test]
fn canonical_marquee_qualifies_project_fixture() -> anyhow::Result<()> {
    assert_fixture_stage_canonical_selection("Projet1.usda", "A/P1/scenes/Projet1.usda", None)
}

#[test]
fn canonical_marquee_qualifies_archive_fixture() -> anyhow::Result<()> {
    // Focus on the near-zero-Y structural stiffener cluster at (~-260, 0, 415) m
    // to exercise both large X/Z offsets and |Y| < 1.0 envelopes quickly.
    assert_fixture_stage_canonical_selection(
        "NORIA_900.usdz",
        "TestUSDs/NORIA_900.usdz",
        Some((
            DVec3::new(-260.5, -0.8, 412.0),
            DVec3::new(-259.8, 0.3, 417.8),
        )),
    )
}

#[test]
fn canonical_marquee_distinguishes_window_crossing_and_preserves_fail_closed_guards()
-> anyhow::Result<()> {
    // Two triangles in Z=0 plane: /World/Left sits in x=[-0.4, -0.1],
    // /World/Span crosses x=[-0.2, 0.9]. A box over x=[-0.5, 0.1] encloses
    // /World/Left completely while intersecting /World/Span partially.
    let stage = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
(
    upAxis = "Y"
    metersPerUnit = 1
)
def Xform "World" {
    def Mesh "Left" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(-0.4, -0.1, 0.0), (-0.1, -0.1, 0.0), (-0.25, 0.1, 0.0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
    }
    def Mesh "Span" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(-0.2, -0.1, 0.0), (0.9, -0.1, 0.0), (0.35, 0.1, 0.0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
    }
}
"#,
    )
    .open_stage()?;
    let mut app = setup_canonical_selection_app(stage)?;
    let (cam, tr) = framed_camera_for_bounds(
        DVec3::new(-1.0, -0.5, -0.1),
        DVec3::new(1.0, 0.5, 0.1),
        true,
    );

    // Left-to-right Window over the left half: strictly enclosed /World/Left only.
    let window_hits = run_canonical_select(
        &mut app,
        &cam,
        &tr,
        [200.0, 100.0],
        [410.0, 500.0],
        SelectionOperation::Replace,
    )
    .expect("partial window succeeds");
    assert_eq!(
        window_hits,
        vec![SceneAnchor::active_session("/World/Left")],
        "Window mode must select only strictly enclosed occurrences"
    );

    // Right-to-left Crossing over the same region: selects both /World/Left and /World/Span.
    let crossing_hits = run_canonical_select(
        &mut app,
        &cam,
        &tr,
        [410.0, 100.0],
        [200.0, 500.0],
        SelectionOperation::Replace,
    )
    .expect("partial crossing succeeds");
    assert_eq!(
        crossing_hits,
        vec![
            SceneAnchor::active_session("/World/Left"),
            SceneAnchor::active_session("/World/Span"),
        ],
        "Crossing mode must select intersecting occurrences too"
    );

    // Fail-closed: unsupported clipping rejects immediately without mutating selection.
    {
        use bevy::ecs::system::SystemState;
        let camera_entity = app
            .world_mut()
            .spawn((Camera3d::default(), cam.clone(), tr))
            .id();
        let intent = RectangleSelectionIntent {
            start: [10.0, 10.0],
            end: [790.0, 590.0],
            viewport_size: [800.0, 600.0],
            operation: SelectionOperation::Replace,
            visible_only: false,
        };
        let mut unsupported_clip = SectionClipProjectionState::default();
        unsupported_clip.crop_unsupported_count = 1;
        let mut state = SystemState::<RectangleSources>::new(app.world_mut());
        let world = app.world();
        let sources = state.get(world).expect("sources");
        let index = world.resource::<SceneAnchorIndex>();
        let selection = world.resource::<SelectedTargets>();
        let clipped = sources.select(
            FrameRoute::Canonical,
            camera_entity,
            &cam,
            &tr,
            intent,
            index,
            selection,
            Some(&unsupported_clip),
            None,
        );
        assert!(
            matches!(clipped, Err(RectangleError::UnsupportedClipping)),
            "unsupported clipping must fail closed"
        );
        app.world_mut().despawn(camera_entity);
    }

    // Fail-closed: malformed topology leaves the occurrence unresolved and rejects canonical select.
    let malformed = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
def Xform "World" {
    def Mesh "Broken" {
        uniform token subdivisionScheme = "none"
        point3f[] points = [(0.0, 0.0, 0.0), (0.5, 0.0, 0.0), (0.0, 0.5, 0.0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 99]
    }
}
"#,
    )
    .open_stage()?;
    let mut malformed_app = setup_canonical_selection_app(malformed)?;
    let malformed_result = run_canonical_select(
        &mut malformed_app,
        &cam,
        &tr,
        [10.0, 10.0],
        [790.0, 590.0],
        SelectionOperation::Replace,
    );
    assert!(
        matches!(malformed_result, Err(RectangleError::IncompleteSource)),
        "malformed topology must remain fail-closed with IncompleteSource"
    );

    // Unified world-bounds helper: CanonicalEnvelope strictly encloses NarrowPhase across scales.
    for (bounds, matrix) in [
        ((DVec3::ZERO, DVec3::ZERO), DMat4::IDENTITY),
        (
            (DVec3::splat(0.05), DVec3::splat(0.25)),
            DMat4::from_scale_rotation_translation(
                DVec3::splat(0.001),
                bevy::math::DQuat::from_rotation_x(-std::f64::consts::FRAC_PI_2),
                DVec3::new(495.3, 0.098, 417.5),
            ),
        ),
    ] {
        let (env_min, env_max) =
            conservative_world_bounds(bounds, matrix, WorldBoundsMargin::CanonicalEnvelope)
                .expect("finite canonical envelope");
        let (narrow_min, narrow_max) =
            conservative_world_bounds(bounds, matrix, WorldBoundsMargin::NarrowPhase)
                .expect("finite narrow bounds");
        assert!(
            narrow_min.cmpge(env_min).all() && narrow_max.cmple(env_max).all(),
            "CanonicalEnvelope must strictly enclose NarrowPhase: narrow=({narrow_min:?},{narrow_max:?}) env=({env_min:?},{env_max:?})"
        );
    }
    Ok(())
}
