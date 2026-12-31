use std::time::Duration;

use bevy::prelude::*;
use openusd::usd::Stage;
use usd_bevy::{LiveStage, LiveStagePlugin, ProjectionBudget, ProjectionReadiness, UsdPlugin};

use super::UsdStageTime;
pub(crate) use super::systems::tick_stage_time;

fn asset_path(name: &str) -> std::path::PathBuf {
    usd_support::resolve_asset_path(&format!("external/{name}"))
}

fn stage_path(name: &str) -> std::path::PathBuf {
    usd_support::resolve_fixture_path(name)
}

fn playback_app() -> App {
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .add_plugins(bevy::transform::TransformPlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>()
        .insert_resource(ProjectionBudget::unlimited())
        .insert_resource(Time::<()>::default())
        .init_resource::<UsdStageTime>()
        .add_systems(
            Update,
            tick_stage_time
                .after(usd_bevy::LiveStageSet::Reconcile)
                .before(usd_bevy::LiveStageSet::Animation),
        );
    app
}

fn open_stage(path: &std::path::Path) -> Stage {
    Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path.to_str().expect("fixture path is valid"))
        .expect("stage opens")
}

fn settle(app: &mut App) {
    for _ in 0..512 {
        app.update();
        if app
            .world()
            .resource::<usd_bevy::ProgressiveProjectionState>()
            .readiness()
            == ProjectionReadiness::Ready
        {
            return;
        }
    }
    panic!("projection did not settle");
}

fn replace_stage(app: &mut App, stage: Stage) {
    app.world_mut()
        .get_non_send_mut::<LiveStage>()
        .expect("live stage")
        .replace_stage(stage);
    settle(app);
}

fn animated_transforms(app: &mut App) -> Vec<(String, Transform)> {
    let world = app.world_mut();
    let mut paths = world
        .resource::<usd_bevy::AnimatedPrims>()
        .0
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    paths.sort();
    let map = world.resource::<usd_bevy::PrimEntities>();
    let path_store = world.resource::<usd_bevy::PathStore>();
    let mut output = paths
        .into_iter()
        .filter_map(|path| {
            let entity = map.entity(path_store, &path)?;
            Some((path, *world.get::<Transform>(entity)?))
        })
        .collect::<Vec<_>>();
    let mut query = world.query::<(&usd_bevy::route::skel::UsdJoint, &Transform)>();
    output.extend(
        query
            .iter(world)
            .map(|(joint, transform)| (format!("joint:{}", joint.path), *transform)),
    );
    output
}

#[test]
fn hummingbird_replacement_resets_and_restarts_real_playback() {
    let mut app = playback_app();
    app.world_mut()
        .insert_non_send(LiveStage::new(open_stage(&asset_path("hummingbird.usdz"))));
    settle(&mut app);

    let (start, end, fps) = {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        (
            live.stage.start_time_code(),
            live.stage.end_time_code(),
            live.stage.time_codes_per_second(),
        )
    };
    assert!(
        end > start,
        "Hummingbird must expose an authored time range"
    );
    assert!(fps > 0.0);
    assert!(
        !app.world()
            .resource::<usd_bevy::AnimatedPrims>()
            .0
            .is_empty()
    );

    let initial_current = app.world().resource::<usd_bevy::StageTime>().current;
    assert!(app.world().resource::<UsdStageTime>().playing);
    app.world_mut()
        .resource_mut::<Time>()
        .advance_by(Duration::from_millis(100));
    app.update();
    assert_ne!(
        app.world().resource::<usd_bevy::StageTime>().current,
        initial_current,
        "real playback must advance StageTime"
    );

    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        clock.playing = false;
        clock.seconds = 0.0;
    }
    app.update();
    let at_start = animated_transforms(&mut app);
    assert!(
        !at_start.is_empty(),
        "animated Hummingbird transforms exist"
    );
    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        clock.seconds = (end - start) / fps / 2.0;
    }
    app.update();
    let at_mid = animated_transforms(&mut app);
    let changing_path = at_start.iter().find_map(|(path, start_transform)| {
        at_mid
            .iter()
            .find(|(mid_path, _)| mid_path == path)
            .and_then(|(_, mid_transform)| {
                (start_transform != mid_transform).then_some(path.as_str())
            })
    });
    assert!(
        changing_path.is_some(),
        "real Hummingbird animated transforms must change by sample"
    );

    replace_stage(&mut app, open_stage(&stage_path("hierarchy.usda")));
    assert!(
        app.world()
            .resource::<usd_bevy::AnimatedPrims>()
            .0
            .is_empty()
    );
    assert!(!app.world().resource::<UsdStageTime>().playing);
    assert_eq!(
        app.world().resource::<usd_bevy::StageTime>().current,
        open_stage(&stage_path("hierarchy.usda")).start_time_code()
    );

    replace_stage(&mut app, open_stage(&asset_path("hummingbird.usdz")));
    assert!(
        !app.world()
            .resource::<usd_bevy::AnimatedPrims>()
            .0
            .is_empty()
    );
    assert!(app.world().resource::<UsdStageTime>().playing);
    let before_restart = app.world().resource::<usd_bevy::StageTime>().current;
    app.world_mut()
        .resource_mut::<Time>()
        .advance_by(Duration::from_millis(100));
    app.update();
    assert_ne!(
        app.world().resource::<usd_bevy::StageTime>().current,
        before_restart,
        "Hummingbird playback must restart after static replacement"
    );
}

