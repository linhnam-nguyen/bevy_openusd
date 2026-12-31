use bevy::prelude::*;

use super::{PrimRoute, RouteCtx, UsdDisplayName, VisibilityRoute};

#[test]
fn affine_projection_preserves_shear_far_from_origin() {
    use crate::route::xform::propagation::propagate_usd_affine_transforms_system;
    use bevy::camera::visibility::{VisibilitySystems, update_frusta};
    use bevy::camera::{CameraProjectionPlugin, primitives::Frustum};
    use bevy::ecs::schedule::{InternedSystemSet, NodeId};
    use bevy::transform::{TransformPlugin, TransformSystems};

    for translation in [0, 100_000, -100_000, 1_000_000] {
        let source = format!(
            r#"#usda 1.0
def Xform "Shear" {{
    matrix4d xformOp:transform = ((1, 0, 0, 0), (0.5, 1, 0, 0), (0, 0, 1, 0), ({translation}, 0, 0, 1))
    uniform token[] xformOpOrder = ["xformOp:transform"]
}}
def Xform "PureTrs" {{
    double3 xformOp:translate = ({translation}, 0, 0)
    float xformOp:rotateZ = 37
    float3 xformOp:scale = (2, 3, 4)
    uniform token[] xformOpOrder = ["xformOp:translate", "xformOp:rotateZ", "xformOp:scale"]
}}
"#
        );
        let stage = crate::UsdSnippet::new(&source).open_stage().unwrap();
        let shear_path = openusd::sdf::path("/Shear").unwrap();
        let pure_trs_path = openusd::sdf::path("/PureTrs").unwrap();
        let shear = crate::read::xform::read_local_xform_at(&stage, &shear_path, None)
            .unwrap()
            .unwrap();
        assert!(
            shear.residual_affine.is_some() || shear.full_local_affine.is_some(),
            "shear was discarded at translation {translation}"
        );
        let pure_trs = crate::read::xform::read_local_xform_at(&stage, &pure_trs_path, None)
            .unwrap()
            .unwrap();
        assert!(
            pure_trs.residual_affine.is_none() && pure_trs.full_local_affine.is_none(),
            "pure TRS took the affine override path at translation {translation}"
        );

        let mut app = App::new();
        app.add_plugins((crate::UsdPlugin, TransformPlugin, CameraProjectionPlugin))
            .add_plugins(crate::LiveStagePlugin)
            .init_resource::<Assets<bevy::mesh::Mesh>>()
            .init_resource::<Assets<StandardMaterial>>();
        app.world_mut()
            .insert_non_send(crate::LiveStage::new(stage));
        let graph = app
            .get_schedule(PostUpdate)
            .expect("PostUpdate schedule")
            .graph();
        let system_node = |system_type| {
            let (key, _, _) = graph
                .systems
                .iter()
                .find(|(_, system, _)| system.system_type() == system_type)
                .expect("registered system");
            NodeId::System(key)
        };
        let set_node = |set: InternedSystemSet| {
            let key = graph
                .system_sets
                .get_key(set)
                .expect("registered system set");
            NodeId::Set(key)
        };
        let affine_node = system_node(propagate_usd_affine_transforms_system.system_type_id());
        let frusta_node = system_node(update_frusta.system_type_id());
        let update_frusta_set = set_node(VisibilitySystems::UpdateFrusta.intern());
        let transform_set = set_node(TransformSystems::Propagate.intern());
        let dependencies = graph.dependency().graph();
        assert!(dependencies.contains_edge(transform_set, affine_node));
        assert!(
            graph
                .hierarchy()
                .graph()
                .contains_edge(update_frusta_set, frusta_node)
        );
        assert!(
            dependencies.contains_edge(affine_node, update_frusta_set),
            "USD affine propagation must precede Bevy's camera frustum update"
        );
        assert!(
            dependencies.contains_edge(
                affine_node,
                set_node(VisibilitySystems::CalculateBounds.intern()),
            ),
            "USD affine propagation must precede dynamic skinned bounds"
        );
        app.update();

        let world = app.world_mut();
        let (shear_entity, shear_global) = world
            .query::<(Entity, &crate::UsdPrimRef, &GlobalTransform)>()
            .iter(world)
            .find_map(|(entity, prim, global)| (prim.path == "/Shear").then_some((entity, global)))
            .expect("sheared prim projected");
        let projected_basis = shear_global.affine().transform_vector3(Vec3::Y);
        assert!(
            projected_basis.abs_diff_eq(Vec3::new(0.5, 1.0, 0.0), 1e-5),
            "Y basis changed at translation {translation}: {projected_basis:?}"
        );
        assert_eq!(shear_global.translation(), Vec3::X * translation as f32);

        // A view offset along the sheared axis must see its corrected transform on its first frame.
        let projection = bevy::camera::Projection::Perspective(Default::default());
        let view = world
            .spawn((
                ChildOf(shear_entity),
                Transform::from_xyz(0.0, 4.0, 0.0),
                projection.clone(),
                Frustum::default(),
            ))
            .id();
        app.update();
        let world = app.world();
        let view_global = world.get::<GlobalTransform>(view).unwrap();
        let expected_translation = Vec3::new(translation as f32 + 2.0, 4.0, 0.0);
        assert!(
            view_global
                .translation()
                .abs_diff_eq(expected_translation, 1e-5),
            "view translation at {translation}: {:?}, expected {expected_translation:?}",
            view_global.translation()
        );
        let frustum = world.get::<Frustum>(view).unwrap();
        assert_eq!(frustum.0, projection.compute_frustum(view_global).0);
    }
}

