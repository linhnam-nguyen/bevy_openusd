use bevy::prelude::*;
use openusd::usd::Stage;
use std::time::Duration;

use crate::live::{
    LiveStage, LiveStagePlugin, PathStore, PrimEntities, ProjectionPlan, ProjectionReadiness,
    project_stage,
};
use crate::prim_ref::UsdPrimRef;
use crate::snippet::UsdSnippet;

fn hierarchy_stage() -> openusd::usd::Stage {
    UsdSnippet::new(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/live/progressive_1.usda"
    )))
    .open_stage()
    .expect("hierarchy stage opens")
}

fn animated_stage() -> Stage {
    usd_support::open_fixture_stage("animated_translate.usda")
}

fn sorted_paths(map: &PrimEntities, paths: &PathStore) -> Vec<String> {
    let mut paths = map
        .iter(paths)
        .map(|(path, _)| path.to_owned())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

#[test]
fn deferred_mesh_publication_preserves_current_material_routes() {
    use crate::live::source_mesh::{SourceMeshIdentity, publish_source_mesh};
    use crate::route::geom::DeferredSourceMesh;
    use crate::route::material::{
        MaterialProjectionProvenance, MaterialProjectionStatus, ProjectedSourceMaterial,
    };
    use bevy::pbr::{MeshMaterial3d, StandardMaterial};

    let stage = UsdSnippet::new(
        r#"#usda 1.0
    def Xform "World" {
        def Material "Steel" {
            token outputs:surface.connect = </World/Steel/Shader.outputs:surface>
            def Shader "Shader" {
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor = (0.25, 0.3, 0.4)
                token outputs:surface
            }
        }
        def Mesh "Triangle" (
            prepend apiSchemas = ["MaterialBindingAPI"]
        ) {
            rel material:binding = </World/Steel>
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            bool doubleSided = true
        }
    }
    "#,
    )
    .open_stage()
    .unwrap();
    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();
    run_until_ready(&mut app);
    let world = app.world_mut();
    let path = "/World/Triangle";
    let entity = world
        .resource::<PrimEntities>()
        .entity(world.resource::<PathStore>(), path)
        .expect("projected mesh");
    let source = world
        .get::<ProjectedSourceMaterial>(entity)
        .unwrap()
        .0
        .clone();
    assert_eq!(
        world
            .resource::<MaterialProjectionProvenance>()
            .status(path),
        Some(MaterialProjectionStatus::AuthoredConversion)
    );
    let mesh = world
        .resource::<Assets<Mesh>>()
        .get(&world.get::<Mesh3d>(entity).unwrap().0)
        .unwrap()
        .clone();
    let tint = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(1.0, 0.0, 0.0),
            ..default()
        });

    // Exercise an ordinary temporary binding, a missing ordinary binding,
    // and a legitimate extension claim without depending on worker timing.
    #[derive(Component)]
    struct ExtensionBinding;
    use crate::route::material::MaterialBindingOverride;
    for (display, extension) in [(Some(tint), false), (None, false), (None, true)] {
        let mut projected = world.entity_mut(entity);
        projected.remove::<Mesh3d>();
        projected.insert(DeferredSourceMesh);
        if let Some(handle) = &display {
            projected.insert(MeshMaterial3d(handle.clone()));
        } else {
            projected.remove::<MeshMaterial3d<StandardMaterial>>();
        }
        if extension {
            projected.insert((
                ExtensionBinding,
                MaterialBindingOverride::for_component::<ExtensionBinding>(),
            ));
        }
        let identity =
            SourceMeshIdentity::capture(world, entity).expect("current deferred identity");
        publish_source_mesh(world, identity, Some(mesh.clone()));
        assert!(world.get::<DeferredSourceMesh>(entity).is_none());
        assert!(world.get::<Mesh3d>(entity).is_some());
        assert_eq!(
            world.get::<ProjectedSourceMaterial>(entity).unwrap().0,
            source
        );
        assert_eq!(
            world
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .map(|material| &material.0),
            if extension {
                None
            } else {
                display.as_ref().or(Some(&source))
            }
        );
        world
            .entity_mut(entity)
            .remove::<(ExtensionBinding, MaterialBindingOverride)>();
    }

    // A genuinely new deferred render route still obtains its material.
    world
        .entity_mut(entity)
        .remove::<(
            Mesh3d,
            ProjectedSourceMaterial,
            MeshMaterial3d<StandardMaterial>,
        )>()
        .insert(DeferredSourceMesh);
    let identity = SourceMeshIdentity::capture(world, entity).expect("fresh deferred identity");
    publish_source_mesh(world, identity, Some(mesh));
    assert!(world.get::<DeferredSourceMesh>(entity).is_none());
    assert!(world.get::<Mesh3d>(entity).is_some());
    assert_eq!(
        world.get::<ProjectedSourceMaterial>(entity).unwrap().0,
        source
    );
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        source
    );
}