#[test]
fn canonical_playback_starts_at_the_candidate_time_before_ticking() {
    let mut app = playback_app();
    let path = usd_support::resolve_asset_path("anim_test_simple.usda");
    let stage = LiveStage::new(open_stage(&path));
    let identity = stage.stage_identity();
    let domain = crate::cache::scene::payload::SceneTimelineDomain::from_stage(&stage.stage, true)
        .expect("effective timeline domain");
    app.world_mut().insert_non_send(stage);
    let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
    clock.reset_for_stage(Some(identity));
    clock.prepare_domain_preview(Some(domain));
    app.world_mut()
        .resource_mut::<Time>()
        .advance_by(Duration::from_millis(100));

    settle(&mut app);

    assert!(app.world().resource::<UsdStageTime>().playing);
    assert_eq!(
        app.world().resource::<usd_bevy::StageTime>().current,
        domain.start_time_code,
        "the first canonical sample uses the candidate time",
    );
    app.update();
    assert!(app.world().resource::<usd_bevy::StageTime>().current > domain.start_time_code);
}

#[test]
fn cached_handoff_preserves_paused_nonzero_playhead() {
    let mut app = playback_app();
    let path = usd_support::resolve_asset_path("anim_test_simple.usda");
    let stage = LiveStage::new(open_stage(&path));
    let identity = stage.stage_identity();
    let domain = crate::cache::scene::payload::SceneTimelineDomain::from_stage(&stage.stage, true)
        .expect("effective timeline domain");
    let mut candidate = UsdStageTime::default();
    candidate.prepare_domain_preview(Some(domain));
    candidate.playback_readiness = viewport_protocol::TimelinePlaybackReadiness::CachedReady;
    candidate.seconds = candidate.duration_seconds() * 0.5;
    candidate.playing = false;
    let expected = candidate.current_time_code();
    app.world_mut().insert_non_send(stage);
    app.world_mut()
        .resource_mut::<UsdStageTime>()
        .prepare_cached_handoff(candidate, Some(identity));
    settle(&mut app);
    assert_eq!(
        app.world().resource::<usd_bevy::StageTime>().current,
        expected
    );
    assert!(!app.world().resource::<UsdStageTime>().playing);
    assert_eq!(
        app.world().resource::<UsdStageTime>().playback_readiness,
        viewport_protocol::TimelinePlaybackReadiness::CanonicalReady
    );
}

