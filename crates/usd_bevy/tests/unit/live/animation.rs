use bevy::prelude::*;
use openusd::usd::Stage;

use crate::live::{AnimatedPrims, LiveStage, LiveStagePlugin, PerformanceCounters};
use crate::prim_ref::UsdPrimRef;
use crate::{StageTime, UsdPlugin};

fn animated_app() -> App {
    let path = usd_support::resolve_asset_path("anim_test_simple.usda");
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path.to_str().expect("fixture path is valid"))
        .expect("animated fixture opens");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .add_plugins(bevy::transform::TransformPlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();
    app
}

#[test]
fn stage_time_uses_prebound_animation_without_structural_work() {
    let mut app = animated_app();
    let cube = {
        let world = app.world_mut();
        let mut query = world.query::<(Entity, &UsdPrimRef)>();
        query
            .iter(world)
            .find(|(_, prim)| prim.path == "/World/Cube")
            .map(|(entity, _)| entity)
            .expect("animated cube exists")
    };
    let before = app
        .world()
        .get::<Transform>(cube)
        .expect("cube transform before sampling")
        .rotation;
    {
        let mut counters = app.world_mut().resource_mut::<PerformanceCounters>();
        counters.enabled = true;
        counters.reset();
    }
    let rebuilds = app
        .world()
        .resource::<PerformanceCounters>()
        .animation_runtime_rebuilds;

    app.world_mut().resource_mut::<StageTime>().current = 30.0;
    app.update();

    let counters = app.world().resource::<PerformanceCounters>();
    assert_eq!(counters.stage_time_changes, 1);
    assert_eq!(counters.animation_runtime_samples, 1);
    assert_eq!(counters.animation_runtime_rebuilds, rebuilds);
    assert_eq!(counters.animation_generic_patch_calls, 0);
    assert_eq!(counters.animation_usd_path_parses, 0);
    assert_eq!(counters.animation_read_mesh_calls, 0);
    assert_eq!(counters.animation_mesh_allocations, 0);
    assert_eq!(counters.animation_material_allocations, 0);

    let after = app
        .world()
        .get::<Transform>(cube)
        .expect("cube transform after sampling")
        .rotation;
    assert_ne!(
        before, after,
        "pre-bound animation still updates transforms"
    );
}

#[test]
fn rebuilt_animation_is_sampled_at_the_current_playback_time() {
    let mut app = animated_app();
    app.world_mut().resource_mut::<StageTime>().current = 30.0;
    app.update();
    {
        let mut counters = app.world_mut().resource_mut::<PerformanceCounters>();
        counters.enabled = true;
        counters.reset();
    }
    app.world()
        .get_non_send::<LiveStage>()
        .unwrap()
        .enqueue_resync("/World/Cube");
    app.update();

    let counters = app.world().resource::<PerformanceCounters>();
    assert_eq!(counters.animation_runtime_rebuilds, 1);
    assert_eq!(counters.animation_runtime_samples, 1);
    assert_eq!(counters.stage_time_changes, 0);
}

#[test]
fn test_reconcile_subtrees_maintains_animated_prims_scoped_to_subtree() {
    let usda = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/live/animation_1.usda"
    ));

    let stage = crate::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("animated stage opens");
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();

    let anim = app.world().resource::<AnimatedPrims>();
    assert!(anim.0.contains("/World/AnimOutside"));
    assert!(anim.0.contains("/World/A/AnimInsideOld"));

    // Remove /World/A/AnimInsideOld and define /World/A/StaticNew
    let live = app.world().get_non_send::<LiveStage>().unwrap();
    live.stage.remove_prim("/World/A/AnimInsideOld").unwrap();
    live.stage.define_prim("/World/A/StaticNew").unwrap();

    let _ = live.drain_change_batch();
    live.enqueue_resync("/World/A");
    app.update();

    let anim_after = app.world().resource::<AnimatedPrims>();
    // Unaffected outside animated path is preserved
    assert!(anim_after.0.contains("/World/AnimOutside"));
    // Old subtree animated path was cleaned
    assert!(!anim_after.0.contains("/World/A/AnimInsideOld"));
    // Static new path is not animated
    assert!(!anim_after.0.contains("/World/A/StaticNew"));
}