#[test]
fn document_reload_reprojects_same_path_texture_and_rejects_stale_seed() {
    use crate::route::ProjectionSeed;
    use crate::route::material::ProjectedSourceMaterial;
    use bevy::pbr::StandardMaterial;

    let dir = tempfile::tempdir().unwrap();
    let texture = dir.path().join("material.png");
    let document = dir.path().join("scene.usda");
    std::fs::write(
        &document,
        r#"#usda 1.0
    def Xform "World" {
        def Material "Paint" {
            token outputs:surface.connect = </World/Paint/Surface.outputs:surface>
            def Shader "Surface" {
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor.connect = </World/Paint/Tex.outputs:rgb>
                float inputs:metallic = 0.2
                token outputs:surface
            }
            def Shader "Tex" {
                uniform token info:id = "UsdUVTexture"
                asset inputs:file = @./material.png@
                token inputs:sourceColorSpace = "sRGB"
                float3 outputs:rgb
            }
        }
        def Mesh "Triangle" (prepend apiSchemas = ["MaterialBindingAPI"]) {
            rel material:binding = </World/Paint>
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            bool doubleSided = true
        }
    }
    "#,
    )
    .unwrap();
    image::save_buffer(&texture, &[255, 0, 0, 255], 1, 1, image::ColorType::Rgba8).unwrap();
    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut()
        .insert_non_send(LiveStage::open_document(&document).unwrap());
    app.update();
    run_until_ready(&mut app);
    let path = "/World/Triangle";
    let source = |world: &World| {
        let entity = world
            .resource::<PrimEntities>()
            .entity(world.resource::<PathStore>(), path)
            .unwrap();
        world
            .get::<ProjectedSourceMaterial>(entity)
            .unwrap()
            .0
            .clone()
    };
    let material = |world: &World, handle: &Handle<StandardMaterial>| {
        world
            .resource::<Assets<StandardMaterial>>()
            .get(handle)
            .unwrap()
            .clone()
    };
    let previous = source(app.world());
    let original = material(app.world(), &previous);
    let image = original.base_color_texture.as_ref().unwrap();
    let before = app
        .world()
        .resource::<Assets<Image>>()
        .get(image)
        .unwrap()
        .data
        .clone();
    app.world_mut()
        .resource_mut::<ProjectionSeed>()
        .insert_authoritative_material(path, previous.clone());
    image::save_buffer(&texture, &[0, 255, 0, 255], 1, 1, image::ColorType::Rgba8).unwrap();
    // The production document replacement, not direct cache invalidation,
    // must publish a new source texture even when the asset path is unchanged.
    app.world_mut()
        .get_non_send_mut::<LiveStage>()
        .unwrap()
        .replace_document(&document)
        .unwrap();
    app.update();
    run_until_ready(&mut app);
    let current = source(app.world());
    let latest = material(app.world(), &current);
    let after = app
        .world()
        .resource::<Assets<Image>>()
        .get(latest.base_color_texture.as_ref().unwrap())
        .unwrap()
        .data
        .clone();
    assert_ne!(before, after);
    assert_ne!(previous, current);
    assert!(latest.double_sided);
    assert_eq!(latest.metallic, original.metallic);
}

#[test]
fn unlimited_progressive_queue_matches_direct_projection() {
    let direct_stage = animated_stage();
    let queued_stage = animated_stage();
    let direct_live = LiveStage::new(direct_stage);
    let queued_live = LiveStage::new(queued_stage);

    let mut direct_world = World::new();
    let mut direct_map = PrimEntities::default();
    project_stage(&mut direct_world, &direct_live, &mut direct_map);

    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut().insert_non_send(queued_live);
    app.update();

    let queued_map = app.world().resource::<PrimEntities>();
    assert_eq!(
        sorted_paths(queued_map, app.world().resource::<PathStore>()),
        sorted_paths(&direct_map, direct_world.resource::<PathStore>())
    );
    assert_eq!(
        &app.world().resource::<crate::live::AnimatedPrims>().0,
        &direct_world.resource::<crate::live::AnimatedPrims>().0
    );
    assert_eq!(
        app.world()
            .resource::<crate::live::ProgressiveProjectionState>()
            .readiness(),
        ProjectionReadiness::Ready
    );
    let queued_paths = app.world().resource::<PathStore>();
    let direct_paths = direct_world.resource::<PathStore>();
    for path in sorted_paths(queued_map, queued_paths) {
        let queued_entity = queued_map.entity(queued_paths, &path).unwrap();
        let direct_entity = direct_map.entity(direct_paths, &path).unwrap();
        assert_eq!(
            app.world().get::<UsdPrimRef>(queued_entity),
            direct_world.get::<UsdPrimRef>(direct_entity)
        );
        assert_eq!(
            app.world().get::<Transform>(queued_entity),
            direct_world.get::<Transform>(direct_entity)
        );
        assert_eq!(
            app.world().get::<Visibility>(queued_entity),
            direct_world.get::<Visibility>(direct_entity)
        );
    }
}