#[test]
fn hierarchy_metadata_composed_reference_descendant_uses_composed_path() -> anyhow::Result<()> {
    let fixture = tempfile::tempdir()?;
    let child_path = fixture.path().join("child.usda");
    let parent_path = fixture.path().join("parent.usda");
    let child_path_str = child_path.to_string_lossy().into_owned();
    let parent_path_str = parent_path.to_string_lossy().into_owned();

    let child = openusd::usd::Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("c6-composed-child.usda")?;
    child
        .define_prim("/SceneRoot/Member_Kitchen")?
        .set_type_name("Xform")?
        .set_metadata(
            "ui:displayName",
            openusd::vt::Value::String("Kitchen_set".to_owned()),
        )?;
    // The fixture publishes new files before opening either layer for composition.
    std::fs::write(&child_path, child.root_layer().export_to_string()?)?;

    let parent = openusd::usd::Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("c6-composed-parent.usda")?;
    parent
        .define_prim("/SceneRoot")?
        .set_type_name("Xform")?
        .set_metadata(
            "ui:displayName",
            openusd::vt::Value::String("Pro3".to_owned()),
        )?;
    parent
        .define_prim("/SceneRoot/Member_Sc1")?
        .set_type_name("Xform")?
        .set_metadata(
            "references",
            openusd::vt::Value::ReferenceListOp(openusd::sdf::ReferenceListOp::prepended([
                openusd::sdf::Reference {
                    asset_path: child_path_str,
                    prim_path: openusd::sdf::path("/SceneRoot")?,
                    ..Default::default()
                },
            ])),
        )?;
    std::fs::write(&parent_path, parent.root_layer().export_to_string()?)?;

    let stage = openusd::usd::Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&parent_path_str)?;
    let composed_path = openusd::sdf::path("/SceneRoot/Member_Sc1/Member_Kitchen")?;
    assert!(stage.prim(composed_path.clone())?.is_defined()?);

    let mut world = World::new();
    super::prepare_hierarchy_metadata(&stage, &mut world);
    let index = world.resource::<super::hierarchy::HierarchyMetadataIndex>();
    assert_eq!(
        index.display_name(composed_path.as_str()),
        Some("Kitchen_set")
    );

    let ctx = RouteCtx::new(&stage, &composed_path);
    let entity = world.spawn_empty().id();
    VisibilityRoute.project(&ctx, &mut world, entity);
    assert_eq!(
        world.get::<UsdDisplayName>(entity),
        Some(&UsdDisplayName("Kitchen_set".to_owned()))
    );
    assert_eq!(ctx.prim_str(), "/SceneRoot/Member_Sc1/Member_Kitchen");

    Ok(())
}

#[test]
fn projects_three_prim_hierarchy() {
    let stage = usd_support::open_fixture_stage("hierarchy.usda");
    assert_eq!(
        stage.stage_metadata("defaultPrim").unwrap(),
        Some(openusd::vt::Value::Token("World".into()))
    );
    assert!(!stage.layer_stack().is_empty());

    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    let world = app.world_mut();
    let mut by_path = std::collections::HashMap::new();
    for (entity, prim) in world.query::<(Entity, &crate::UsdPrimRef)>().iter(world) {
        if prim.path != "/" {
            by_path.insert(prim.path.clone(), entity);
        }
    }
    assert!(by_path.contains_key("/World"));
    assert!(by_path.contains_key("/World/ChildA"));
    assert!(by_path.contains_key("/World/ChildB"));
    assert_eq!(by_path.len(), 3);

    let world_children = app
        .world()
        .get::<Children>(by_path["/World"])
        .map(|c| c.len())
        .unwrap_or(0);
    assert_eq!(world_children, 2);
    assert_eq!(by_path["/World/ChildA"] != by_path["/World/ChildB"], true);

    // U40 + U41: Verify non-TRS residual affine (shear) and !resetXformStack! propagation.
    let xform_usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
)

