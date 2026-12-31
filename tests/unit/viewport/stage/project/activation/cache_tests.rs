use std::{
    fs,
    time::{Duration, Instant},
};

use project_protocol::{ProjectActivationCommand, ProjectStageTarget};
use tempfile::tempdir;
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, StorageKey,
};
use viewport_protocol::SessionId;

use super::production_tests::ProductionActivationWorld;
use super::*;
use crate::cache::hydration::default_project_cache_config_hash;
use crate::cache::{
    ProjectCacheDescriptor, ProjectCacheIdentity, ProjectCacheState, ProjectCacheStore,
    ProjectCacheTarget,
};
use crate::project::catalog::{
    manifest_store::ManifestStore, workspace_registry::WorkspaceRegistry,
};
use crate::project::scene::authoring::author_scene_atomic;

#[test]
fn activation_does_not_wait_for_inflight_cache_warm() {
    let directory = tempdir().expect("temporary activation workspace");
    let registry_path = directory.path().join("workspace.json");
    let project_root = directory.path().join("project");
    usd_git::Repository::init(&project_root).expect("initialize Project repository");
    let project_id = ProjectId::new_v4();
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        project_id,
        "Immediate Cache Activation",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene").expect("Scene storage key"),
            display_name: "Immediate Cache Activation".to_owned(),
        }],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(&project_root, &manifest).expect("write Project manifest");
    let scene_path = author_scene_atomic(&project_root, scene_id).expect("author Scene");
    let target = ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    let identity = ProjectCacheIdentity::for_project(
        &project_root,
        target.clone(),
        viewport_protocol::RuntimeProfile::NativeMedium,
        default_project_cache_config_hash(),
    )
    .expect("compute cache identity");
    let cache_store = ProjectCacheStore::new(&project_root);
    let generation = cache_store
        .advance_generation(&target, identity.config_hash)
        .expect("advance desired generation");
    let revision = identity
        .revision_digest(&project_root)
        .expect("compute revision digest");
    assert!(
        cache_store
            .publish_generation(
                &ProjectCacheDescriptor::new(identity.clone(), ProjectCacheState::Building, None)
                    .expect("create Building descriptor"),
                generation,
                revision,
            )
            .expect("publish Building descriptor")
    );

    let mut registry = WorkspaceRegistry::load(&registry_path).expect("load registry");
    registry
        .register(project_id, &project_root, None)
        .expect("register Project");
    let request = ProjectActivationRequest {
        session_id: SessionId::new("session-immediate-cache"),
        command: ProjectActivationCommand::new(
            "activation-immediate-cache",
            1,
            project_id,
            ProjectStageTarget::Scene(scene_id),
        ),
    };

    let started = Instant::now();
    let resolved = resolve_project_activation(Some(&registry_path), &request)
        .expect("activation preparation succeeds")
        .expect("Scene activation target");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "activation preparation waited for cache warm"
    );
    assert_eq!(
        resolved.path,
        fs::canonicalize(scene_path).expect("canonical Scene path")
    );
    assert!(
        resolved.cache_identity.is_none(),
        "Scene activation does not compute the legacy full Project identity"
    );
    assert!(resolved.scene_cache.is_none());
}

