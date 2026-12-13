use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use bevy::asset::AssetApp;
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::StandardMaterial;
use bevy::prelude::{App, Update, World};
use project_protocol::{ProjectActivationCommand, ProjectStageTarget};
use tempfile::tempdir;
use usd_bevy::{LiveStage, PendingStageChanges, PrimEntities};
use usd_semantic::SemanticConfig;
use viewport_protocol::{
    BimFieldKey, ClassificationLevel, ClassificationRecipe, HierarchySource, SceneAnchor,
    SelectionReadModel,
};
use viewport_streaming::ProjectActivationRequest;

use crate::api::RenderServerInterface;
use crate::api::test_harness::{refresh_active_hierarchy_projection, refresh_scene_anchor_index};
use crate::bim::BimClassificationFieldCatalogueState;
use crate::cache::hydration::ActiveProjectCacheContext;
use crate::project::service::{
    ActiveProjectStage, ProjectStageActivationTarget, ProjectStagePresentationContext,
};
use crate::semantic::viewport::{SemanticSyncState, SemanticWorkingStore, synchronize_live_stage};
use crate::viewport::rendering::scene::{
    ActiveHierarchyProvider, BimClassificationRecipeState, CurrentHierarchyProjection,
    SceneAnchorIndex,
};
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};
use crate::viewport::stage::rehydrate_activation_presentation;
use crate::viewport::stage::{Spawned, StageInfo, StagePresentationContext};
use usd_project::ProjectRoot;

#[path = "cache_first_tests.rs"]
mod cache_first_tests;

#[test]
fn prepared_activation_cannot_commit_when_a_newer_request_is_already_queued() {
    let project_id = usd_project::ProjectId::new_v4();
    let session = viewport_protocol::SessionId::new("queued-newer");
    let target = ProjectStageTarget::ProjectRoot(ProjectRoot::Empty);
    let previous = ProjectActivationCommand::new("previous", 1, project_id, target.clone());
    let next = ProjectActivationCommand::new("next", 2, project_id, target);
    let mut production = ProductionActivationWorld::new();
    assert!(production.admit(&session.0, &previous));
    production
        .world()
        .resource::<RenderServerInterface>()
        .shared()
        .submit_project_activation(ProjectActivationRequest {
            session_id: session.clone(),
            command: next,
        })
        .expect("accept newer activation while owner is occupied");
    let reply = production
        .apply(&session.0, &previous, Ok(None))
        .expect("stale completion reply");
    assert!(matches!(
        reply.result,
        project_protocol::ProjectActivationResult::Failed { .. }
    ));
    assert!(production.active().is_none());
    assert_eq!(
        production
            .world()
            .resource::<StageInfo>()
            .activation_generation,
        0
    );
}

#[test]
fn reload_preserves_terminal_initial_gpu_result_but_fresh_install_resets_it() {
    use crate::viewport::stage::{
        ReloadRequest, StageInstallMode, activate_open_stage_with_cache_context_for_generation,
        clear_active_stage_for_generation, handle_usd_hot_reload,
    };
    use viewport_protocol::InitialGpuProjection;

    let directory = tempdir().expect("activation fixture directory");
    let source = usd_support::resolve_fixture_path("production_activation_bim.usda");
    let path = directory.path().join("reload.usda");
    fs::copy(source, &path).expect("copy activation fixture");
    let mut production = ProductionActivationWorld::new();
    let world = production.app.world_mut();
    world.insert_resource(crate::app::headless::OffscreenTarget {
        image_handle: Default::default(),
        width: 16,
        height: 16,
        generation: 1,
    });
    let install = |world: &mut World| {
        let stage = LiveStage::open_document(&path).expect("open fixture stage");
        activate_open_stage_with_cache_context_for_generation(
            world,
            path.clone(),
            stage,
            None,
            None,
            None,
            None,
            None,
            7,
            StagePresentationContext::default(),
            StageInstallMode::Fresh,
        )
        .expect("install fixture stage");
    };
    install(world);
    assert_eq!(
        world.resource::<StageInfo>().initial_gpu_projection,
        Some(InitialGpuProjection::Pending)
    );
    for result in [
        InitialGpuProjection::Complete,
        InitialGpuProjection::Failed {
            message: "terminal failure".to_owned(),
        },
    ] {
        world.resource_mut::<StageInfo>().initial_gpu_projection = Some(result.clone());
        let previous_session = world.non_send::<LiveStage>().session_id();
        world.insert_resource(ReloadRequest { requested: true });
        handle_usd_hot_reload(world);
        assert_ne!(world.non_send::<LiveStage>().session_id(), previous_session);
        assert_eq!(world.resource::<StageInfo>().activation_generation, 7);
        assert_eq!(
            world.resource::<StageInfo>().initial_gpu_projection,
            Some(result)
        );
    }
    // A genuine new installation must reset, even if a different client
    // uses the same numeric generation.
    install(world);
    assert_eq!(
        world.resource::<StageInfo>().initial_gpu_projection,
        Some(InitialGpuProjection::Pending)
    );
    clear_active_stage_for_generation(world, 8);
    assert_eq!(world.resource::<StageInfo>().initial_gpu_projection, None);
}