def Xform "World" {
    double3 xformOp:translate = (10, 20, 30)
    uniform token[] xformOpOrder = ["xformOp:translate"]

    def Xform "ResetChild" {
        double3 xformOp:translate = (1, 2, 3)
        uniform token[] xformOpOrder = ["!resetXformStack!", "xformOp:translate"]
    }

    def Xform "ShearedChild" {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0.5, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }
}
"#;
    let xform_stage = crate::UsdSnippet::new(xform_usda).open_stage().unwrap();
    let mut xform_app = App::new();
    xform_app
        .add_plugins((crate::UsdPlugin, bevy::transform::TransformPlugin))
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    xform_app
        .world_mut()
        .insert_non_send(crate::LiveStage::new(xform_stage));
    xform_app.update();

    let xw = xform_app.world_mut();
    let mut globals = std::collections::HashMap::new();
    let mut has_residual = false;
    let mut has_reset = false;
    for (prim, gt, res, rst) in xw
        .query::<(
            &crate::UsdPrimRef,
            &GlobalTransform,
            Option<&crate::route::xform::UsdResidualAffine>,
            Option<&crate::route::xform::UsdResetXformStack>,
        )>()
        .iter(xw)
    {
        globals.insert(prim.path.clone(), *gt);
        if prim.path == "/World/ShearedChild" && res.is_some() {
            has_residual = true;
        }
        if prim.path == "/World/ResetChild" && rst.is_some() {
            has_reset = true;
        }
    }
    assert!(has_residual, "ShearedChild carries UsdResidualAffine (U40)");
    assert!(has_reset, "ResetChild carries UsdResetXformStack (U41)");
    assert_eq!(
        globals["/World/ResetChild"].translation(),
        Vec3::new(1.0, 2.0, 3.0),
        "ResetChild ignores parent translation of (10, 20, 30)"
    );
    let sheared_point = globals["/World/ShearedChild"].transform_point(Vec3::new(0.0, 2.0, 0.0));
    assert!(
        (sheared_point - Vec3::new(11.0, 22.0, 30.0)).length() < 1e-3,
        "ShearedChild preserves Y-to-X 0.5 shear in GlobalTransform: got {sheared_point:?}"
    );

    // F-C03-I1-04: Verify read_int checked i64-to-i32 boundary and overflow rejection.
    let int_stage = crate::UsdSnippet::new(
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    int scalar_int = 42
    int64 scalar_i64 = 42
    int64 min_i32 = -2147483648
    int64 max_i32 = 2147483647
    int64 underflow_i64 = -2147483649
    int64 overflow_i64 = 2147483648
}
"#,
    )
    .open_stage()
    .unwrap();
    let world_path = openusd::sdf::path("/World").unwrap();
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "scalar_int").unwrap(),
        Some(42)
    );
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "scalar_i64").unwrap(),
        Some(42)
    );
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "min_i32").unwrap(),
        Some(i32::MIN)
    );
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "max_i32").unwrap(),
        Some(i32::MAX)
    );
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "unauthored_int").unwrap(),
        None
    );
    assert!(
        crate::read::util::read_int(&int_stage, &world_path, "underflow_i64").is_err(),
        "i32::MIN - 1 must return Err, never wrap"
    );
    assert!(
        crate::read::util::read_int(&int_stage, &world_path, "overflow_i64").is_err(),
        "i32::MAX + 1 must return Err, never wrap"
    );
    int_stage
        .prim(world_path.clone())
        .unwrap()
        .attribute("overflow_i64")
        .set(openusd::vt::Value::Int64(i64::MAX))
        .unwrap();
    assert!(
        crate::read::util::read_int(&int_stage, &world_path, "overflow_i64").is_err(),
        "i64::MAX must return Err, never wrap"
    );
    // Multi-step recovery: authoring a valid i64 after an out-of-range value recovers cleanly.
    int_stage
        .prim(world_path.clone())
        .unwrap()
        .attribute("overflow_i64")
        .set(openusd::vt::Value::Int64(99))
        .unwrap();
    assert_eq!(
        crate::read::util::read_int(&int_stage, &world_path, "overflow_i64").unwrap(),
        Some(99)
    );

    // F-C03-I1-02: Verify tiny/singular determinant shear (UsdFullLocalAffine),
    // non-finite (NaN/Inf) and projective matrix rejection, multi-step transition
    // cleanup, and nested !resetXformStack! with Z-up stage root conversion.
    let f02_usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Z"
)