#[test]
fn test_reconcile_subtrees_adds_animated_prim_under_affected_subtree() {
    let usda = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/live/animation_2.usda"
    ));
    let stage = crate::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("stage opens");
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();

    let anim = app.world().resource::<AnimatedPrims>();
    assert!(anim.0.is_empty());

    // Define /World/A/AnimNew with time samples
    let live = app.world().get_non_send::<LiveStage>().unwrap();
    let anim_prim = live.stage.define_prim("/World/A/AnimNew").unwrap();
    anim_prim
        .create_attribute("xformOp:translate", "double3")
        .unwrap()
        .set_at(
            openusd::vt::Value::Vec3d(openusd::gf::Vec3d::from([0.0, 0.0, 0.0])),
            openusd::usd::TimeCode::new(1.0),
        )
        .unwrap()
        .set_at(
            openusd::vt::Value::Vec3d(openusd::gf::Vec3d::from([0.0, 5.0, 0.0])),
            openusd::usd::TimeCode::new(2.0),
        )
        .unwrap();

    let _ = live.drain_change_batch();
    live.enqueue_resync("/World/A");
    app.update();

    let anim_after = app.world().resource::<AnimatedPrims>();
    assert!(
        anim_after.0.contains("/World/A/AnimNew"),
        "AnimatedPrims must contain newly added animated prim in subtree"
    );
    assert!(!anim_after.0.contains("/World/B/StaticB"));
}

#[test]
fn pure_static_transform_edit_updates_animation_runtime_incrementally() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
    startTimeCode = 0
    endTimeCode = 10
)