#[test]
fn ready_queue_short_circuits_without_rebuilding_the_plan() {
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let first = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>()
        .clone();
    app.update();
    let second = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(second.plan_builds(), first.plan_builds());
    assert_eq!(second.resident_short_circuits(), 1);
}

fn run_until_ready(app: &mut App) {
    for _ in 0..32 {
        if app
            .world()
            .resource::<crate::live::ProgressiveProjectionState>()
            .readiness()
            == ProjectionReadiness::Ready
        {
            return;
        }
        app.update();
    }
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    panic!(
        "progressive projection did not become ready: completed={} total={} readiness={:?}",
        state.completed(),
        state.total(),
        state.readiness()
    );
}

#[test]
fn work_budget_projects_one_entry_per_update_and_reaches_final_equality() {
    let stage = hierarchy_stage();
    let expected = ProjectionPlan::from_stage(&stage).expect("expected plan builds");
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_resource(crate::live::ProjectionBudget::work_items(1));
    app.world_mut().insert_non_send(LiveStage::new(stage));

    app.update();
    let partial = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(partial.completed(), 1, "one root entry is projected first");
    assert_eq!(partial.readiness(), ProjectionReadiness::Planning);
    assert_eq!(app.world().resource::<PrimEntities>().len(), 1);

    run_until_ready(&mut app);
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(state.completed(), expected.len());
    assert_eq!(state.progress(), 1.0);
    assert_eq!(app.world().resource::<PrimEntities>().len(), expected.len());
}

#[test]
fn initial_budget_is_only_for_new_stage_sessions() {
    use crate::live::{InitialProjectionBudget, ProgressiveProjectionState, ProjectionBudget};

    let regular = ProjectionBudget::work_items(1);
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin)
        .insert_resource(regular)
        .insert_resource(InitialProjectionBudget(ProjectionBudget::unlimited()));
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let first = app.world().resource::<ProgressiveProjectionState>();
    assert_eq!(first.readiness(), ProjectionReadiness::Ready);
    assert_eq!(
        first.effective_budget(regular, Some(ProjectionBudget::unlimited())),
        regular
    );
    let session = first.session_id();
    assert_eq!(*app.world().resource::<ProjectionBudget>(), regular);

    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let next = app.world().resource::<ProgressiveProjectionState>();
    assert_ne!(next.session_id(), session);
    assert_eq!(next.readiness(), ProjectionReadiness::Ready);
    assert_eq!(*app.world().resource::<ProjectionBudget>(), regular);
}

#[test]
fn cancelled_initial_projection_restarts_with_interactive_budget() {
    use crate::live::{InitialProjectionBudget, ProgressiveProjectionState, ProjectionBudget};

    let regular = ProjectionBudget::work_items(1);
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin)
        .insert_resource(regular)
        .insert_resource(InitialProjectionBudget(ProjectionBudget::work_items(2)));
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    app.world_mut()
        .resource_mut::<ProgressiveProjectionState>()
        .cancel();
    app.update();
    let state = app.world().resource::<ProgressiveProjectionState>();
    assert_eq!(state.completed(), 1);
    assert_eq!(state.readiness(), ProjectionReadiness::Planning);
    assert_eq!(*app.world().resource::<ProjectionBudget>(), regular);
    run_until_ready(&mut app);
}

#[test]
fn explicit_time_budget_can_yield_without_consuming_work() {
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_resource(crate::live::ProjectionBudget::time(Duration::ZERO));
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(state.completed(), 0);
    assert_eq!(state.readiness(), ProjectionReadiness::Planning);
}

#[test]
fn cancellation_discards_partial_generation_and_restarts() {
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_resource(crate::live::ProjectionBudget::work_items(1));
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let old_generation = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>()
        .generation();
    app.world_mut()
        .resource_mut::<crate::live::ProgressiveProjectionState>()
        .cancel();
    assert_eq!(
        app.world()
            .resource::<crate::live::ProgressiveProjectionState>()
            .readiness(),
        ProjectionReadiness::Cancelled
    );

    app.update();
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(state.generation(), old_generation + 1);
    assert_eq!(state.cancelled_generations(), 1);
    assert_eq!(state.completed(), 1);
    run_until_ready(&mut app);
}