pub(crate) struct ProductionActivationWorld {
    app: App,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActivationObservation {
    pub(crate) stage_path: PathBuf,
    pub(crate) generation: u64,
    pub(crate) semantic_snapshot_id: String,
    pub(crate) bim_snapshot_id: String,
    pub(crate) hierarchy_source: HierarchySource,
    pub(crate) hierarchy_nodes: usize,
    pub(crate) property_rows: usize,
}

pub(crate) enum PreviewOutcome {
    PausedHandoff,
    PlayingHandoff,
    Superseded,
}

impl ProductionActivationWorld {
    pub(crate) fn verify_rigid_preview_handoff(
        target: ProjectStageActivationTarget,
        mesh_path: &str,
        expected_pose_at: impl Fn(f64) -> bevy::prelude::Transform,
        outcome: PreviewOutcome,
    ) -> anyhow::Result<()> {
        use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
        use crate::cache::SceneCacheStore;
        use crate::viewport::rendering::offscreen::{OffscreenTarget, new_offscreen_image};
        use crate::viewport::rendering::residency::activation_preview::tests::expire_preview;
        use crate::viewport::rendering::residency::activation_preview::{
            PreparedCachePreview, WarmPreviewMesh, WarmScenePreview,
        };
        use crate::viewport::stage::CandidateReadModel;
        use bevy::asset::Assets;
        use bevy::camera::{Camera, Camera3d, RenderTarget};
        use bevy::mesh::VertexAttributeValues;
        use bevy::prelude::{GlobalTransform, Mesh3d, Time, Transform, Vec3, With};
        use bevy::time::TimeUpdateStrategy;
        use viewport_protocol::{
            SessionId, TimelinePlaybackReadiness, ViewportCommand, ViewportCommandEnvelope,
            ViewportEvent,
        };

        fn assert_pose(actual: &GlobalTransform, expected: &Transform) {
            for point in [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z] {
                assert!(
                    (actual.transform_point(point) - expected.transform_point(point)).length()
                        < 1e-4,
                    "full rigid pose mismatch at {point:?}"
                );
            }
        }

        fn world_mesh_points(
            world: &World,
            mesh: &Mesh3d,
            pose: &GlobalTransform,
        ) -> anyhow::Result<Vec<Vec3>> {
            let asset = world
                .resource::<Assets<Mesh>>()
                .get(&mesh.0)
                .ok_or_else(|| anyhow::anyhow!("missing projected mesh asset"))?;
            let Some(VertexAttributeValues::Float32x3(points)) =
                asset.attribute(Mesh::ATTRIBUTE_POSITION)
            else {
                anyhow::bail!("fixture requires float3 mesh positions");
            };
            anyhow::ensure!(!points.is_empty(), "fixture mesh has no points");
            Ok(points
                .iter()
                .map(|p| pose.transform_point(Vec3::from_array(*p)))
                .collect())
        }

        fn assert_same_points(a: &[Vec3], b: &[Vec3]) {
            assert!(!a.is_empty() && !b.is_empty());
            for (from, to) in [(a, b), (b, a)] {
                for point in from {
                    assert!(
                        to.iter().any(|other| (*point - *other).length() < 1e-4),
                        "missing equivalent world-space point {point:?}"
                    );
                }
            }
        }

        let mut target = target;
        let scene_id = match &target.target {
            ProjectStageTarget::Scene(id) => *id,
            _ => panic!("rigid playback fixture must activate a Scene"),
        };
        let store = SceneCacheStore::new(&target.project_root);
        let (cache, pin) = store
            .load_activation_pinned(scene_id)?
            .expect("qualified scene cache");
        let preview =
            PreparedCachePreview::prepare(&target.project_root, &cache, &mut Some(pin), true)?
                .expect("prepare actual pinned preview meshes");
        assert!(
            preview.has_rigid_playback(),
            "the real preview must admit its rigid sidecar"
        );
        target.scene_cache = Some(cache);
        let mut production = Self::new();
        let bus = production
            .app
            .world()
            .resource::<RenderServerInterface>()
            .shared();
        let (control, _bus, session) =
            crate::app::hosts::native::NativeControl::open_for_authority_test_on(bus);
        let request = ProjectActivationRequest {
            session_id: session.clone(),
            command: ProjectActivationCommand::new(
                "cached-preview",
                2,
                target.project_id,
                target.target.clone(),
            ),
        };
        // Install the real Native controller handshake for the existing
        // production command schedule; the activation-owner and stage checks
        // below remain independent negative controls.
        production
            .app
            .insert_resource(crate::app::hosts::native::NativePresentation);
        production.app.insert_resource(
            crate::viewport::navigation::interaction::NativeInteractionController(control),
        );
        production.app.add_plugins(bevy::transform::TransformPlugin);
        // Keep the command and handoff fixture deterministic even on slow
        // machines; the explicit later tick is the only elapsed time.
        production
            .app
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        let mut command_schedule =
            crate::api::test_harness::cached_playback_command_schedule(&mut production.app);
        assert!(production.admit(&session.0, &request.command));
        let world = production.app.world_mut();
        let image = world
            .resource_mut::<Assets<Image>>()
            .add(new_offscreen_image(16, 16));
        world.insert_resource(OffscreenTarget {
            image_handle: image.clone(),
            width: 16,
            height: 16,
            generation: 1,
        });
        let camera = world
            .spawn((Camera3d::default(), RenderTarget::Image(image.into())))
            .id();

        super::flow::test_support::apply_cached_preview_for_test(world, &request, target, preview);
        assert!(
            world.get_non_send::<LiveStage>().is_none(),
            "preview precedes canonical open"
        );
        assert!(!world.get::<Camera>(camera).unwrap().is_active);
        assert_eq!(
            world
                .resource::<CandidateReadModel>()
                .timeline_clock()
                .playback_readiness,
            TimelinePlaybackReadiness::CachedReady,
        );
        let mut meshes = world.query_filtered::<(&Transform, &Mesh3d), With<WarmPreviewMesh>>();
        let (initial_pose, _) = meshes.single(world)?;
        assert_pose(
            &GlobalTransform::from(*initial_pose),
            &expected_pose_at(0.0),
        );

        // Submit server-stamped commands through the real transport-neutral
        // interface and actual bridge systems. The WebRTC authentication
        // handshake itself is outside this CPU fixture.
        let mut command_number = 0;
        let mut send = |world: &mut World,
                        source: Option<SessionId>,
                        generation: Option<u64>,
                        command: ViewportCommand,
                        accepted: bool| {
            command_number += 1;
            let request_id = format!("preview-command-{command_number}");
            let invalid_time = matches!(&command,
                ViewportCommand::Seek { seconds } if !seconds.is_finite());
            eprintln!("{request_id}: source={source:?}, generation={generation:?}, {command:?}");
            let mut envelope = ViewportCommandEnvelope::new(request_id.clone(), command);
            envelope.source_session = source;
            envelope.stage_generation = generation;
            let queued = if invalid_time {
                // Transport validation may reject this even earlier; also
                // prove the backend evaluator gate fails closed.
                envelope
            } else {
                let interface = world.resource::<RenderServerInterface>().shared();
                interface
                    .submit_viewport_command(envelope)
                    .expect("queue viewport command");
                interface
                    .pop_viewport_command()
                    .expect("drain viewport command")
            };
            world.resource_mut::<ViewportCommandInbox>().push(queued);
            command_schedule.run(world);
            let event = world
                .resource_mut::<ViewportEventOutbox>()
                .take_published()
                .into_iter()
                .find(|event| event.request_id.as_deref() == Some(request_id.as_str()))
                .expect("correlated command result");
            if accepted {
                let ViewportEvent::TimelineChanged { timeline } = event.event else {
                    panic!(
                        "expected timeline update for {request_id}: {:?}",
                        event.event
                    );
                };
                assert_eq!(
                    timeline,
                    world
                        .resource::<CandidateReadModel>()
                        .timeline_clock()
                        .read_model()
                );
                eprintln!(
                    "{request_id}: accepted at {}s, playing={}",
                    timeline.seconds, timeline.playing
                );
            } else {
                let ViewportEvent::CommandRejected { reason, .. } = event.event else {
                    panic!("expected rejection for {request_id}: {:?}", event.event);
                };
                eprintln!("{request_id}: rejected, {reason}");
            }
        };

        let retained_clock = world
            .resource::<crate::animation::UsdStageTime>()
            .read_model();
        send(
            world,
            Some(session.clone()),
            Some(2),
            ViewportCommand::SetPlayback { playing: true },
            true,
        );
        send(
            world,
            Some(session.clone()),
            Some(2),
            ViewportCommand::SetPlayback { playing: false },
            true,
        );
        let paused = world
            .resource::<CandidateReadModel>()
            .timeline_clock()
            .read_model();
        assert!(!paused.playing);
        for (source, generation) in [
            (Some(SessionId::new("other-session")), Some(2)),
            (Some(session.clone()), Some(1)),
            (Some(session.clone()), None),
            (None, Some(2)),
        ] {
            send(
                world,
                source,
                generation,
                ViewportCommand::Seek { seconds: 0.25 },
                false,
            );
            assert_eq!(
                world
                    .resource::<CandidateReadModel>()
                    .timeline_clock()
                    .read_model(),
                paused
            );
        }
        send(
            world,
            Some(session.clone()),
            Some(2),
            ViewportCommand::Seek { seconds: f64::NAN },
            false,
        );
        assert_eq!(
            world
                .resource::<CandidateReadModel>()
                .timeline_clock()
                .read_model(),
            paused
        );
        let seconds = 1.5;
        let duration = world
            .resource::<CandidateReadModel>()
            .timeline_clock()
            .duration_seconds();
        for position in [seconds, duration, 0.0, seconds] {
            send(
                world,
                Some(session.clone()),
                Some(2),
                ViewportCommand::Seek { seconds: position },
                true,
            );
            assert_eq!(
                world
                    .resource::<CandidateReadModel>()
                    .timeline_clock()
                    .seconds,
                position
            );
            WarmScenePreview::update_cached_playback(world);
            let (pose, _) = meshes.single(world)?;
            assert_pose(&GlobalTransform::from(*pose), &expected_pose_at(position));
        }
        let playing = !matches!(outcome, PreviewOutcome::PausedHandoff);
        if playing {
            send(
                world,
                Some(session.clone()),
                Some(2),
                ViewportCommand::Seek {
                    seconds: duration - 0.125,
                },
                true,
            );
            send(
                world,
                Some(session.clone()),
                Some(2),
                ViewportCommand::SetPlayback { playing: true },
                true,
            );
            world
                .resource_mut::<Time>()
                .advance_by(Duration::from_millis(250));
            WarmScenePreview::update_cached_playback(world);
            let wrapped = world
                .resource::<CandidateReadModel>()
                .timeline_clock()
                .seconds;
            assert_eq!(wrapped, 0.125, "playing preview must wrap its clock");
            let (pose, _) = meshes.single(world)?;
            assert_pose(&GlobalTransform::from(*pose), &expected_pose_at(wrapped));
            world.resource_mut::<Time>().advance_by(Duration::ZERO);
            send(
                world,
                Some(session.clone()),
                Some(2),
                ViewportCommand::Seek { seconds },
                true,
            );
            eprintln!("cached loop: {}s + 0.25s -> {wrapped}s", duration - 0.125);
        }
        assert_eq!(
            world
                .resource::<crate::animation::UsdStageTime>()
                .read_model(),
            retained_clock
        );
        WarmScenePreview::update_cached_playback(world);
        let stage_time = world
            .resource::<CandidateReadModel>()
            .timeline_clock()
            .current_time_code();
        let (actual, mesh) = meshes.single(world)?;
        let pose = GlobalTransform::from(*actual);
        let expected = expected_pose_at(seconds);
        assert_pose(&pose, &expected);
        let preview_points = world_mesh_points(world, mesh, &pose)?;
        let authored_points =
            [Vec3::ZERO, Vec3::X, Vec3::Y].map(|point| expected.transform_point(point));
        assert_same_points(&preview_points, &authored_points);
        assert!(world.get_non_send::<LiveStage>().is_none());

        if matches!(outcome, PreviewOutcome::Superseded) {
            let newer = ProjectActivationCommand::new(
                "newer-preview",
                3,
                request.command.project_id,
                request.command.target.clone(),
            );
            world
                .resource::<RenderServerInterface>()
                .shared()
                .submit_project_activation(ProjectActivationRequest {
                    session_id: session.clone(),
                    command: newer,
                })
                .expect("queue superseding activation");
            super::flow::test_support::continue_deferred_stage_activation_for_test(world);
            assert!(!world.contains_resource::<WarmScenePreview>());
            assert!(!world.contains_resource::<CandidateReadModel>());
            assert!(meshes.iter(world).next().is_none());
            assert!(world.get::<Camera>(camera).unwrap().is_active);
            assert!(world.get_non_send::<LiveStage>().is_none());
            send(
                world,
                Some(session),
                Some(2),
                ViewportCommand::Seek { seconds: 0.25 },
                false,
            );
            assert_eq!(
                world
                    .resource::<crate::animation::UsdStageTime>()
                    .read_model(),
                retained_clock
            );
            eprintln!(
                "cached generation 2 retired by generation 3: previous preview removed, stale seek rejected"
            );
            return Ok(());
        }
        expire_preview(world);
        super::flow::test_support::continue_deferred_stage_activation_for_test(world);
        super::flow::test_support::continue_deferred_stage_activation_for_test(world);
        assert!(world.get_resource::<WarmScenePreview>().is_none());
        assert!(world.get::<Camera>(camera).unwrap().is_active);
        assert!(meshes.iter(world).next().is_none());
        assert_eq!(world.resource::<usd_bevy::StageTime>().current, stage_time);
        assert!(matches!(
            production
                .take_activation_reply(&session.0)
                .expect("canonical activation reply")
                .result,
            project_protocol::ProjectActivationResult::Activated { .. },
        ));
        for _ in 0..64 {
            production.update();
            if production
                .world()
                .resource::<crate::animation::UsdStageTime>()
                .initialized
            {
                break;
            }
        }
        production.update();
        let world = production.app.world_mut();
        let clock = world.resource::<crate::animation::UsdStageTime>();
        assert_eq!(
            clock.playback_readiness,
            TimelinePlaybackReadiness::CanonicalReady
        );
        assert_eq!(clock.seconds, seconds);
        assert_eq!(clock.playing, playing);
        let mut prims = world.query::<(&usd_bevy::UsdPrimRef, &GlobalTransform, &Mesh3d)>();
        let (_, transform, mesh) = prims
            .iter(world)
            .find(|(prim, _, _)| prim.path == mesh_path)
            .expect("native mesh interactive at the handed-off time");
        assert_pose(transform, &expected);
        let native_points = world_mesh_points(world, mesh, transform)?;
        assert_same_points(&native_points, &preview_points);
        eprintln!(
            "handoff at {seconds}s / time code {stage_time}, playing={playing}: authored={authored_points:?}, preview={preview_points:?}, canonical={native_points:?}"
        );
        if playing {
            production
                .app
                .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
                    125,
                )));
            production.update();
            let continued = production
                .world()
                .resource::<crate::animation::UsdStageTime>()
                .seconds;
            assert_eq!(
                continued,
                seconds + 0.125,
                "canonical playback must advance once after the first handed-off sample"
            );
            assert!(!production.world().contains_resource::<WarmScenePreview>());
            eprintln!("canonical playback advanced to {continued}s");
        }
        Ok(())
    }

    pub(crate) fn new() -> Self {
        let recipe = ClassificationRecipe::new(vec![ClassificationLevel::new(
            "category",
            BimFieldKey::Category,
        )]);
        let mut provider = ActiveHierarchyProvider::default();
        provider.set(HierarchySource::BimClassification, Some(recipe));
        let mut app = App::new();
        app.add_plugins(bevy::MinimalPlugins)
            .add_plugins(bevy::asset::AssetPlugin::default())
            .add_plugins(usd_bevy::UsdPlugin)
            .add_plugins(usd_bevy::LiveStagePlugin)
            .init_asset::<Mesh>()
            .init_asset::<Image>()
            .init_asset::<StandardMaterial>()
            .init_asset::<bevy::mesh::skinning::SkinnedMeshInverseBindposes>()
            .insert_resource(usd_bevy::ProjectionBudget::bounded(
                32,
                Duration::from_millis(8),
            ))
            .insert_resource(provider)
            .init_resource::<BimClassificationRecipeState>()
            .init_resource::<CurrentHierarchyProjection>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<BimClassificationFieldCatalogueState>()
            .init_resource::<crate::animation::UsdStageTime>()
            .insert_resource(SemanticSyncState::with_config(
                SemanticConfig::for_nvidia_revit_connector(),
            ))
            .insert_resource(SemanticWorkingStore::default())
            .insert_resource(PendingStageChanges::default())
            .insert_resource(PrimEntities::default())
            .insert_resource(SelectedTargets::default())
            .insert_resource(SelectedPrim::default())
            .insert_resource(Spawned::default())
            .insert_resource(StageInfo::default())
            .insert_resource(StagePresentationContext::default())
            .insert_resource(RenderServerInterface::default())
            .insert_resource(crate::api::product_stage_lifecycle_hooks())
            .insert_resource(super::ProjectActivationAuthorityRuntime::default())
            .add_systems(
                Update,
                (
                    refresh_scene_anchor_index,
                    synchronize_live_stage,
                    rehydrate_activation_presentation,
                    refresh_active_hierarchy_projection,
                )
                    .chain()
                    .after(usd_bevy::LiveStageSet::Presentation),
            );
        app.add_systems(
            Update,
            crate::animation::tests::tick_stage_time.after(usd_bevy::LiveStageSet::Presentation),
        );
        app.add_systems(
            Update,
            super::flow::test_support::continue_deferred_stage_activation_for_test,
        );
        Self { app }
    }

    pub(crate) fn admit(&mut self, session_id: &str, command: &ProjectActivationCommand) -> bool {
        super::test_support::observe_project_activation_for_test(
            self.app.world_mut(),
            session_id,
            command,
        )
    }

    pub(crate) fn apply(
        &mut self,
        session_id: &str,
        command: &ProjectActivationCommand,
        target: Result<Option<ProjectStageActivationTarget>, String>,
    ) -> Option<project_protocol::ProjectActivationReply> {
        let request = ProjectActivationRequest {
            session_id: viewport_protocol::SessionId::new(session_id),
            command: command.clone(),
        };
        super::flow::test_support::apply_prepared_activation_for_test(
            self.app.world_mut(),
            &request,
            target,
        )
    }

    pub(crate) fn update(&mut self) {
        self.app.update();
    }

    pub(crate) fn take_activation_reply(
        &self,
        session_id: &str,
    ) -> Option<project_protocol::ProjectActivationReply> {
        self.world()
            .resource::<RenderServerInterface>()
            .shared()
            .take_project_activation_result(&viewport_protocol::SessionId::new(session_id))
            .map(|result| result.reply)
    }

    pub(crate) fn mark_cache_rendered_for_test(&mut self) {
        let world = self.app.world_mut();
        let (scene_id, generation) = {
            let gate = world.resource::<crate::viewport::stage::CachePresentationGate>();
            (gate.scene_id.clone(), gate.generation)
        };
        world
            .resource_mut::<crate::viewport::stage::CachePresentationGate>()
            .observe_rendered_frame(scene_id, generation);
    }

    pub(crate) fn replace_selection(&mut self, target: SceneAnchor) {
        self.app
            .world_mut()
            .resource_mut::<SelectedTargets>()
            .replace(SelectionReadModel {
                targets: vec![target.clone()],
                primary: Some(target),
            })
            .expect("production test selection is valid");
    }

    pub(crate) fn world(&self) -> &World {
        self.app.world()
    }

    pub(crate) fn active(&self) -> Option<ActiveProjectStage> {
        self.world()
            .resource::<super::ProjectActivationAuthorityRuntime>()
            .0
            .active()
            .cloned()
    }

    fn assert_empty_activation(
        &self,
        project_id: usd_project::ProjectId,
        target: ProjectStageTarget,
    ) {
        let world = self.world();
        assert!(world.get_non_send::<LiveStage>().is_none());
        assert!(world.get_resource::<ActiveProjectCacheContext>().is_none());
        let stage_info = world.resource::<StageInfo>();
        assert_eq!(stage_info.activation_generation, 4);
        assert!(stage_info.path.is_empty());
        let semantic = world.resource::<SemanticSyncState>();
        assert!(semantic.snapshot().is_none());
        assert!(semantic.shared_bim_index().is_none());
        assert!(
            world
                .resource::<CurrentHierarchyProjection>()
                .snapshot()
                .nodes
                .is_empty()
        );
        assert_eq!(
            self.active(),
            Some(ActiveProjectStage {
                project_id,
                target,
                generation: 4,
            })
        );
    }

    pub(crate) fn observe(
        &self,
        path: &Path,
        generation: u64,
    ) -> Result<ActivationObservation, String> {
        let live = self
            .world()
            .get_non_send::<LiveStage>()
            .ok_or_else(|| "production activation did not install LiveStage".to_owned())?;
        let expected_path = fs::canonicalize(path).map_err(|error| error.to_string())?;
        if live.stage.root_layer().identifier() != expected_path.to_string_lossy() {
            return Err("LiveStage path does not match the prepared target".to_owned());
        }
        let info = self.world().resource::<StageInfo>();
        if info.activation_generation != generation || info.path != path.to_string_lossy() {
            return Err("StageInfo does not match the active generation".to_owned());
        }
        let semantic = self.world().resource::<SemanticSyncState>();
        let semantic_snapshot_id = semantic
            .snapshot()
            .map(|snapshot| snapshot.snapshot_id.0.clone())
            .ok_or_else(|| "semantic snapshot is missing after activation".to_owned())?;
        let bim_snapshot_id = semantic
            .shared_bim_index()
            .map(|index| index.snapshot_id.0.clone())
            .ok_or_else(|| "BIM index is missing after activation".to_owned())?;
        let projection = self.world().resource::<CurrentHierarchyProjection>();
        if self.world().resource::<ActiveHierarchyProvider>().source()
            != HierarchySource::BimClassification
            || projection.source() != HierarchySource::BimClassification
        {
            return Err("hierarchy provider did not publish the BIM projection".to_owned());
        }
        let hierarchy_nodes = projection.snapshot().nodes.len();
        if hierarchy_nodes == 0 {
            return Err("hierarchy projection is empty after activation".to_owned());
        }
        let selection = self.world().resource::<SelectedTargets>();
        if selection.0.targets.is_empty() {
            return Err("retained selection was not rehydrated after activation".to_owned());
        }
        let snapshot = semantic
            .snapshot()
            .expect("semantic snapshot checked above");
        let bim_index = semantic
            .shared_bim_index()
            .expect("BIM index checked above");
        let properties = crate::bim::BimReadService::with_index(snapshot, bim_index)
            .read_properties(
                &selection.0,
                selection.revision(),
                crate::bim::BimReadPolicy {
                    allow_value_edit: true,
                },
            )
            .map_err(|error| {
                format!("BIM property service could not read retained selection: {error}")
            })?;
        let property_rows = properties
            .groups
            .iter()
            .map(|group| group.properties.len())
            .sum();
        if property_rows == 0 {
            return Err("retained BIM selection has no readable properties".to_owned());
        }
        Ok(ActivationObservation {
            stage_path: path.to_path_buf(),
            generation,
            semantic_snapshot_id,
            bim_snapshot_id,
            hierarchy_source: projection.source(),
            hierarchy_nodes,
            property_rows,
        })
    }
}

