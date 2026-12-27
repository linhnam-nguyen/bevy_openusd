use super::*;
use std::{sync::Arc, thread, time::Duration};

use crate::document::runtime::authority::ProjectRuntimeLiveSummary;
use crate::project::service::ProjectRuntimeAuthority;
use project_protocol::ProjectCommitTarget;

#[test]
fn runtime_lease_rejects_a_synchronous_authoring_generation_change() {
    let stage = openusd::usd::Stage::builder()
        .in_memory("runtime-lease-generation.usda")
        .expect("in-memory stage");
    let live = usd_bevy::LiveStage::new(stage);
    let project_id = usd_project::ProjectId::new_v4();
    let session_id = live.session_id();
    let mut world = World::new();
    world.insert_resource(ProjectRuntimeAuthorityRuntime {
        queue: crate::project::service::ProjectRuntimeAuthorityQueue::default(),
        active_lease: Some(
            super::super::live_stage_runtime::ActiveProjectRuntimeLease {
                project_id,
                lease_id: "lease".to_owned(),
                session_id,
                live_revision: 0,
                expires_at_ms: crate::document::runtime::authority::unix_time_ms() + 60_000,
            },
        ),
    });
    world.insert_non_send(live);
    let live = world
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage");
    assert!(live.try_freeze_authoring());
    usd_bevy::authoring::define_prim(&live.stage, "/ConcurrentEdit", "Xform")
        .expect("author concurrent edit");
    assert!(live.authoring_generation().0 > 0);

    assert!(matches!(
        super::super::live_stage_runtime::runtime_revision_response(
            &world, "request", project_id, "lease", 0
        ),
        ProjectRuntimeResponse::Failed {
            code: project_protocol::ProjectWriteErrorCode::ConcurrentChange,
            ..
        }
    ));
}