def Xform "World" {
    double3 xformOp:translate = (10, 20, 30)
    uniform token[] xformOpOrder = ["xformOp:translate"]

    def Xform "SingularShear" {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0.5, 0, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }

    def Xform "TinyScaleShear" {
        matrix4d xformOp:transform = ( (0.001, 0, 0, 0), (0.5, 0.001, 0, 0), (0, 0, 0.001, 0), (0, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }

    def Xform "NestedParent" {
        double3 xformOp:translate = (100, 200, 300)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Xform "NestedReset" {
            double3 xformOp:translate = (1, 2, 3)
            uniform token[] xformOpOrder = ["!resetXformStack!", "xformOp:translate"]
        }
    }
}
"#;
    let f02_stage = crate::UsdSnippet::new(f02_usda).open_stage().unwrap();
    let singular_path = openusd::sdf::path("/World/SingularShear").unwrap();
    let singular_eval = crate::read::xform::read_local_xform_at(&f02_stage, &singular_path, None)
        .unwrap()
        .unwrap();
    assert!(
        singular_eval.full_local_affine.is_some(),
        "zero-scale axis + shear must populate full_local_affine (never silently drop shear)"
    );

    let mut f02_app = App::new();
    f02_app
        .add_plugins((crate::UsdPlugin, bevy::transform::TransformPlugin))
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    f02_app
        .world_mut()
        .insert_non_send(crate::LiveStage::new(f02_stage));
    f02_app.update();

    let (singular_entity, singular_gt, has_full_override) = {
        let fw = f02_app.world_mut();
        let mut found = None;
        for (entity, prim, gt, full) in fw
            .query::<(
                Entity,
                &crate::UsdPrimRef,
                &GlobalTransform,
                Option<&crate::route::xform::UsdFullLocalAffine>,
            )>()
            .iter(fw)
        {
            if prim.path == "/World/SingularShear" {
                found = Some((entity, *gt, full.is_some()));
            }
        }
        found.expect("SingularShear projected")
    };
    assert!(
        has_full_override,
        "SingularShear entity carries UsdFullLocalAffine"
    );
    // In Z-up stage, stage root "/" applies -90 deg X rotation: (x, y, z)_usd -> (x, z, -y)_bevy.
    // For point (0, 2, 0) in SingularShear local space:
    // SingularShear local matrix maps (0, 2, 0) -> (1, 0, 0).
    // Parent /World adds translation (10, 20, 30) -> (11, 20, 30) in USD Z-up space.
    // Stage root Z-up -> Y-up maps (11, 20, 30) -> (11, 30, -20).
    let singular_pt = singular_gt.transform_point(Vec3::new(0.0, 2.0, 0.0));
    assert!(
        (singular_pt - Vec3::new(11.0, 30.0, -20.0)).length() < 1e-3,
        "SingularShear preserves Y-to-X 0.5 shear even with zero Y scale: got {singular_pt:?}"
    );

    // Check TinyScaleShear (determinant = 1e-9 <= 1e-8) also preserves shear.
    let tiny_gt = {
        let fw = f02_app.world_mut();
        fw.query::<(&crate::UsdPrimRef, &GlobalTransform)>()
            .iter(fw)
            .find(|(p, _)| p.path == "/World/TinyScaleShear")
            .map(|(_, gt)| *gt)
            .expect("TinyScaleShear projected")
    };
    let tiny_pt = tiny_gt.transform_point(Vec3::new(0.0, 2.0, 0.0));
    assert!(
        (tiny_pt - Vec3::new(11.0, 30.0, -20.002)).length() < 1e-4,
        "TinyScaleShear preserves Y-to-X 0.5 shear at det=1e-9: got {tiny_pt:?}"
    );

    // Check NestedReset under /World/NestedParent ignores /World and /World/NestedParent
    // translations but preserves the stage root Z-up -> Y-up basis once:
    // local (1, 2, 3) -> stage root Z-up basis -> (1, 3, -2).
    let nested_reset_gt = {
        let fw = f02_app.world_mut();
        fw.query::<(&crate::UsdPrimRef, &GlobalTransform)>()
            .iter(fw)
            .find(|(p, _)| p.path == "/World/NestedParent/NestedReset")
            .map(|(_, gt)| *gt)
            .expect("NestedReset projected")
    };
    assert!(
        (nested_reset_gt.translation() - Vec3::new(1.0, 3.0, -2.0)).length() < 1e-3,
        "NestedReset ignores ancestor transforms while keeping stage root Z-up basis once: got {:?}",
        nested_reset_gt.translation()
    );

    // Multi-step transition: transition SingularShear -> well-conditioned shear -> pure TRS,
    // verifying UsdFullLocalAffine and UsdResidualAffine are cleaned up atomically.
    let well_sheared_eval = {
        let stage = &f02_app
            .world()
            .get_non_send::<crate::LiveStage>()
            .unwrap()
            .stage;
        stage
            .prim(singular_path.clone())
            .unwrap()
            .attribute("xformOp:transform")
            .set(openusd::vt::Value::Matrix4d(openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.5, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ])))
            .unwrap();
        crate::read::xform::read_local_xform_at(stage, &singular_path, None).unwrap()
    };
    crate::route::xform::apply_local_xform_evaluation(
        f02_app.world_mut(),
        singular_entity,
        well_sheared_eval,
    );
    assert!(
        f02_app
            .world()
            .get::<crate::route::xform::UsdFullLocalAffine>(singular_entity)
            .is_none(),
        "transition to well-conditioned shear removes UsdFullLocalAffine"
    );
    assert!(
        f02_app
            .world()
            .get::<crate::route::xform::UsdResidualAffine>(singular_entity)
            .is_some(),
        "transition to well-conditioned shear inserts UsdResidualAffine"
    );

    let pure_trs_eval = {
        let stage = &f02_app
            .world()
            .get_non_send::<crate::LiveStage>()
            .unwrap()
            .stage;
        stage
            .prim(singular_path.clone())
            .unwrap()
            .attribute("xformOp:transform")
            .set(openusd::vt::Value::Matrix4d(openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 4.0, 5.0, 6.0, 1.0,
            ])))
            .unwrap();
        crate::read::xform::read_local_xform_at(stage, &singular_path, None).unwrap()
    };
    crate::route::xform::apply_local_xform_evaluation(
        f02_app.world_mut(),
        singular_entity,
        pure_trs_eval,
    );
    assert!(
        f02_app
            .world()
            .get::<crate::route::xform::UsdResidualAffine>(singular_entity)
            .is_none(),
        "transition to pure TRS removes UsdResidualAffine"
    );
    assert!(
        f02_app
            .world()
            .get::<crate::route::xform::UsdFullLocalAffine>(singular_entity)
            .is_none(),
        "transition to pure TRS keeps UsdFullLocalAffine absent"
    );

    // Non-finite (NaN / Inf) and projective (non-affine) matrices must be rejected with Err.
    {
        let stage = &f02_app
            .world()
            .get_non_send::<crate::LiveStage>()
            .unwrap()
            .stage;
        stage
            .prim(singular_path.clone())
            .unwrap()
            .attribute("xformOp:transform")
            .set(openusd::vt::Value::Matrix4d(openusd::gf::Mat4d([
                f64::NAN,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ])))
            .unwrap();
        assert!(
            crate::read::xform::read_local_xform_at(stage, &singular_path, None).is_err(),
            "NaN matrix element must be rejected with Err"
        );

        stage
            .prim(singular_path.clone())
            .unwrap()
            .attribute("xformOp:transform")
            .set(openusd::vt::Value::Matrix4d(openusd::gf::Mat4d([
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                f64::INFINITY,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ])))
            .unwrap();
        assert!(
            crate::read::xform::read_local_xform_at(stage, &singular_path, None).is_err(),
            "Inf matrix element must be rejected with Err"
        );

        stage
            .prim(singular_path.clone())
            .unwrap()
            .attribute("xformOp:transform")
            .set(openusd::vt::Value::Matrix4d(openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.25, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ])))
            .unwrap();
        assert!(
            crate::read::xform::read_local_xform_at(stage, &singular_path, None).is_err(),
            "Projective (non-affine) matrix must be rejected with Err"
        );
    }
}