fn bridge_playback_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::input::InputPlugin,
        bevy::asset::AssetPlugin::default(),
        bevy::transform::TransformPlugin,
    ));
    app.init_resource::<Assets<Shader>>();
    app.init_resource::<Assets<Mesh>>();
    app.init_resource::<Assets<Image>>();
    app.init_resource::<Assets<StandardMaterial>>();
    app.init_resource::<Assets<bevy::mesh::skinning::SkinnedMeshInverseBindposes>>();
    app.init_resource::<Assets<crate::viewport::rendering::scene::SectionClipMaterial>>();
    let config = crate::app::composition::GenericViewportConfig {
        asset_path: String::new(),
        asset_root: std::path::PathBuf::from("assets"),
        fps: 60,
        benchmark_mesh_profile: false,
        skip_initial_stage_load: true,
    };
    crate::app::composition::configure_generic_viewport_core(&mut app, &config);
    app.add_plugins(crate::api::ViewportBridgePlugin);
    app.insert_resource(ProjectionBudget::unlimited());
    app
}

fn joint_world_poses(app: &mut App) -> Vec<(String, Transform, GlobalTransform)> {
    let world = app.world_mut();
    let mut query = world.query::<(
        &usd_bevy::route::skel::UsdJoint,
        &Transform,
        &GlobalTransform,
    )>();
    let mut poses: Vec<_> = query
        .iter(world)
        .map(|(joint, transform, global)| (joint.path.clone(), *transform, *global))
        .collect();
    poses.sort_by(|a, b| a.0.cmp(&b.0));
    poses
}

fn drain_outbox(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    std::iter::from_fn(|| {
        app.world_mut()
            .resource_mut::<crate::api::ViewportEventOutbox>()
            .pop()
    })
    .collect()
}