#[test]
fn production_activation_keeps_live_semantic_bim_and_provider_state_coherent() {
    let directory = tempdir().expect("activation fixture directory");
    let source = usd_support::resolve_fixture_path("production_activation_bim.usda");
    let mut paths = Vec::new();
    for generation in 1..=3 {
        let path = directory.path().join(format!("stage-{generation}.usda"));
        fs::copy(&source, &path).expect("copy activation fixture");
        paths.push(path);
    }

    let mut production = ProductionActivationWorld::new();
    production.replace_selection(SceneAnchor::active_session("/World/Wall"));

    let project_id = usd_project::ProjectId::new_v4();
    let mut commands = Vec::new();
    let mut stale_completion = None;
    let mut latest_target = None;
    for (index, path) in paths.into_iter().enumerate() {
        let generation = index as u64 + 1;
        let scene_id = usd_project::SceneId::new_v4();
        let command = ProjectActivationCommand::new(
            format!("production-activation-{generation}"),
            generation,
            project_id,
            ProjectStageTarget::Scene(scene_id),
        );
        assert!(production.admit("production-session", &command));
        let target = ProjectStageActivationTarget {
            project_id,
            target: command.target.clone(),
            project_root: directory.path().to_path_buf(),
            path,
            archive_paths: Vec::new(),
            cache_identity: None,
            scene_cache: None,
            presentation: ProjectStagePresentationContext::default(),
        };
        if index == 1 {
            stale_completion = Some((command.clone(), target.clone()));
        }
        latest_target = Some(target.clone());
        let reply = production
            .apply("production-session", &command, Ok(Some(target.clone())))
            .expect("uncached activation replies in the same update");
        assert!(matches!(
            reply.result,
            project_protocol::ProjectActivationResult::Activated { .. }
        ));
        production.update();
        let observation = production
            .observe(&target.path, generation)
            .expect("production resources remain coherent");
        assert_eq!(observation.generation, generation);
        assert_eq!(
            observation.hierarchy_source,
            HierarchySource::BimClassification
        );
        commands.push(command);
    }

    let active = production.active().expect("active authority");
    assert_eq!(
        active,
        ActiveProjectStage {
            project_id,
            target: commands[2].target.clone(),
            generation: 3,
        }
    );
    let (stale_command, stale_target) = stale_completion.expect("stale completion");
    let latest_target = latest_target.expect("latest target");
    let before_stale = production
        .observe(&latest_target.path, 3)
        .expect("generation 3 resources before stale completion");
    let reply = production
        .apply("production-session", &stale_command, Ok(Some(stale_target)))
        .expect("stale activation replies in the same update");
    assert!(matches!(
        reply.result,
        project_protocol::ProjectActivationResult::Failed { .. }
    ));
    let after_stale = production
        .observe(&latest_target.path, 3)
        .expect("generation 3 resources after stale completion");
    assert_eq!(before_stale, after_stale);

    let empty = ProjectActivationCommand::new(
        "production-empty",
        4,
        project_id,
        ProjectStageTarget::ProjectRoot(ProjectRoot::Empty),
    );
    assert!(production.admit("production-session", &empty));
    let reply = production
        .apply("production-session", &empty, Ok(None))
        .expect("empty activation replies in the same update");
    assert!(matches!(
        reply.result,
        project_protocol::ProjectActivationResult::Activated { .. }
    ));
    production.assert_empty_activation(project_id, empty.target);
}