#[test]
fn attaches_display_name_component_and_omits_plain() {
    let stage = usd_support::open_fixture_stage("usdui.usda");
    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    let world = app.world_mut();
    let mut by_path = std::collections::HashMap::new();
    for (prim, dn) in world
        .query::<(&crate::UsdPrimRef, Option<&UsdDisplayName>)>()
        .iter(world)
    {
        by_path.insert(prim.path.clone(), dn.map(|d| d.0.clone()));
    }
    assert_eq!(
        by_path.get("/World").and_then(|o| o.as_deref()),
        Some("Top of the world")
    );
    assert_eq!(
        by_path
            .get("/World/robot_v3_baseLink_geom_0")
            .and_then(|o| o.as_deref()),
        Some("Main Body")
    );
    assert_eq!(by_path.get("/World/Plain").and_then(|o| o.as_deref()), None);
}

#[test]
fn applies_visibility_and_reads_kind() {
    let stage = usd_support::open_fixture_stage("visibility_kind.usda");
    assert_eq!(
        crate::read::geom::read_kind(&stage, &openusd::sdf::path("/World").unwrap())
            .unwrap()
            .as_deref(),
        Some("assembly")
    );
    assert_eq!(
        crate::read::geom::read_kind(&stage, &openusd::sdf::path("/World/Robot").unwrap())
            .unwrap()
            .as_deref(),
        Some("component")
    );
    assert!(
        crate::read::geom::read_kind(&stage, &openusd::sdf::path("/World/Visible").unwrap())
            .unwrap()
            .is_none()
    );

    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    let world = app.world_mut();
    let mut by_path = std::collections::HashMap::new();
    for (prim, vis) in world
        .query::<(&crate::UsdPrimRef, &Visibility)>()
        .iter(world)
    {
        by_path.insert(prim.path.clone(), *vis);
    }
    assert_eq!(by_path["/World/Visible"], Visibility::Inherited);
    assert_eq!(by_path["/World/Hidden"], Visibility::Hidden);
    assert_eq!(by_path["/World/HiddenParent"], Visibility::Hidden);
    assert_eq!(
        by_path["/World/HiddenParent/InheritsHidden"],
        Visibility::Inherited
    );
}