#[test]
fn paused_viewport_seek_updates_hummingbird_joints_same_frame_and_rejects_invalid_seeks() {
    use viewport_protocol::{TimelinePlaybackReadiness, ViewportCommand, ViewportEvent};

    let mut app = bridge_playback_app();
    app.world_mut()
        .insert_non_send(LiveStage::new(open_stage(&asset_path("hummingbird.usdz"))));
    settle(&mut app);
    app.update();
    let _ = drain_outbox(&mut app);

    let (start, end, fps, duration) = {
        let clock = app.world().resource::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            TimelinePlaybackReadiness::CanonicalReady
        );
        (
            clock.start_time_code,
            clock.end_time_code,
            clock.time_codes_per_second,
            clock.duration_seconds(),
        )
    };
    assert!(duration > 0.0, "hummingbird must expose positive duration");

    let pause_id = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::SetPlayback { playing: false });
    app.update();
    assert!(!app.world().resource::<UsdStageTime>().playing);
    let pause_events = drain_outbox(&mut app);
    assert!(pause_events.iter().any(|env| {
        env.request_id.as_deref() == Some(pause_id.as_str())
            && matches!(
                env.event,
                ViewportEvent::TimelineChanged { ref timeline } if !timeline.playing
            )
    }));

    let seek_start_id = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek { seconds: 0.0 });
    app.update();
    assert_eq!(app.world().resource::<UsdStageTime>().seconds, 0.0);
    assert!(
        (app.world().resource::<usd_bevy::StageTime>().current - start).abs() < 1e-6,
        "paused seek to start must update StageTime on the same frame"
    );
    let start_events = drain_outbox(&mut app);
    assert!(start_events.iter().any(|env| {
        env.request_id.as_deref() == Some(seek_start_id.as_str())
            && matches!(
                env.event,
                ViewportEvent::TimelineChanged { ref timeline }
                    if (timeline.seconds - 0.0).abs() < 1e-6 && !timeline.playing
            )
    }));
    let poses_at_start = joint_world_poses(&mut app);
    assert!(
        !poses_at_start.is_empty(),
        "hummingbird must spawn usd_bevy::route::skel::UsdJoint entities"
    );

    let mid_seconds = duration * 0.5;
    let expected_mid_tc = start + mid_seconds * fps;
    let seek_mid_id = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek {
            seconds: mid_seconds,
        });
    app.update();
    assert!(!app.world().resource::<UsdStageTime>().playing);
    assert!((app.world().resource::<UsdStageTime>().seconds - mid_seconds).abs() < 1e-6);
    assert!(
        (app.world().resource::<usd_bevy::StageTime>().current - expected_mid_tc).abs() < 1e-6,
        "paused forward seek must update StageTime on the exact same frame"
    );
    let mid_events = drain_outbox(&mut app);
    assert!(mid_events.iter().any(|env| {
        env.request_id.as_deref() == Some(seek_mid_id.as_str())
            && matches!(
                env.event,
                ViewportEvent::TimelineChanged { ref timeline }
                    if (timeline.seconds - mid_seconds).abs() < 1e-6
            )
    }));
    let poses_at_mid = joint_world_poses(&mut app);
    let any_local_changed = poses_at_start
        .iter()
        .zip(poses_at_mid.iter())
        .any(|((_, start_t, _), (_, mid_t, _))| start_t != mid_t);
    let any_global_changed =
        poses_at_start
            .iter()
            .zip(poses_at_mid.iter())
            .any(|((_, _, start_g), (_, _, mid_g))| {
                start_g.translation().distance(mid_g.translation()) > 1e-4
            });
    assert!(
        any_local_changed && any_global_changed,
        "paused forward seek must resample joint local and propagated global transforms on the same frame"
    );

    let _ = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek { seconds: 0.0 });
    app.update();
    assert!(
        (app.world().resource::<usd_bevy::StageTime>().current - start).abs() < 1e-6,
        "paused backward seek must return StageTime to start on the same frame"
    );
    let poses_returned = joint_world_poses(&mut app);
    let max_drift = poses_at_start
        .iter()
        .zip(poses_returned.iter())
        .map(|((_, _, start_g), (_, _, back_g))| {
            start_g.translation().distance(back_g.translation())
        })
        .fold(0.0_f32, f32::max);
    assert!(
        max_drift < 1e-4,
        "paused backward seek to 0.0 must restore start pose (max_drift={max_drift})"
    );
    let _ = drain_outbox(&mut app);

    let _ = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek {
            seconds: duration + 25.0,
        });
    app.update();
    assert!((app.world().resource::<UsdStageTime>().seconds - duration).abs() < 1e-6);
    assert!((app.world().resource::<usd_bevy::StageTime>().current - end).abs() < 1e-6);
    let _ = drain_outbox(&mut app);

    let _ = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek { seconds: -4.0 });
    app.update();
    assert_eq!(app.world().resource::<UsdStageTime>().seconds, 0.0);
    let _ = drain_outbox(&mut app);

    let nan_id = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek { seconds: f64::NAN });
    let inf_id = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek {
            seconds: f64::INFINITY,
        });
    app.update();
    let invalid_events = drain_outbox(&mut app);
    assert!(invalid_events.iter().any(|env| {
        env.request_id.as_deref() == Some(nan_id.as_str())
            && matches!(env.event, ViewportEvent::CommandRejected { .. })
    }));
    assert!(invalid_events.iter().any(|env| {
        env.request_id.as_deref() == Some(inf_id.as_str())
            && matches!(env.event, ViewportEvent::CommandRejected { .. })
    }));
    assert_eq!(app.world().resource::<UsdStageTime>().seconds, 0.0);

    let mut static_app = bridge_playback_app();
    static_app
        .world_mut()
        .insert_non_send(LiveStage::new(open_stage(&stage_path("hierarchy.usda"))));
    settle(&mut static_app);
    static_app.update();
    let _ = drain_outbox(&mut static_app);
    assert_eq!(
        static_app
            .world()
            .resource::<UsdStageTime>()
            .playback_readiness,
        TimelinePlaybackReadiness::NoPlayableAnimation
    );
    let static_seek_id = static_app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(ViewportCommand::Seek { seconds: 0.5 });
    static_app.update();
    let static_events = drain_outbox(&mut static_app);
    assert!(static_events.iter().any(|env| {
        env.request_id.as_deref() == Some(static_seek_id.as_str())
            && matches!(env.event, ViewportEvent::CommandRejected { .. })
    }));
}