#[test]
fn reload_midway_cancels_old_session_and_never_mixes_paths() {
    let replacement = UsdSnippet::new(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/live/progressive_2.usda"
    )))
    .open_stage()
    .expect("replacement stage opens");
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_resource(crate::live::ProjectionBudget::work_items(1));
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let old_session = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>()
        .session_id();

    app.world_mut().insert_non_send(LiveStage::new(replacement));
    app.update();
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_ne!(state.session_id(), old_session);
    assert_eq!(state.cancelled_generations(), 1);
    assert_eq!(state.completed(), 1);
    assert_eq!(
        app.world()
            .resource::<PrimEntities>()
            .entity(app.world().resource::<PathStore>(), "/A"),
        None
    );
    assert!(
        app.world()
            .resource::<PrimEntities>()
            .entity(app.world().resource::<PathStore>(), "/")
            .is_some()
    );

    run_until_ready(&mut app);
    let paths = sorted_paths(
        app.world().resource::<PrimEntities>(),
        app.world().resource::<PathStore>(),
    );
    assert_eq!(paths, vec!["/", "/Reloaded", "/Reloaded/Child"]);
}

#[test]
fn readiness_is_additive_and_progress_is_monotonic() {
    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut()
        .insert_resource(crate::live::ProjectionBudget::work_items(1));
    assert_eq!(
        app.world()
            .resource::<crate::live::ProgressiveProjectionState>()
            .readiness(),
        ProjectionReadiness::Idle
    );
    app.world_mut()
        .insert_non_send(LiveStage::new(hierarchy_stage()));
    app.update();
    let projecting = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(projecting.readiness(), ProjectionReadiness::Planning);
    assert_eq!(projecting.progress(), 0.0);
    let first_progress = projecting.progress();

    app.update();
    let second_progress = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>()
        .progress();
    assert!(second_progress >= first_progress);
    run_until_ready(&mut app);
    let mut ready = app
        .world_mut()
        .resource_mut::<crate::live::ProgressiveProjectionState>();
    assert_eq!(ready.readiness(), ProjectionReadiness::Ready);
    assert_eq!(ready.progress(), 1.0);
    ready.cancel();
    assert_eq!(ready.readiness(), ProjectionReadiness::Ready);
}

#[test]
fn cache_aware_gate_rebuilds_when_a_resident_mesh_asset_is_evicted() {
    let stage = UsdSnippet::new(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/live/progressive_3.usda"
    )))
    .open_stage()
    .expect("cube stage opens");
    let mut app = App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<bevy::image::Image>>()
        .init_resource::<Assets<bevy::pbr::StandardMaterial>>();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();
    let cube = app
        .world()
        .resource::<PrimEntities>()
        .entity(app.world().resource::<PathStore>(), "/Cube")
        .unwrap();
    let mesh = app
        .world()
        .get::<Mesh3d>(cube)
        .expect("cube mesh")
        .0
        .clone();
    let plan_builds = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>()
        .plan_builds();
    app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .remove(mesh.id());
    app.world_mut()
        .resource_mut::<crate::live::ProgressiveProjectionState>()
        .invalidate_resident_cache();

    app.update();
    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(state.readiness(), ProjectionReadiness::Ready);
    assert_eq!(state.plan_builds(), plan_builds + 1);
    let rebuilt_entity = app
        .world()
        .resource::<PrimEntities>()
        .entity(app.world().resource::<PathStore>(), "/Cube")
        .expect("rebuilt cube entity");
    let rebuilt = app
        .world()
        .get::<Mesh3d>(rebuilt_entity)
        .expect("rebuilt cube mesh")
        .0
        .clone();
    assert!(app.world().resource::<Assets<Mesh>>().contains(&rebuilt));
}

#[test]
fn loads_empty_stage_with_default_prim() {
    let stage = usd_support::open_fixture_stage("empty.usda");
    assert_eq!(
        stage
            .stage_metadata("defaultPrim")
            .expect("defaultPrim metadata"),
        Some(openusd::vt::Value::Token("World".into()))
    );
    assert!(!stage.layer_stack().is_empty());

    let mut app = App::new();
    app.add_plugins(LiveStagePlugin);
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();

    let state = app
        .world()
        .resource::<crate::live::ProgressiveProjectionState>();
    assert_eq!(state.readiness(), ProjectionReadiness::Ready);
    assert!(
        app.world()
            .resource::<PrimEntities>()
            .entity(app.world().resource::<PathStore>(), "/World")
            .is_some()
    );
}