#[test]
fn real_project_hummingbird_activation_reaches_geometry_ready_and_playback() {
    let source = usd_support::resolve_asset_path("external/hummingbird.usdz");
    assert!(source.is_file(), "real Hummingbird fixture is present");

    let directory = tempdir().expect("temporary Hummingbird Project");
    let project_root = directory.path().join("project");
    usd_git::Repository::init(&project_root).expect("initialize Hummingbird Project");
    let project_id = ProjectId::new_v4();
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        project_id,
        "Hummingbird Project",
        ProjectRoot::Empty,
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("hummingbird").expect("Hummingbird storage key"),
            display_name: "Hummingbird".to_owned(),
        }],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(&project_root, &manifest)
        .expect("write Hummingbird Project manifest");
    let scene_path = crate::project::scene::authoring::scene_path(&project_root, scene_id);
    let package_dir = project_root
        .join("imports/scenes")
        .join(scene_id.to_string());
    fs::create_dir_all(&package_dir).expect("create Hummingbird import directory");
    let package_path = package_dir.join("hummingbird.usdz");
    fs::copy(&source, &package_path).expect("copy Hummingbird package");
    let spatial = crate::project::assets::spatial::inspect_source(&package_path)
        .expect("inspect Hummingbird source metadata");
    fs::create_dir_all(scene_path.parent().expect("Hummingbird scene directory"))
        .expect("create Hummingbird scene directory");
    crate::project::scene::adoption::authoring::author_scene_wrapper_to_path(
        &scene_path,
        &project_root,
        &scene_path,
        scene_id,
        &package_path,
        &package_path,
        &["/hummingbird_anim_hover_idle_long".to_owned()],
        "Hummingbird",
        &spatial,
        false,
    )
    .expect("write Hummingbird Scene wrapper");

    let registry_path = directory.path().join("workspace.json");
    let mut registry = WorkspaceRegistry::load(&registry_path).expect("load test registry");
    registry
        .register(project_id, &project_root, None)
        .expect("register Hummingbird Project");
    let runtime = ProjectStageActivationRuntime::with_registry_path(Some(registry_path));
    let command = ProjectActivationCommand::new(
        "hummingbird-project-activation",
        1,
        project_id,
        ProjectStageTarget::Scene(scene_id),
    );
    let request = ProjectActivationRequest {
        session_id: SessionId::new("hummingbird-project-session"),
        command: command.clone(),
    };
    assert!(
        runtime
            .submit(
                request.clone(),
                false,
                usd_semantic::SemanticConfig::default()
            )
            .is_none()
    );
    let prepared = runtime
        .wait_for_prepared()
        .expect("Hummingbird activation preparation result");
    let target = prepared
        .target
        .expect("Hummingbird activation preparation succeeds")
        .expect("Hummingbird Scene target resolves")
        .target;
    assert_eq!(
        target.path,
        fs::canonicalize(&scene_path).expect("canonical Scene wrapper")
    );
    assert_eq!(
        target.archive_paths,
        vec![fs::canonicalize(package_path).expect("canonical Hummingbird package")]
    );
    assert!(target.cache_identity.is_none());
    assert!(target.scene_cache.is_none());

    let mut production = ProductionActivationWorld::new();
    assert!(production.admit("hummingbird-project-session", &command));
    let reply = production.apply(
        "hummingbird-project-session",
        &command,
        Ok(Some(target.clone())),
    );
    assert!(matches!(
        reply.expect("activation completion reply").result,
        project_protocol::ProjectActivationResult::Activated { .. }
    ));

    let mut saw_first_geometry = false;
    let mut update_ticks = 0;
    for _ in 0..10_000 {
        update_ticks += 1;
        production.update();
        let state = production
            .world()
            .resource::<usd_bevy::ProgressiveProjectionState>();
        saw_first_geometry |= state.first_mesh_ms().is_some();
        if state.readiness() == usd_bevy::ProjectionReadiness::Ready {
            break;
        }
    }
    let world = production.world();
    let state = world.resource::<usd_bevy::ProgressiveProjectionState>();
    assert!(saw_first_geometry, "Hummingbird reached first geometry");
    assert!(
        update_ticks > 1,
        "bounded projection kept update ticks live"
    );
    assert_eq!(state.readiness(), usd_bevy::ProjectionReadiness::Ready);
    assert!(world.get_non_send::<usd_bevy::LiveStage>().is_some());
    assert!(!world.resource::<usd_bevy::AnimatedPrims>().0.is_empty());
    assert!(
        world.resource::<crate::animation::UsdStageTime>().playing,
        "Hummingbird playback was initialized after projection readiness"
    );
    assert!(
        world
            .resource::<bevy::asset::Assets<bevy::image::Image>>()
            .iter()
            .next()
            .is_some()
    );
    let provenance = world.resource::<usd_bevy::route::material::MaterialProjectionProvenance>();
    let paths = world.resource::<usd_bevy::PathStore>();
    let prims = world.resource::<usd_bevy::PrimEntities>();
    assert!(prims.iter(paths).any(|(path, _)| {
        provenance.status(path)
            == Some(usd_bevy::route::material::MaterialProjectionStatus::AuthoredConversion)
    }));
    assert_eq!(
        world
            .resource::<usd_bevy::route::material::UsdTextureCache>()
            .stats()
            .archive_misses,
        0
    );
}