#[test]
fn small_scale_rotation_xform_decomposes_to_trs_without_dropping_rotation() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
)

def Xform "World" {
    def Xform "MillimeterZUp" {
        float xformOp:rotateX = -90
        float3 xformOp:scale = (0.001, 0.001, 0.001)
        uniform token[] xformOpOrder = ["xformOp:scale", "xformOp:rotateX"]
    }

    def Xform "MillimeterSheared" {
        matrix4d xformOp:transform = (
            (0.001, 0, 0, 0),
            (0.0005, 0.001, 0, 0),
            (0, 0, 0.001, 0),
            (0, 0, 0, 1)
        )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }
}
"#;
    let stage = crate::UsdSnippet::new(usda).open_stage().unwrap();
    let eval = crate::read::xform::read_local_xform_at(
        &stage,
        &openusd::sdf::path("/World/MillimeterZUp").unwrap(),
        None,
    )
    .unwrap()
    .expect("xform evaluation");

    assert!(
        eval.full_local_affine.is_none(),
        "scale(0.001) * RotX(-90deg) must decompose cleanly to TRS without UsdFullLocalAffine"
    );
    assert!(
        eval.residual_affine.is_none(),
        "orthogonal scale(0.001) * RotX(-90deg) must not emit residual shear"
    );
    let tr = Transform {
        translation: Vec3::from_array(eval.trs.translate),
        rotation: Quat::from_array(eval.trs.rotate),
        scale: Vec3::from_array(eval.trs.scale),
    };
    let mapped = tr.transform_point(Vec3::new(0.0, 0.0, 1000.0));
    assert!(
        (mapped - Vec3::new(0.0, 1.0, 0.0)).length() < 1.0e-4,
        "TRS must preserve -90deg X rotation at 0.001 scale, got {mapped:?}"
    );

    let sheared = crate::read::xform::read_local_xform_at(
        &stage,
        &openusd::sdf::path("/World/MillimeterSheared").unwrap(),
        None,
    )
    .unwrap()
    .expect("sheared xform evaluation");
    let expected = sheared.matrix.transform_point3(Vec3::new(0.0, 2000.0, 0.0));
    let reconstructed = if let Some(full) = sheared.full_local_affine {
        full.transform_point3(Vec3::new(0.0, 2000.0, 0.0))
    } else {
        let base = Transform {
            translation: Vec3::from_array(sheared.trs.translate),
            rotation: Quat::from_array(sheared.trs.rotate),
            scale: Vec3::from_array(sheared.trs.scale),
        }
        .compute_affine();
        let combined = match sheared.residual_affine {
            Some(res) => base * res,
            None => base,
        };
        combined.transform_point3(Vec3::new(0.0, 2000.0, 0.0))
    };
    assert!(
        (reconstructed - expected).length() < 1.0e-4,
        "sheared millimeter transform must reconstruct losslessly: got {reconstructed:?}, expected {expected:?}"
    );
}