#[test]
fn static_transform_edit_skips_full_time_sample_rescan_and_preserves_playback_state() {
    let mut app = playback_app();
    app.world_mut()
        .insert_non_send(LiveStage::new(open_stage(&stage_path("hierarchy.usda"))));
    settle(&mut app);

    let gen_before = app
        .world()
        .get_non_send::<LiveStage>()
        .expect("live stage")
        .authoring_generation()
        .0;
    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        assert!(clock.initialized);
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::NoPlayableAnimation
        );
        assert!(!clock.playing);
        // Sentinel distinguishes skipping `inspect_stage_time_metadata` from a full rescan.
        clock.start_time_code = 123.0;
    }

    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(3.0, 4.0, 5.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/ChildA", &moved)
            .expect("author static transform");
    }

    app.update();

    let gen_after = app
        .world()
        .get_non_send::<LiveStage>()
        .expect("live stage")
        .authoring_generation()
        .0;
    assert!(gen_after > gen_before);
    {
        let clock = app.world().resource::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::NoPlayableAnimation
        );
        assert!(!clock.playing);
        assert_eq!(
            clock.observed_stage_range().map(|range| range.4),
            Some(gen_after),
            "static transform edit must advance observed_stage_range"
        );
        assert_eq!(
            clock.start_time_code, 123.0,
            "pure static transform edit must skip full inspect_stage_time_metadata rescan"
        );
    }

    // Authoring stage startTimeCode/endTimeCode must still trigger a full metadata update.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .set_start_time_code(2.0)
            .expect("author startTimeCode");
        live.stage
            .set_end_time_code(26.0)
            .expect("author endTimeCode");
    }
    app.update();

    let clock = app.world().resource::<UsdStageTime>();
    assert_eq!(
        clock.start_time_code, 2.0,
        "authoring stage time range must update UsdStageTime"
    );
}

#[test]
fn authoring_time_samples_on_static_prim_still_rescans_stage_time_metadata() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
)

def Xform "World"
{
    def Xform "ExistingAnim"
    {
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            10: (1, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "StaticBox"
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;
    let stage = usd_bevy::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("stage opens");
    let mut app = playback_app();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    settle(&mut app);

    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::CanonicalReady
        );
        assert!(clock.playing);
        assert_eq!(clock.start_time_code, 0.0);
        assert_eq!(clock.end_time_code, 10.0);
        // Sentinel distinguishes skipping `inspect_stage_time_metadata` from a full rescan.
        clock.end_time_code = 77.0;
    }

    // Pure static property edit on StaticBox skips full rescan and keeps playback active.
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(1.0, 2.0, 3.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/StaticBox", &moved)
            .expect("author static transform");
    }
    app.update();
    {
        let clock = app.world().resource::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::CanonicalReady
        );
        assert!(clock.playing);
        assert_eq!(
            clock.end_time_code, 77.0,
            "static transform edit on unrelated prim must skip full rescan"
        );
    }

    // Authoring new timeSamples on StaticBox must bypass fast path and expand inferred range.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .attribute(openusd::sdf::path("/World/StaticBox.xformOp:translate").expect("attr path"))
            .expect("attribute lookup")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                }),
                openusd::usd::TimeCode::new(0.0),
            )
            .expect("author sample 0")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 20.0,
                }),
                openusd::usd::TimeCode::new(30.0),
            )
            .expect("author sample 30");
    }
    app.update();

    let clock = app.world().resource::<UsdStageTime>();
    assert_eq!(clock.start_time_code, 0.0);
    assert_eq!(
        clock.end_time_code, 30.0,
        "authoring timeSamples on a previously static prim must rescan and update end_time_code"
    );
}

#[test]
fn clearing_sparsely_authored_time_samples_rescans_and_evicts_static_prim() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
)