#[test]
fn scene_cache_recovery_defers_while_initial_semantic_phase2_is_busy_and_enqueues_once_settled() {
    use crate::semantic::viewport::{InitialSemanticWorker, SemanticSyncState};
    use crate::viewport::stage::{SceneCacheOwnershipContext, StageInfo};
    use bevy::prelude::*;

    let dir = tempdir().expect("temporary backpressure workspace");
    let project_root = dir.path().join("project");
    usd_git::Repository::init(&project_root).expect("init git repo");
    let project_id = ProjectId::new_v4();
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        project_id,
        "Backpressure Scene",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene").expect("storage key"),
            display_name: "Backpressure Scene".to_owned(),
        }],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(&project_root, &manifest).expect("write manifest");
    let scene_path = author_scene_atomic(&project_root, scene_id).expect("author scene");
    let live = usd_bevy::LiveStage::open_document(&scene_path).expect("open live stage");
    let session_id = live.session_id();

    // Verify backpressure predicate defers recovery while clean stage has no
    // snapshot yet and InitialSemanticWorker is installed (before Phase 1/2
    // even starts), and releases once semantic extraction finishes.
    let mut sync_state = SemanticSyncState::with_config(usd_semantic::SemanticConfig::default());
    sync_state.reset_for_activation(7);
    assert!(
        sync_state.is_background_initial_semantic_busy(7, session_id, &live, true),
        "clean stage with InitialSemanticWorker and no snapshot yet must defer cache warm recovery"
    );
    assert!(
        !sync_state.is_background_initial_semantic_busy(7, session_id, &live, false),
        "without InitialSemanticWorker, cache warm recovery must not be deferred"
    );

    // Run a real Bevy app with both InitialSemanticWorker and
    // recover_cache_after_projection while holding the Turso write lock so
    // Phase 2 stays in-flight after projection completes.
    let db_path = project_root.join(crate::semantic::store::SEMANTIC_CACHE_RELATIVE_PATH);
    let (lock_tx, lock_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let lock_db = db_path.clone();
    let lock_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("lock runtime");
        rt.block_on(async move {
            let store = crate::semantic::store::TursoSemanticStore::open(&lock_db)
                .await
                .expect("open lock store");
            store
                .connection()
                .execute("BEGIN IMMEDIATE", ())
                .await
                .expect("acquire write lock");
            let _ = lock_tx.send(());
            let _ = release_rx.recv();
            let _ = store.connection().execute("ROLLBACK", ()).await;
        });
    });
    lock_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("Turso write lock acquired");

    let mut app = App::new();
    app.add_plugins((MinimalPlugins, usd_bevy::LiveStagePlugin))
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .insert_resource(ProjectStageActivationRuntime::with_registry_path(None))
        .insert_resource(InitialSemanticWorker::default())
        .insert_resource(crate::semantic::viewport::SemanticWorkingStore::default())
        .insert_resource(SemanticSyncState::with_config(
            usd_semantic::SemanticConfig::default(),
        ))
        .insert_resource(SceneCacheOwnershipContext {
            project_root: project_root.clone(),
            scene_id,
            config_hash: usd_semantic::SemanticConfig::default().hash(),
        })
        .insert_resource(StageInfo {
            activation_generation: 7,
            path: scene_path.to_string_lossy().into_owned(),
            initial_gpu_projection: Some(viewport_protocol::InitialGpuProjection::Complete),
            ..Default::default()
        })
        .add_systems(
            Update,
            recover_cache_after_projection.after(usd_bevy::LiveStageSet::Presentation),
        )
        .add_systems(
            PostUpdate,
            crate::semantic::viewport::synchronize_live_stage,
        );
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(7);
    app.world_mut().insert_non_send(live);

    // Drive frames until projection is Ready and Phase 2 is blocked on the
    // Turso write lock; scene cache recovery MUST remain deferred (no cache dir created).
    let cache_root = project_root.join(".usdhub/cache/scenes");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_phase2_busy_after_projection = false;
    while Instant::now() < deadline {
        app.update();
        let proj_ready = app
            .world()
            .get_resource::<usd_bevy::ProgressiveProjectionState>()
            .is_some_and(|p| p.readiness() == usd_bevy::ProjectionReadiness::Ready);
        let live_ref = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        let sem = app.world().resource::<SemanticSyncState>();
        let busy =
            sem.is_background_initial_semantic_busy(7, live_ref.session_id(), live_ref, true);
        if proj_ready && sem.snapshot().is_some() && busy {
            saw_phase2_busy_after_projection = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_phase2_busy_after_projection,
        "expected projection Ready while Phase 2 Turso persistence is still active"
    );
    for _ in 0..5 {
        app.update();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !cache_root.exists(),
        "scene cache recovery must stay deferred while Phase 2 Turso persistence is active"
    );

    // Release Turso lock so Phase 2 finishes; backpressure lifts cleanly.
    let _ = release_tx.send(());
    lock_thread.join().expect("lock thread exited");

    let settle_deadline = Instant::now() + Duration::from_secs(10);
    let mut phase2_settled = false;
    while Instant::now() < settle_deadline {
        app.update();
        let live_ref = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        let sem = app.world().resource::<SemanticSyncState>();
        if !sem.is_background_initial_semantic_busy(7, live_ref.session_id(), live_ref, true) {
            phase2_settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        phase2_settled,
        "Phase 2 must complete after Turso lock releases and lift cache recovery backpressure"
    );
    // Run one more frame so recover_cache_after_projection enqueues cleanly,
    // then confirm the background warm queue materializes the scene cache.
    app.update();
    let recovery_deadline = Instant::now() + Duration::from_secs(10);
    let mut recovered = false;
    while Instant::now() < recovery_deadline {
        if cache_root.exists()
            && crate::cache::SceneCacheStore::new(&project_root)
                .load_descriptor(scene_id)
                .ok()
                .flatten()
                .is_some()
        {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        recovered,
        "scene cache recovery must enqueue and materialize once Phase 2 settles"
    );
}