#[test]
fn direct_stage_projection_xform_applies_meters_per_unit_without_mutating_authored_stage() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Z"
    metersPerUnit = 0.001
)

def Xform "World" {
    double3 xformOp:translate = (495300, 0, 10000)
    uniform token[] xformOpOrder = ["xformOp:translate"]
}
"#;
    let stage = crate::UsdSnippet::new(usda).open_stage().unwrap();
    let mut app = App::new();
    app.add_plugins((crate::UsdPlugin, bevy::transform::TransformPlugin))
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<Assets<bevy::mesh::Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    let world = app.world_mut();
    let mut globals = std::collections::HashMap::new();
    let mut root_scale = None;
    for (prim, tr, gt) in world
        .query::<(&crate::UsdPrimRef, &Transform, &GlobalTransform)>()
        .iter(world)
    {
        if prim.path == "/" {
            root_scale = Some(tr.scale);
        }
        globals.insert(prim.path.clone(), gt.translation());
    }
    assert!(
        root_scale.is_some_and(|scale| (scale - Vec3::splat(0.001)).length() < 1.0e-6),
        "stage root must carry metersPerUnit=0.001 scale, got {root_scale:?}"
    );
    let pos = globals["/World"];
    assert!(
        (pos - Vec3::new(495.3, 10.0, 0.0)).length() < 1.0e-2,
        "millimeter Z-up prim must land at (495.3, 10.0, 0.0) m in Bevy world space, got {pos:?}"
    );

    // Canonical public stage_root_transform helper must agree with projected "/" entity.
    let live = app.world().get_non_send::<crate::LiveStage>().unwrap();
    let canonical_root = crate::stage_root_transform(&live.stage);
    assert!(
        (canonical_root.scale - Vec3::splat(0.001)).length() < 1.0e-6,
        "usd_bevy::stage_root_transform must return metersPerUnit=0.001 scale, got {:?}",
        canonical_root.scale
    );
    let unauthored_stage = crate::UsdSnippet::new("#usda 1.0\ndef Xform \"Root\" {}\n")
        .open_stage()
        .unwrap();
    assert_eq!(
        crate::stage_root_transform(&unauthored_stage),
        Transform::IDENTITY,
        "unauthored stage must keep identity root transform (1.0 scale)"
    );

    // Authored USD metadata and prim coordinates must stay untouched.
    assert_eq!(
        live.stage.stage_metadata("metersPerUnit").unwrap(),
        Some(openusd::vt::Value::Double(0.001))
    );
    let authored_tr =
        crate::read::xform::read_transform(&live.stage, &openusd::sdf::path("/World").unwrap())
            .unwrap()
            .unwrap();
    assert_eq!(authored_tr.translate, [495300.0, 0.0, 10000.0]);
}

#[test]
fn prim_display_name_resolution_follows_standard_openusd_and_ui_hints_precedence()
-> anyhow::Result<()> {
    let usda = r#"#usda 1.0
def Xform "Root" {
    def Xform "tn__AttrWins_01" (
        displayName = "Standard Name"
        uiHints = {
            string displayName = "Hints Name"
        }
    ) {
        token ui:displayName = "Attribute Name"
    }
    def Xform "tn__LegacyWins_02" (
        ui:displayName = "Legacy Meta Name"
        displayName = "Standard Name"
        uiHints = {
            string displayName = "Hints Name"
        }
    ) {}
    def Xform "tn__StandardWins_03" (
        displayName = "XFS0_BW1_MEC_détaché"
        uiHints = {
            string displayName = "Hints Fallback"
        }
    ) {}
    def Xform "tn__UiHintsOnly_04" (
        uiHints = {
            string displayName = "Niveau étage 1"
        }
    ) {}
    def Xform "RawNameFallback_05" {}
}
"#;
    let stage = crate::UsdSnippet::new(usda).open_stage()?;
    let mut world = World::new();
    super::prepare_hierarchy_metadata(&stage, &mut world);

    let cases = [
        ("/Root/tn__AttrWins_01", Some("Attribute Name")),
        ("/Root/tn__LegacyWins_02", Some("Legacy Meta Name")),
        ("/Root/tn__StandardWins_03", Some("XFS0_BW1_MEC_détaché")),
        ("/Root/tn__UiHintsOnly_04", Some("Niveau étage 1")),
        ("/Root/RawNameFallback_05", None),
    ];
    for (prim_path, expected) in cases {
        let path = openusd::sdf::path(prim_path)?;
        let ctx = RouteCtx::new(&stage, &path);
        let entity = world.spawn_empty().id();
        VisibilityRoute.project(&ctx, &mut world, entity);
        let projected = world
            .get::<UsdDisplayName>(entity)
            .map(|name| name.0.as_str());
        assert_eq!(
            projected, expected,
            "projected UsdDisplayName mismatch for {prim_path}"
        );
        let authored = super::read_authored_hierarchy_metadata(&stage, prim_path)?;
        assert_eq!(
            authored.display_name.as_deref(),
            expected,
            "read_authored_hierarchy_metadata mismatch for {prim_path}"
        );
    }
    Ok(())
}