def Xform "World"
{
    def Xform "ExistingAnim"
    {
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            10: (1, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "StaticBox"
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;
    let stage = usd_bevy::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("stage opens");
    let mut app = playback_app();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    settle(&mut app);

    {
        let clock = app.world().resource::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::CanonicalReady
        );
        assert_eq!(clock.start_time_code, 0.0);
        assert_eq!(clock.end_time_code, 10.0);
    }

    // Sparsely author timeSamples on StaticBox to expand the inferred playback range.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .attribute(openusd::sdf::path("/World/StaticBox.xformOp:translate").expect("attr path"))
            .expect("attribute lookup")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                }),
                openusd::usd::TimeCode::new(0.0),
            )
            .expect("author sample 0")
            .set_at(
                openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                    x: 0.0,
                    y: 0.0,
                    z: 20.0,
                }),
                openusd::usd::TimeCode::new(30.0),
            )
            .expect("author sample 30");
    }
    app.update();
    assert_eq!(app.world().resource::<UsdStageTime>().end_time_code, 30.0);

    // Clearing the sparsely authored timeSamples must trigger a full rescan and restore 10.0.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .attribute(openusd::sdf::path("/World/StaticBox.xformOp:translate").expect("attr path"))
            .expect("attribute lookup")
            .clear()
            .expect("clear attribute time samples");
    }
    app.update();
    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        assert_eq!(clock.start_time_code, 0.0);
        assert_eq!(
            clock.end_time_code, 10.0,
            "clearing sparsely authored timeSamples must rescan and restore end_time_code"
        );
        // Sentinel verifies subsequent static edits on StaticBox resume skipping rescans.
        clock.end_time_code = 77.0;
    }

    // Re-authoring a static default on the cleared attribute must skip rescan (evicted source).
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .attribute(openusd::sdf::path("/World/StaticBox.xformOp:translate").expect("attr path"))
            .expect("attribute lookup")
            .set(openusd::vt::Value::Vec3d(openusd::gf::Vec3d {
                x: 2.0,
                y: 0.0,
                z: 0.0,
            }))
            .expect("author static translate");
    }
    app.update();
    assert_eq!(
        app.world().resource::<UsdStageTime>().end_time_code,
        77.0,
        "static edit on previously cleared attribute must skip rescan after eviction"
    );

    // Subsequent static transform edit on StaticBox must also skip rescan.
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(4.0, 5.0, 6.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/StaticBox", &moved)
            .expect("author static transform");
    }
    app.update();
    assert_eq!(
        app.world().resource::<UsdStageTime>().end_time_code,
        77.0,
        "static transform edit on StaticBox must skip rescan after timeSamples eviction"
    );
}

#[test]
fn clearing_authored_stage_time_code_range_rescans_inferred_samples() {
    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
    metersPerUnit = 1.0
    startTimeCode = 0
    endTimeCode = 0
)

def Xform "World"
{
    def Xform "ExistingAnim"
    {
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            10: (1, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "StaticBox"
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;
    let stage = usd_bevy::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("stage opens");
    let mut app = playback_app();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    settle(&mut app);

    {
        let clock = app.world().resource::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::NoPlayableAnimation
        );
        assert_eq!(clock.start_time_code, 0.0);
        assert_eq!(clock.end_time_code, 0.0);
        assert!(!clock.playing);
    }

    // Clearing authored startTimeCode/endTimeCode flips has_authored_time_code_range true -> false.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .clear_stage_metadata(openusd::sdf::FieldKey::StartTimeCode.as_str())
            .expect("clear startTimeCode");
        live.stage
            .clear_stage_metadata(openusd::sdf::FieldKey::EndTimeCode.as_str())
            .expect("clear endTimeCode");
    }
    app.update();

    {
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            viewport_protocol::TimelinePlaybackReadiness::CanonicalReady
        );
        assert!(clock.playing);
        assert_eq!(clock.start_time_code, 0.0);
        assert_eq!(
            clock.end_time_code, 10.0,
            "clearing authored start/end time codes must rescan and infer composed sample range"
        );
        clock.end_time_code = 77.0;
    }

    // After rescan populates observed sample sources, a static edit skips rescan cleanly.
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(1.0, 2.0, 3.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/StaticBox", &moved)
            .expect("author static transform");
    }
    app.update();
    assert_eq!(
        app.world().resource::<UsdStageTime>().end_time_code,
        77.0,
        "static transform edit after authored-range clear must skip full rescan"
    );
}