#[test]
fn no_active_stage_answers_registered_requests_as_inactive() {
    let directory = tempfile::tempdir().expect("temporary runtime root");
    let project_id = usd_project::ProjectId::new_v4();
    let registry_path = directory.path().join("workspace.json");
    let mut registry =
        crate::project::catalog::workspace_registry::WorkspaceRegistry::load(&registry_path)
            .expect("workspace registry");
    registry
        .register(project_id, directory.path(), None)
        .expect("register project root");
    let queue = Arc::new(
        crate::project::service::ProjectRuntimeAuthorityQueue::with_timeout_and_registry_path(
            Duration::from_millis(250),
            registry_path,
        ),
    );
    let request_queue = queue.clone();
    let root = directory.path().to_path_buf();
    let caller = thread::spawn(move || {
        request_queue.begin_commit(&root, project_id, &ProjectCommitTarget::Project)
    });
    let request_directory = directory
        .path()
        .join(".usdhub/cache/project-runtime-authority/requests");
    for _ in 0..100 {
        if request_directory.is_dir()
            && request_directory
                .read_dir()
                .expect("request directory")
                .filter_map(Result::ok)
                .any(|entry| {
                    entry.path().extension().and_then(|value| value.to_str()) == Some("json")
                })
        {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    let mut world = World::new();
    world.insert_resource(ProjectRuntimeAuthorityRuntime {
        queue: (*queue).clone(),
        active_lease: None,
    });
    consume_project_runtime_authority(&mut world);

    assert!(matches!(caller.join().expect("authority caller"), Ok(None)));
}

#[test]
fn expired_runtime_lease_unfreezes_live_stage() {
    let stage = openusd::usd::Stage::builder()
        .in_memory("expired-runtime-lease.usda")
        .expect("in-memory stage");
    let live = usd_bevy::LiveStage::new(stage);
    let project_id = usd_project::ProjectId::new_v4();
    let session_id = live.session_id();
    let mut world = World::new();
    world.insert_resource(ProjectRuntimeAuthorityRuntime {
        queue: crate::project::service::ProjectRuntimeAuthorityQueue::default(),
        active_lease: Some(
            super::super::live_stage_runtime::ActiveProjectRuntimeLease {
                project_id,
                lease_id: "expired".to_owned(),
                session_id,
                live_revision: 0,
                expires_at_ms: 0,
            },
        ),
    });
    world.insert_non_send(live);
    world
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .try_freeze_authoring();

    super::super::live_stage_runtime::expire_runtime_lease(&mut world);

    assert!(
        !world
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage")
            .is_authoring_frozen()
    );
    assert!(
        world
            .resource::<ProjectRuntimeAuthorityRuntime>()
            .active_lease
            .is_none()
    );
}

fn run_inspect_live_state_round_trip(
    project_name: &str,
    mutate_live: impl FnOnce(&usd_bevy::LiveStage),
) -> (ProjectRuntimeLiveSummary, SceneId, Vec<u8>, Vec<u8>, World) {
    let directory = tempfile::tempdir().expect("temporary runtime root");
    let parent = directory.path().join("projects");
    std::fs::create_dir(&parent).expect("create parent");
    let registry_path = directory.path().join("workspace.json");
    let mut service = crate::project::service::ProjectApplicationService::open(&registry_path)
        .expect("open service");
    let project = service
        .create_project(&parent, project_name)
        .expect("create project");
    let project_root = parent.join(project_name);
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .expect("validated manifest");
    let scene = manifest.scenes().first().expect("root scene");
    let scene_path = crate::project::storage::ProjectStorageLayout::new(&project_root)
        .readable_scene_path(manifest.raw(), scene);
    let disk_before_inspect = std::fs::read(&scene_path).expect("read canonical scene on disk");

    let stage = openusd::usd::Stage::open(scene_path.to_str().expect("utf8 scene path"))
        .expect("open canonical stage");
    let live = usd_bevy::LiveStage::new(stage);
    mutate_live(&live);

    let queue = Arc::new(
        crate::project::service::ProjectRuntimeAuthorityQueue::with_timeout_and_registry_path(
            Duration::from_millis(500),
            registry_path,
        ),
    );
    let request_queue = queue.clone();
    let root = project_root.clone();
    let project_id = project.id;
    let caller = thread::spawn(move || request_queue.inspect_live_state(&root, project_id));
    let request_directory = directory
        .path()
        .join(".usdhub/cache/project-runtime-authority/requests");
    for _ in 0..200 {
        if request_directory.is_dir()
            && request_directory
                .read_dir()
                .expect("request directory")
                .filter_map(Result::ok)
                .any(|entry| {
                    entry.path().extension().and_then(|value| value.to_str()) == Some("json")
                })
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    let mut world = World::new();
    world.insert_resource(ProjectRuntimeAuthorityRuntime {
        queue: (*queue).clone(),
        active_lease: None,
    });
    world.insert_resource(StageHandle {
        path: scene_path.clone(),
        error: None,
    });
    world.insert_non_send(live);
    consume_project_runtime_authority(&mut world);

    let summary = caller
        .join()
        .expect("inspect caller")
        .expect("inspect succeeded")
        .expect("active live summary");
    let disk_after_inspect =
        std::fs::read(&scene_path).expect("read canonical scene after inspect");
    (
        summary,
        scene.id,
        disk_before_inspect,
        disk_after_inspect,
        world,
    )
}

#[test]
fn inspect_live_state_reports_unsaved_edits_without_acquiring_lease() {
    let (summary, scene_id, disk_before, disk_after, world) =
        run_inspect_live_state_round_trip("Live Inspect Project", |live| {
            usd_bevy::authoring::define_prim(&live.stage, "/UnsavedLiveMarker", "Xform")
                .expect("author unsaved edit");
        });
    assert_eq!(summary.scene_id, scene_id);
    assert!(summary.has_unsaved_edits);
    let live_root_bytes = summary
        .root_layer
        .as_deref()
        .expect("dirty live state must include unsaved root_layer snapshot");
    assert_eq!(
        *blake3::hash(live_root_bytes).as_bytes(),
        summary.root_layer_digest,
        "unsaved root_layer snapshot must match root_layer_digest"
    );
    assert!(
        String::from_utf8_lossy(live_root_bytes).contains("UnsavedLiveMarker"),
        "unsaved root_layer snapshot must include live edits"
    );
    assert_eq!(
        disk_after, disk_before,
        "inspect_live_state must never save to disk"
    );
    assert!(
        world
            .resource::<ProjectRuntimeAuthorityRuntime>()
            .active_lease
            .is_none(),
        "read-only inspect_live_state must not acquire a commit lease"
    );
    assert!(
        !world
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage")
            .is_authoring_frozen(),
        "read-only inspect_live_state must not freeze authoring"
    );
}

#[test]
fn finish_commit_clears_editor_history_dirty_state_for_subsequent_inspect() {
    let directory = tempfile::tempdir().expect("temporary runtime root");
    let parent = directory.path().join("projects");
    std::fs::create_dir(&parent).expect("create parent");
    let registry_path = directory.path().join("workspace.json");
    let mut service = crate::project::service::ProjectApplicationService::open(&registry_path)
        .expect("open service");
    let project = service
        .create_project(&parent, "Finish Dirty Clear Project")
        .expect("create project");
    let project_root = parent.join("Finish Dirty Clear Project");
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .expect("validated manifest");
    let scene = manifest.scenes().first().expect("root scene");
    let scene_path = crate::project::storage::ProjectStorageLayout::new(&project_root)
        .readable_scene_path(manifest.raw(), scene);

    let stage = openusd::usd::Stage::open(scene_path.to_str().expect("utf8 scene path"))
        .expect("open canonical stage");
    let live = usd_bevy::LiveStage::new(stage);

    let mut app = bevy::app::App::new();
    let mut schedule = crate::api::test_harness::cached_playback_command_schedule(&mut app);
    app.world_mut()
        .insert_resource(usd_bevy::PrimEntities::default());
    app.world_mut().insert_resource(StageHandle {
        path: scene_path.clone(),
        error: None,
    });
    app.world_mut().insert_non_send(live);

    // Author an edit through the viewport editor command pipeline so
    // EditorHistories.is_dirty becomes true.
    let _ = app
        .world_mut()
        .resource_mut::<crate::api::ViewportCommandInbox>()
        .send(viewport_protocol::ViewportCommand::DefinePrim {
            path: "/SceneRoot/CommittedLiveEdit".to_owned(),
            type_name: "Xform".to_owned(),
        });
    schedule.run(app.world_mut());
    assert!(
        crate::api::owner_document_is_dirty(app.world()),
        "editor history must be dirty after DefinePrim"
    );

    // Persist the edited stage through the canonical save/timeline owner so
    // disk matches the committed live stage, just as scoped_service Phase 4 does.
    let (session_id, live_revision) = {
        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        let expected_preimage =
            crate::project::scene::timeline::capture_canonical_file_digest(&scene_path)
                .expect("scene preimage digest");
        crate::project::scene::timeline::save_scene_with_timelines_atomic(
            &live.stage,
            &project_root,
            manifest.raw(),
            scene.id,
            &scene_path,
            expected_preimage,
        )
        .expect("canonical auto-save succeeds");
        assert!(live.try_freeze_authoring());
        (live.session_id(), live.authoring_generation().0)
    };

    app.world_mut()
        .insert_resource(ProjectRuntimeAuthorityRuntime {
            queue: crate::project::service::ProjectRuntimeAuthorityQueue::default(),
            active_lease: Some(
                super::super::live_stage_runtime::ActiveProjectRuntimeLease {
                    project_id: project.id,
                    lease_id: "finish-lease".to_owned(),
                    session_id,
                    live_revision,
                    expires_at_ms: crate::document::runtime::authority::unix_time_ms() + 60_000,
                },
            ),
        });

    let finish = super::super::live_stage_runtime::runtime_finish_response(
        app.world_mut(),
        "finish-req",
        project.id,
        "finish-lease",
        live_revision,
    );
    assert!(matches!(finish, ProjectRuntimeResponse::Finished { .. }));
    assert!(
        !crate::api::owner_document_is_dirty(app.world()),
        "runtime_finish_response must clear EditorHistories.is_dirty"
    );
    let expected_post_commit_digest =
        crate::project::scene::timeline::capture_canonical_file_digest(&scene_path)
            .expect("post-commit canonical digest");
    let expected_canonical_path = std::fs::canonicalize(&scene_path).expect("canonical scene path");
    assert_eq!(
        app.world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage")
            .canonical_root_baseline(),
        Some((expected_canonical_path, expected_post_commit_digest)),
        "runtime_finish_response must refresh canonical_root_baseline after commit auto-save"
    );

    let inspect = inspect_live_state_response(
        app.world(),
        "inspect-req",
        &project_root,
        &manifest,
        scene.id,
    );
    match inspect {
        ProjectRuntimeResponse::LiveState {
            has_unsaved_edits,
            root_layer,
            ..
        } => {
            assert!(
                !has_unsaved_edits,
                "subsequent inspect_live_state must report has_unsaved_edits == false"
            );
            assert!(
                root_layer.is_none(),
                "clean live state must omit root_layer snapshot payload"
            );
        }
        other => panic!("expected LiveState response, got {other:?}"),
    }
}

#[test]
fn inspect_live_state_omits_root_layer_for_clean_session_over_queue() {
    let (summary, scene_id, disk_before, disk_after, _world) =
        run_inspect_live_state_round_trip("Clean Live Inspect Project", |_| {});
    assert_eq!(summary.scene_id, scene_id);
    assert!(!summary.has_unsaved_edits);
    assert!(
        summary.root_layer.is_none(),
        "clean live state must not attach root_layer bytes"
    );
    assert_eq!(
        disk_after, disk_before,
        "inspect_live_state must never modify disk files"
    );
}