#[test]
fn clear_hierarchy_metadata_evicts_index_and_advances_monotonic_revision() -> anyhow::Result<()> {
    let mut world = World::new();
    let stage_a = crate::UsdSnippet::new(
        r#"#usda 1.0
def Xform "World" (
    displayName = "Alpha"
) {}
"#,
    )
    .open_stage()?;
    super::prepare_hierarchy_metadata(&stage_a, &mut world);
    assert_eq!(
        world
            .resource::<super::hierarchy::HierarchyMetadataIndex>()
            .display_name("/World"),
        Some("Alpha")
    );
    let rev_before = world
        .get_resource::<super::hierarchy::HierarchyMetadataRevision>()
        .map_or(0, |rev| rev.0);

    super::clear_hierarchy_metadata(&mut world);
    assert!(
        world
            .get_resource::<super::hierarchy::HierarchyMetadataIndex>()
            .is_none(),
        "clear_hierarchy_metadata must immediately evict cached HierarchyMetadataIndex"
    );
    let rev_after = world
        .resource::<super::hierarchy::HierarchyMetadataRevision>()
        .0;
    assert!(
        rev_after > rev_before,
        "clear_hierarchy_metadata must advance HierarchyMetadataRevision monotonically"
    );

    drop(stage_a);
    let stage_b = crate::UsdSnippet::new(
        r#"#usda 1.0
def Xform "World" (
    displayName = "Beta"
) {}
"#,
    )
    .open_stage()?;
    super::prepare_hierarchy_metadata(&stage_b, &mut world);
    assert_eq!(
        world
            .resource::<super::hierarchy::HierarchyMetadataIndex>()
            .display_name("/World"),
        Some("Beta"),
        "stage B must never observe evicted stage A metadata even across dropped allocations"
    );

    // Pure transform change batch must leave HierarchyMetadataRevision unchanged (O(1) reuse),
    // while a displayName metadata edit must advance it monotonically.
    let live_stage = crate::LiveStage::new(stage_b);
    let mut map = crate::PrimEntities::default();
    crate::project_stage(&mut world, &live_stage, &mut map);
    let rev_after_project = world
        .resource::<super::hierarchy::HierarchyMetadataRevision>()
        .0;
    crate::live::author_transform_matrix(
        &live_stage.stage,
        "/World",
        &openusd::gf::Mat4d([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 2.0, 3.0, 4.0, 1.0,
        ]),
    )?;
    let xform_batch = live_stage.drain_change_batch().expect("transform batch");
    crate::apply_change_batch(&mut world, &live_stage, &mut map, &xform_batch);
    assert_eq!(
        world
            .resource::<super::hierarchy::HierarchyMetadataRevision>()
            .0,
        rev_after_project,
        "pure transform batch must preserve HierarchyMetadataRevision for O(1) index reuse"
    );

    live_stage.stage.prim("/World")?.set_metadata(
        "displayName",
        openusd::vt::Value::String("Gamma".to_owned()),
    )?;
    let meta_batch = live_stage.drain_change_batch().expect("metadata batch");
    crate::apply_change_batch(&mut world, &live_stage, &mut map, &meta_batch);
    assert!(
        world
            .resource::<super::hierarchy::HierarchyMetadataRevision>()
            .0
            > rev_after_project,
        "non-transform metadata batch must monotonically advance HierarchyMetadataRevision"
    );
    assert_eq!(
        world
            .resource::<super::hierarchy::HierarchyMetadataIndex>()
            .display_name("/World"),
        Some("Gamma")
    );
    Ok(())
}