def Xform "World"
{
    def Xform "StaticBox"
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "AnimBox"
    {
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            10: (10, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "AnimVis"
    {
        token visibility.timeSamples = {
            0: "inherited",
            10: "invisible",
        }
    }

    def SkelRoot "ArmRoot"
    {
        def Skeleton "Skel"
        {
            uniform token[] joints = ["Root"]
            uniform matrix4d[] bindTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
            uniform matrix4d[] restTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
            rel skel:animationSource = </World/ArmRoot/Anim>
        }

        def SkelAnimation "Anim"
        {
            uniform token[] joints = ["Root"]
            float3[] translations.timeSamples = {
                0: [(0, 0, 0)],
                10: [(0, 5, 0)],
            }
            quatf[] rotations = [(1, 0, 0, 0)]
            half3[] scales = [(1, 1, 1)]
        }

        def Mesh "ArmMesh" (
            prepend apiSchemas = ["SkelBindingAPI"]
        )
        {
            float3[] points = [(-1, -1, 0), (1, -1, 0), (1, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            int[] primvars:skel:jointIndices = [0, 0, 0] (
                elementSize = 1
                interpolation = "vertex"
            )
            float[] primvars:skel:jointWeights = [1, 1, 1] (
                elementSize = 1
                interpolation = "vertex"
            )
            rel skel:skeleton = </World/ArmRoot/Skel>
        }
    }
}
"#;

    let stage = crate::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("mixed animation stage opens");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .add_plugins(bevy::transform::TransformPlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();

    let (visibilities_ptr, poses_ptr) = {
        let runtime = app
            .world()
            .get_non_send::<crate::live::native_animation::AnimationRuntime>()
            .expect("AnimationRuntime exists after projection");
        assert_eq!(runtime.transforms.len(), 1);
        assert_eq!(runtime.visibilities.len(), 1);
        assert_eq!(runtime.poses.len(), 1);
        (runtime.visibilities.as_ptr(), runtime.poses.as_ptr())
    };

    // Pure static xformOp:transform edit on StaticBox must update transforms incrementally
    // without rebuilding visibilities or skeleton poses.
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(2.0, 3.0, 4.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        crate::live::author_transform_matrix(&live.stage, "/World/StaticBox", &moved)
            .expect("author static transform");
    }
    app.update();

    {
        let runtime = app
            .world()
            .get_non_send::<crate::live::native_animation::AnimationRuntime>()
            .expect("AnimationRuntime exists after static edit");
        assert_eq!(runtime.transforms.len(), 1);
        assert_eq!(runtime.visibilities.len(), 1);
        assert_eq!(runtime.poses.len(), 1);
        assert_eq!(
            runtime.visibilities.as_ptr(),
            visibilities_ptr,
            "pure transform edit must preserve AnimationRuntime.visibilities without rebuilding"
        );
        assert_eq!(
            runtime.poses.as_ptr(),
            poses_ptr,
            "pure transform edit must preserve AnimationRuntime.poses without rebuilding"
        );
    }

    // Unrelated animated transform, visibility, and skeleton must still sample at t=10.
    app.world_mut().resource_mut::<StageTime>().current = 10.0;
    app.update();

    let find_entity = |app: &mut App, path: &str| {
        let world = app.world_mut();
        let mut query = world.query::<(Entity, &UsdPrimRef)>();
        query
            .iter(world)
            .find(|(_, prim)| prim.path == path)
            .map(|(entity, _)| entity)
            .unwrap_or_else(|| panic!("missing entity for {path}"))
    };
    let anim_box = find_entity(&mut app, "/World/AnimBox");
    let anim_vis = find_entity(&mut app, "/World/AnimVis");
    let static_box = find_entity(&mut app, "/World/StaticBox");

    let anim_box_pos = app
        .world()
        .get::<Transform>(anim_box)
        .expect("AnimBox transform")
        .translation;
    assert!(
        (anim_box_pos.x - 10.0).abs() < 1e-4,
        "unrelated animated transform must stay intact (got {anim_box_pos:?})"
    );
    assert_eq!(
        app.world().get::<Visibility>(anim_vis).copied(),
        Some(Visibility::Hidden),
        "unrelated animated visibility must stay intact"
    );
    let joint_y = {
        let world = app.world_mut();
        let mut query = world.query::<(&crate::route::skel::UsdJoint, &Transform)>();
        query
            .iter(world)
            .next()
            .expect("skeleton joint exists")
            .1
            .translation
            .y
    };
    assert!(
        (joint_y - 5.0).abs() < 1e-4,
        "unrelated animated skeleton must stay intact (got y={joint_y})"
    );

    // Authoring new timeSamples on the edited prim must be picked up incrementally.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        let prim = live
            .stage
            .prim(openusd::sdf::path("/World/StaticBox").expect("prim path"))
            .expect("StaticBox prim");
        prim.attribute("xformOpOrder")
            .set(openusd::vt::Value::TokenVec(vec![
                openusd::tf::Token::from("xformOp:translate"),
            ]))
            .expect("set xformOpOrder");
        prim.attribute("xformOp:translate")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                }),
                openusd::usd::TimeCode::new(0.0),
            )
            .expect("sample 0")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 20.0,
                }),
                openusd::usd::TimeCode::new(10.0),
            )
            .expect("sample 10");
    }
    app.update();

    {
        let runtime = app
            .world()
            .get_non_send::<crate::live::native_animation::AnimationRuntime>()
            .expect("AnimationRuntime exists after timeSamples edit");
        assert_eq!(
            runtime.transforms.len(),
            2,
            "newly authored xform timeSamples must be added to AnimationRuntime.transforms"
        );
        assert_eq!(runtime.visibilities.as_ptr(), visibilities_ptr);
        assert_eq!(runtime.poses.as_ptr(), poses_ptr);
    }
    let static_at_10 = app
        .world()
        .get::<Transform>(static_box)
        .expect("StaticBox transform at t=10")
        .translation;
    assert!(
        (static_at_10.z - 20.0).abs() < 1e-4,
        "newly animated prim must sample at current time (got {static_at_10:?})"
    );
}
