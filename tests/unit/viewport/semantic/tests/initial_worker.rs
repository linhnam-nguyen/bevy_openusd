use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use bevy::prelude::*;
use usd_bevy::{LiveStage, LiveStagePlugin};
use usd_model::CanonicalValue;
use usd_project::SceneId;
use usd_semantic::SemanticConfig;
use viewport_protocol::{
    BimFieldKey, BimPageRequest, BimSearchQuery, HierarchySource, SceneAnchor, SelectionReadModel,
    ViewportCommand, ViewportEvent,
};

use super::super::{SemanticDiffState, SemanticSyncState, SemanticWorkingStore};
use crate::api::{
    BimCatalogueLoadState, ViewportBridgePlugin, ViewportCommandInbox, ViewportEventOutbox,
    ViewportReadModelState,
};
use crate::bim::BimClassificationFieldCatalogueState;
use crate::diagnostics::performance::RendererCounters;
use crate::semantic::store::{
    DerivedIndexProbeOutcome, SEMANTIC_CACHE_RELATIVE_PATH, TursoSemanticStore,
    probe_derived_index_cache,
};
use crate::viewport::rendering::scene::{ActiveHierarchyProvider, SelectedPrim, SelectedTargets};
use crate::viewport::stage::{
    PendingActivationPresentation, SceneCacheOwnershipContext, Spawned, StageHandle, StageInfo,
};

fn build_bridge_test_app(project_root: &Path, stage_path: &Path, generation: u64) -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, LiveStagePlugin, ViewportBridgePlugin))
        .init_resource::<RendererCounters>()
        .init_resource::<StageInfo>()
        .init_resource::<Spawned>()
        .init_resource::<SelectedPrim>()
        .init_resource::<crate::viewport::navigation::interaction::InteractionState>()
        .init_resource::<crate::viewport::navigation::input::ViewportNavigationInput>()
        .init_resource::<crate::viewport::navigation::camera::CameraMount>()
        .init_resource::<crate::viewport::navigation::camera::CameraOrientationState>()
        .init_resource::<crate::viewport::navigation::camera::FlyTo>()
        .init_resource::<crate::viewport::presentation::DisplayToggles>()
        .init_resource::<crate::viewport::rendering::scene::HoveredTarget>()
        .init_resource::<crate::viewport::rendering::scene::SceneExtent>()
        .init_resource::<crate::viewport::rendering::scene::SceneFramingGeometry>()
        .init_resource::<crate::viewport::stage::ReloadRequest>()
        .init_resource::<crate::viewport::stage::LoaderTuning>()
        .init_resource::<crate::animation::UsdStageTime>()
        .init_resource::<crate::physics::PhysicsActive>()
        .init_resource::<crate::viewport::rendering::sampling::SamplingCoordinatorState>()
        .init_resource::<crate::viewport::rendering::sampling::DlssCapability>()
        .init_resource::<crate::viewport::rendering::sampling::DlssCameraActivation>();
    let config = SemanticConfig::for_nvidia_revit_connector();
    app.insert_resource(SemanticSyncState::with_config(config.clone()))
        .insert_resource(SceneCacheOwnershipContext {
            project_root: project_root.to_path_buf(),
            scene_id: SceneId::new_v4(),
            config_hash: config.hash(),
        });

    {
        let mut info = app.world_mut().resource_mut::<StageInfo>();
        info.activation_generation = generation;
        info.path = stage_path.to_string_lossy().into_owned();
    }
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(generation);

    let live = LiveStage::open_document(stage_path).expect("open file-backed LiveStage");
    app.world_mut().insert_non_send(live);
    app
}

fn write_bim_stage(path: &Path, prim_name: &str, pressure: f64) -> Result<()> {
    let usda = format!(
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "World"
{{
    def Cube "{prim_name}" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "MEC-100"
                string name = "Gate Valve"
            }}
        }}
    )
    {{
        double size = 2
        custom string BIM:Instance:ElementId = "MEC-100"
        custom string BIM:Instance:Category = "Mechanical Equipment"
        custom string BIM:Instance:Family = "Gate Valve"
        custom string BIM:Instance:Type = "DN100"
        custom double customPressure = {pressure}
    }}
}}
"#
    );
    fs::write(path, usda)?;
    Ok(())
}

fn drain_events(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    std::iter::from_fn(|| outbox.pop()).collect()
}

fn wait_until(app: &mut App, timeout: Duration, mut predicate: impl FnMut(&App) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        app.update();
        if predicate(app) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn derived_indices_row_count(database_path: &Path) -> Result<i64> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let store = TursoSemanticStore::open(database_path).await?;
        let mut rows = store
            .connection()
            .query("SELECT COUNT(*) FROM derived_indices", ())
            .await?;
        let row = rows.next().await?.expect("COUNT(*) returns one row");
        Ok(row.get::<i64>(0)?)
    })
}

fn custom_pressure_value(app: &App, prim_path: &str) -> Option<f64> {
    let semantic = app.world().resource::<SemanticSyncState>();
    let snapshot = semantic.snapshot()?;
    let entity = snapshot
        .entities
        .values()
        .find(|entity| entity.prim_path == prim_path)?;
    entity
        .properties
        .iter()
        .find(|prop| prop.name == "customPressure")
        .and_then(|prop| match prop.value {
            CanonicalValue::Real(value) => Some(value),
            _ => None,
        })
}

#[test]
fn async_initial_semantic_sync_is_non_blocking_with_safe_pending_bim_and_replays_on_phase1()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("scene.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);

    let valve_anchor = SceneAnchor::active_session("/World/Valve");
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel {
            targets: vec![valve_anchor.clone()],
            primary: Some(valve_anchor),
        })
        .expect("selection valid");
    app.world_mut()
        .insert_resource(PendingActivationPresentation {
            generation: 1,
            desired_provider: HierarchySource::BimClassification,
            classification_recipe: None,
            selection: None,
        });

    // Queue RequestBimProperties before Tick 1 so it defers safely while Phase 1 is pending.
    let props_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestBimProperties);

    // Tick 1: spawns background initial semantic job without blocking the main thread.
    app.update();
    let tick1_events = drain_events(&mut app);

    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none(),
        "Tick 1 must not block waiting for synchronous initial semantic extraction"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .shared_bim_index()
            .is_none(),
        "BIM read index must remain empty while Phase 1 is pending"
    );
    assert!(
        app.world()
            .resource::<BimClassificationFieldCatalogueState>()
            .current()
            .fields
            .is_empty(),
        "classification field catalogue must remain unloaded until Phase 1 publishes"
    );
    assert!(
        app.world()
            .contains_resource::<PendingActivationPresentation>(),
        "activation presentation rehydration must wait for Phase 1 semantic readiness"
    );
    assert_eq!(
        app.world().resource::<ActiveHierarchyProvider>().source(),
        HierarchySource::Prim
    );
    assert!(
        !tick1_events
            .iter()
            .any(|env| env.request_id.as_deref() == Some(props_req.as_str())),
        "RequestBimProperties must defer cleanly rather than rejecting or replying with stale data"
    );

    // Queue SearchBim while Phase 1 has not yet been drained into Update on Tick 2.
    let search_req =
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SearchBim {
                query: BimSearchQuery::PropertyNameRegex {
                    pattern: "custom".to_owned(),
                    page: BimPageRequest {
                        offset: 0,
                        limit: 10,
                    },
                },
            });

    let mut collected_events = Vec::new();
    let settled = wait_until(&mut app, Duration::from_secs(10), |app| {
        let semantic = app.world().resource::<SemanticSyncState>();
        semantic.snapshot().is_some()
            && semantic.test_derived_index().is_some()
            && semantic.active_initial_job.is_none()
    });
    assert!(settled, "Phase 1 and Phase 2 must complete within timeout");

    // One additional update lets Update-schedule rehydration consume semantic readiness.
    app.update();
    collected_events.extend(drain_events(&mut app));

    // Verify SearchBim failed closed cleanly during pending Phase 1 (Tick 2 Update runs before PostUpdate drain).
    let search_event = collected_events
        .iter()
        .find(|env| env.request_id.as_deref() == Some(search_req.as_str()))
        .expect("SearchBim while Phase 1 pending must emit a deterministic rejection");
    assert!(
        matches!(
            &search_event.event,
            ViewportEvent::CommandRejected { reason, .. }
                if reason.to_ascii_lowercase().contains("pending")
                    || reason.to_ascii_lowercase().contains("unavailable")
        ),
        "SearchBim while Phase 1 pending must fail closed cleanly, got {:?}",
        search_event.event
    );

    // Verify deferred RequestBimProperties auto-replayed on Phase 1 completion.
    let props_event = collected_events
        .iter()
        .find(|env| env.request_id.as_deref() == Some(props_req.as_str()))
        .expect("deferred RequestBimProperties must auto-replay once Phase 1 completes");
    assert!(
        matches!(props_event.event, ViewportEvent::BimPropertiesRead { .. }),
        "expected BimPropertiesRead replay, got {:?}",
        props_event.event
    );

    // Verify classification field catalogue published and activation presentation rehydrated.
    assert!(
        collected_events.iter().any(|env| matches!(
            env.event,
            ViewportEvent::BimClassificationFieldCatalogueChanged { .. }
        )),
        "Phase 1 must publish BimClassificationFieldCatalogueChanged"
    );
    assert!(
        !app.world()
            .resource::<BimClassificationFieldCatalogueState>()
            .current()
            .fields
            .is_empty()
    );
    assert_eq!(
        app.world().resource::<ActiveHierarchyProvider>().source(),
        HierarchySource::BimClassification,
        "rehydrate_activation_presentation must restore BimClassification after Phase 1"
    );
    assert!(
        !app.world()
            .contains_resource::<PendingActivationPresentation>()
    );
    assert_eq!(custom_pressure_value(&app, "/World/Valve"), Some(42.0));

    let first_index_id = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("Phase 2 derived index installed")
        .index_id;
    let db_path = temp.path().join(SEMANTIC_CACHE_RELATIVE_PATH);
    assert!(
        db_path.is_file(),
        "Phase 2 must persist Turso derived cache"
    );
    assert_eq!(derived_indices_row_count(&db_path)?, 1);

    // Session 2 warm reopen on the same project directory must reuse the cached derived index.
    let scene_context = app.world().resource::<SceneCacheOwnershipContext>().clone();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(2);
    app.world_mut().insert_resource(scene_context);
    let live_reopen = LiveStage::open_document(&stage_path)?;
    app.world_mut().insert_non_send(live_reopen);

    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none(),
        "warm reopen Tick 1 must also remain non-blocking"
    );
    let warm_settled = wait_until(&mut app, Duration::from_secs(10), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
            && app
                .world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some()
    });
    assert!(warm_settled, "warm reopen must complete within timeout");
    let second_index_id = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("warm derived index installed")
        .index_id;
    assert_eq!(first_index_id, second_index_id);
    assert_eq!(derived_indices_row_count(&db_path)?, 1);

    // Keep SemanticWorkingStore and SemanticDiffState verified as updated.
    let _ = app.world().resource::<SemanticWorkingStore>();
    assert!(
        app.world()
            .resource::<SemanticDiffState>()
            .summary()
            .is_none()
    );
    Ok(())
}

#[test]
fn stage_switch_and_generation_bump_cancel_in_flight_initial_semantic_job_without_stale_leak()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_a = temp.path().join("stage_a.usda");
    let stage_b = temp.path().join("stage_b.usda");
    write_bim_stage(&stage_a, "StageAOnly", 11.0)?;
    write_bim_stage(&stage_b, "StageBOnly", 22.0)?;

    let mut app = build_bridge_test_app(temp.path(), &stage_a, 1);

    // Tick 1 spawns initial semantic job for Stage A (generation 1).
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none()
    );

    // Immediately switch to Stage B (generation 2) while Stage A's job is in flight.
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut().resource_mut::<StageInfo>().path = stage_b.to_string_lossy().into_owned();
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(2);
    let live_b = LiveStage::open_document(&stage_b)?;
    app.world_mut().insert_non_send(live_b);

    let settled = wait_until(&mut app, Duration::from_secs(10), |app| {
        let semantic = app.world().resource::<SemanticSyncState>();
        semantic.snapshot().is_some()
            && semantic.test_derived_index().is_some()
            && semantic.active_initial_job.is_none()
    });
    assert!(settled, "Stage B must settle within timeout");

    // Allow any late Stage A worker events to arrive and verify they are discarded.
    std::thread::sleep(Duration::from_millis(30));
    for _ in 0..5 {
        app.update();
    }

    assert_eq!(custom_pressure_value(&app, "/World/StageBOnly"), Some(22.0));
    assert_eq!(custom_pressure_value(&app, "/World/StageAOnly"), None);
    assert_eq!(
        app.world()
            .resource::<SemanticSyncState>()
            .activation_generation(),
        2
    );
    Ok(())
}

#[test]
fn live_edit_before_phase1_and_after_phase1_cancels_worker_and_preserves_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("editable.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    // Subcase A: live edit occurs BEFORE Phase 1 lands.
    {
        let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);
        app.update();
        assert!(
            app.world()
                .resource::<SemanticSyncState>()
                .snapshot()
                .is_none()
        );

        usd_bevy::authoring::set_attribute(
            &app.world().get_non_send::<LiveStage>().unwrap().stage,
            "/World/Valve",
            "customPressure",
            "double",
            openusd::vt::Value::Double(99.5),
        )?;

        // Next update cancels the clean worker job and runs synchronous extraction on mutated LiveStage.
        app.update();
        assert_eq!(
            custom_pressure_value(&app, "/World/Valve"),
            Some(99.5),
            "live edit before Phase 1 must be extracted synchronously without losing edits"
        );
        assert!(
            app.world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some_and(|index| index.provenance.is_dirty_working),
            "dirty working derived index must be installed for live edit before Phase 1"
        );

        std::thread::sleep(Duration::from_millis(30));
        for _ in 0..5 {
            app.update();
        }
        assert_eq!(
            custom_pressure_value(&app, "/World/Valve"),
            Some(99.5),
            "late cancelled clean worker result must never overwrite live edit"
        );
    }

    // Subcase B: live edit occurs AFTER Phase 1 lands (while Phase 2 may still be running).
    {
        let temp_b = tempfile::tempdir()?;
        let stage_b = temp_b.path().join("editable_b.usda");
        write_bim_stage(&stage_b, "Valve", 42.0)?;

        let mut app = build_bridge_test_app(temp_b.path(), &stage_b, 1);
        let phase1_ready = wait_until(&mut app, Duration::from_secs(10), |app| {
            app.world()
                .resource::<SemanticSyncState>()
                .snapshot()
                .is_some()
        });
        assert!(phase1_ready, "Phase 1 must complete before Subcase B edit");
        assert_eq!(custom_pressure_value(&app, "/World/Valve"), Some(42.0));

        usd_bevy::authoring::set_attribute(
            &app.world().get_non_send::<LiveStage>().unwrap().stage,
            "/World/Valve",
            "customPressure",
            "double",
            openusd::vt::Value::Double(77.25),
        )?;

        app.update();
        assert_eq!(
            custom_pressure_value(&app, "/World/Valve"),
            Some(77.25),
            "live edit after Phase 1 must flow through normal Delta sync"
        );
        assert!(
            app.world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some_and(|index| index.provenance.is_dirty_working),
            "dirty derived index must supersede clean Phase 2"
        );

        std::thread::sleep(Duration::from_millis(30));
        for _ in 0..5 {
            app.update();
        }
        assert_eq!(custom_pressure_value(&app, "/World/Valve"), Some(77.25));
        assert!(
            app.world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some_and(|index| index.provenance.is_dirty_working)
        );
    }

    Ok(())
}

#[test]
fn stage_unload_cancels_in_flight_initial_semantic_job_and_discards_late_results() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("unloadable.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none()
    );

    // Unload the stage while the initial semantic worker job is in flight.
    app.world_mut().remove_non_send::<LiveStage>();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(2);

    std::thread::sleep(Duration::from_millis(30));
    for _ in 0..5 {
        app.update();
    }

    let semantic = app.world().resource::<SemanticSyncState>();
    assert!(semantic.snapshot().is_none());
    assert!(semantic.shared_bim_index().is_none());
    assert!(semantic.test_derived_index().is_none());
    Ok(())
}

#[test]
fn failed_working_store_submission_in_snapshot_ready_stops_background_respawn_loop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("closed_channel.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    let mut app = App::new();
    let config = SemanticConfig::for_nvidia_revit_connector();
    let config_hash = config.hash();
    app.add_plugins((MinimalPlugins, LiveStagePlugin))
        .init_resource::<RendererCounters>()
        .init_resource::<StageInfo>()
        .init_resource::<super::super::InitialSemanticWorker>()
        .init_resource::<SemanticWorkingStore>()
        .insert_resource(SemanticSyncState::with_config(config))
        .add_systems(PostUpdate, super::super::synchronize_live_stage);

    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(1);

    let live = LiveStage::open_document(&stage_path)?;
    let session_id = live.session_id();
    app.world_mut().insert_non_send(live);

    // Tick 1 spawns the background initial semantic job.
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .is_some(),
        "Tick 1 must launch the background initial semantic job"
    );

    // Remove SemanticWorkingStore before Phase 1 returns so SnapshotReady hits submit failure.
    app.world_mut().remove_resource::<SemanticWorkingStore>();

    let failed = wait_until(&mut app, Duration::from_secs(10), |app| {
        app.world()
            .resource::<RendererCounters>()
            .semantic_worker_submission_failures
            >= 1
    });
    assert!(
        failed,
        "SnapshotReady must observe working-store submission failure"
    );

    {
        let semantic = app.world().resource::<SemanticSyncState>();
        assert_eq!(
            semantic.failed_background_initial_key,
            Some((1, session_id, config_hash)),
            "SnapshotReady submission failure must record failed_background_initial_key"
        );
        assert!(
            semantic.active_initial_job.is_none(),
            "SnapshotReady submission failure must not immediately respawn a background job"
        );
        assert!(!semantic.is_initial_sync_pending());
    }

    // Subsequent ticks while unavailable must not respawn background jobs.
    std::thread::sleep(Duration::from_millis(20));
    for _ in 0..3 {
        app.update();
        let semantic = app.world().resource::<SemanticSyncState>();
        assert!(
            semantic.active_initial_job.is_none(),
            "subsequent ticks must not enter a background respawn loop"
        );
    }

    // Restoring SemanticWorkingStore recovers cleanly on the synchronous fallback path.
    app.insert_resource(SemanticWorkingStore::default());
    app.update();
    assert_eq!(custom_pressure_value(&app, "/World/Valve"), Some(42.0));
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .is_none()
    );
    Ok(())
}

#[test]
fn explicit_catalogue_request_during_pending_phase1_auto_replays_and_unblocks_read_model()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("catalogue_replay.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);
    app.insert_resource(StageHandle {
        path: stage_path.clone(),
        error: None,
    });
    app.world_mut().resource_mut::<Spawned>().0 = true;

    // Tick 1 establishes the loaded snapshot in ViewportReadModelState and launches
    // the background initial semantic worker without blocking or publishing an empty catalogue.
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestSnapshot);
    app.update();
    let tick1_events = drain_events(&mut app);

    assert!(
        !tick1_events.iter().any(|env| matches!(
            env.event,
            ViewportEvent::BimClassificationFieldCatalogueChanged { .. }
        )),
        "RequestSnapshot while catalogue is unready must not emit a premature empty catalogue"
    );
    assert!(
        !app.world()
            .resource::<BimClassificationFieldCatalogueState>()
            .is_ready(),
        "catalogue state must remain unready immediately after spawning initial semantic sync"
    );

    // Issue an explicit correlated catalogue request while Phase 1 is still unready.
    let catalogue_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::RequestBimClassificationFieldCatalogue {
            known_revision: Some(0),
        },
    );
    app.world_mut()
        .resource_mut::<ViewportReadModelState>()
        .begin_bim_catalogue_request(catalogue_req.clone())
        .expect("loaded stage accepts correlated catalogue request");
    assert_eq!(
        app.world()
            .resource::<ViewportReadModelState>()
            .bim_catalogue_state(),
        BimCatalogueLoadState::Loading {
            received_pages: 0,
            total_pages: 0,
        },
        "read model must stay Loading before Phase 1 completes"
    );

    let mut collected_events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = false;
    while Instant::now() < deadline {
        app.update();
        collected_events.extend(drain_events(&mut app));
        if app
            .world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
            && app
                .world()
                .resource::<BimClassificationFieldCatalogueState>()
                .is_ready()
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        ready,
        "Phase 1 must populate the classification field catalogue"
    );

    // One additional tick ensures any Update/Last reducers settle without sending a second request.
    app.update();
    collected_events.extend(drain_events(&mut app));

    let read_model = app.world().resource::<ViewportReadModelState>();
    let BimCatalogueLoadState::Ready(catalogue) = read_model.bim_catalogue_state() else {
        panic!(
            "explicit unready catalogue request must auto-replay and transition read model to Ready, got {:?}",
            read_model.bim_catalogue_state()
        );
    };
    assert!(
        catalogue
            .fields
            .iter()
            .any(|field| field.key == BimFieldKey::Category),
        "replayed catalogue must contain authoritative BIM classification fields"
    );
    assert_eq!(
        read_model.pending_catalogue_refresh(),
        None,
        "anonymous Phase 1 publication must precede correlated replay so no redundant refresh is flagged"
    );

    let catalogue_events: Vec<_> = collected_events
        .iter()
        .filter(|env| {
            matches!(
                env.event,
                ViewportEvent::BimClassificationFieldCatalogueChanged { .. }
            )
        })
        .collect();
    let anonymous_idx = catalogue_events
        .iter()
        .position(|env| env.request_id.is_none())
        .expect("Phase 1 must emit anonymous catalogue publication");
    let correlated_idx = catalogue_events
        .iter()
        .position(|env| env.request_id.as_deref() == Some(catalogue_req.as_str()))
        .expect("deferred catalogue request must replay with its original request_id");
    assert!(
        anonymous_idx < correlated_idx,
        "anonymous Phase 1 catalogue publication must precede correlated deferred replay in FIFO order"
    );
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn query_table_count(database_path: &Path, table: &str) -> Result<i64> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let store = TursoSemanticStore::open(database_path).await?;
        let mut rows = store
            .connection()
            .query(&format!("SELECT COUNT(*) FROM {table}"), ())
            .await?;
        let row = rows.next().await?.expect("COUNT(*) returns one row");
        Ok(row.get::<i64>(0)?)
    })
}

/// Opt-in real-seam diagnostic harness exercising a disposable copy of a large
/// federated project when `USDHUB_DIAG_FEDERATED_PROJECT_DIR` is set.
#[test]
#[ignore = "opt-in diagnostic harness requiring USDHUB_DIAG_FEDERATED_PROJECT_DIR"]
fn diagnostic_federated_project_cold_warm_and_contention_real_seam() -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use project_protocol::{
        CommitGraphRequest, ComparisonAvailability, PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
    };
    use usd_project::ProjectRoot;

    use crate::project::catalog::manifest_store::ManifestStore;
    use crate::project::catalog::workspace_registry::WorkspaceRegistry;
    use crate::project::service::ProjectApplicationService;
    use crate::project::storage::ProjectStorageLayout;

    let Some(source_dir) = std::env::var_os("USDHUB_DIAG_FEDERATED_PROJECT_DIR") else {
        return Ok(());
    };
    let source_dir = std::path::PathBuf::from(source_dir);
    assert!(
        source_dir.is_dir(),
        "USDHUB_DIAG_FEDERATED_PROJECT_DIR must point to a directory: {}",
        source_dir.display()
    );

    let disposable = tempfile::tempdir()?;
    let copy_root = disposable.path().join("federated_copy");
    copy_dir_recursive(&source_dir, &copy_root)?;

    let manifest = ManifestStore::read_validated(&copy_root)?;
    let ProjectRoot::Scene(scene_id) = manifest.raw().root else {
        anyhow::bail!("expected ProjectRoot::Scene in federated project manifest");
    };
    let scene = manifest
        .scene(scene_id)
        .expect("federated project contains root scene");
    let scene_path =
        ProjectStorageLayout::new(&copy_root).readable_scene_path(manifest.raw(), scene);
    assert!(
        scene_path.is_file(),
        "root scene file missing: {}",
        scene_path.display()
    );

    // 1. Verify commit_graph skips eager working-tree comparison on huge unborn project.
    let registry_path = disposable.path().join("workspace.json");
    let mut registry = WorkspaceRegistry::load(&registry_path)?;
    registry.register(manifest.raw().project_id, &copy_root, None)?;
    let service = ProjectApplicationService::open(&registry_path)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let graph_started = Instant::now();
    let graph = service.commit_graph(
        CommitGraphRequest {
            protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
            project_id: manifest.raw().project_id,
            branch: None,
            cursor: None,
            page_size: 10,
            query_generation: 1,
        },
        &cancelled,
    )?;
    let graph_ms = graph_started.elapsed().as_secs_f64() * 1000.0;
    let wt = graph
        .working_tree
        .as_ref()
        .expect("unborn working tree row present");
    assert!(wt.comparison_summary.is_none());
    assert!(matches!(
        &wt.comparison_availability,
        ComparisonAvailability::Unavailable { reason } if reason.contains("Initial commit required")
    ));
    eprintln!(
        "[DIAG_FEDERATED] unborn commit_graph_ms={graph_ms:.2} availability={:?}",
        wt.comparison_availability
    );

    // 2. Cold open via real ViewportBridgePlugin + InitialSemanticWorker.
    let mut app = build_bridge_test_app(&copy_root, &scene_path, 1);
    app.insert_resource(usd_bevy::ProjectionBudget {
        max_work_items: Some(1),
        max_duration: Some(Duration::from_millis(4)),
    })
    .insert_resource(usd_bevy::live::InitialProjectionBudget(
        usd_bevy::ProjectionBudget {
            max_work_items: Some(1),
            max_duration: Some(Duration::from_millis(4)),
        },
    ));
    app.world_mut()
        .resource_mut::<SceneCacheOwnershipContext>()
        .scene_id = scene_id;

    let tick1_started = Instant::now();
    app.update();
    let tick1_ms = tick1_started.elapsed().as_secs_f64() * 1000.0;
    let tick1_semantic_ms = app
        .world()
        .resource::<RendererCounters>()
        .total_semantic_postupdate_ms;
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none(),
        "cold open Tick 1 must be non-blocking"
    );
    assert!(
        tick1_semantic_ms < 50.0,
        "main-thread synchronize_live_stage Tick 1 must stay < 50 ms, got {tick1_semantic_ms:.2} ms (app.update={tick1_ms:.2} ms)"
    );

    let phase1_started = Instant::now();
    let phase1_ready = wait_until(&mut app, Duration::from_secs(240), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
    });
    let phase1_ms = phase1_started.elapsed().as_secs_f64() * 1000.0;
    assert!(phase1_ready, "Phase 1 must complete within 240s");
    let field_count = app
        .world()
        .resource::<BimClassificationFieldCatalogueState>()
        .current()
        .fields
        .len();
    let entity_count = app
        .world()
        .resource::<SemanticSyncState>()
        .snapshot()
        .expect("snapshot present")
        .entities
        .len();

    let phase2_started = Instant::now();
    let phase2_ready = wait_until(&mut app, Duration::from_secs(360), |app| {
        let semantic = app.world().resource::<SemanticSyncState>();
        semantic.test_derived_index().is_some() && semantic.active_initial_job.is_none()
    });
    let phase2_ms = phase2_started.elapsed().as_secs_f64() * 1000.0;
    assert!(phase2_ready, "Phase 2 must complete within 360s");

    let cold_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("cold derived index installed")
        .clone();
    let db_path = copy_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    assert!(db_path.is_file(), "semantic-snapshots.db must exist");
    let cold_indices = query_table_count(&db_path, "derived_indices")?;
    let cold_comparisons = query_table_count(&db_path, "derived_comparisons")?;
    let db_bytes = fs::metadata(&db_path)?.len();
    let wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(cold_indices, 1, "expected 1 persisted derived_indices row");
    assert_eq!(
        cold_comparisons, 0,
        "expected 0 derived_comparisons rows on unborn open"
    );
    eprintln!(
        "[DIAG_FEDERATED] COLD tick1_semantic_ms={tick1_semantic_ms:.2} tick1_app_ms={tick1_ms:.2} phase1_ms={phase1_ms:.2} entities={entity_count} fields={field_count} phase2_ms={phase2_ms:.2} specs={} eng_entities={} eng_types={} occurrences={} deps={} derived_indices={cold_indices} derived_comparisons={cold_comparisons} db_bytes={db_bytes} wal_bytes={wal_bytes} index_id={}",
        cold_derived.technical_specs.len(),
        cold_derived.engineering_entities.len(),
        cold_derived.engineering_types.len(),
        cold_derived.physical_occurrences.len(),
        cold_derived.dependencies.len(),
        cold_derived.index_id.to_hex()
    );

    // 3. Direct warm cache hit verification (proving DerivedIndexLoadSource::CachedTurso).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let probe_started = Instant::now();
    let probe = rt.block_on(probe_derived_index_cache(
        &db_path,
        &cold_derived.provenance,
    ));
    let probe_hit_ms = probe_started.elapsed().as_secs_f64() * 1000.0;
    let DerivedIndexProbeOutcome::Hit(hit_index) = probe else {
        panic!("expected direct warm DerivedIndexProbeOutcome::Hit (CachedTurso) on reopen");
    };
    assert_eq!(hit_index.index_id, cold_derived.index_id);

    // Full Session 2 warm reopen through ViewportBridgePlugin + InitialSemanticWorker.
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 2;
    app.world_mut()
        .resource_mut::<SemanticSyncState>()
        .reset_for_activation(2);
    let live2 = LiveStage::open_document(&scene_path)?;
    app.world_mut().insert_non_send(live2);

    let semantic_before_warm = app
        .world()
        .resource::<RendererCounters>()
        .total_semantic_postupdate_ms;
    let warm_tick1_started = Instant::now();
    app.update();
    let warm_tick1_ms = warm_tick1_started.elapsed().as_secs_f64() * 1000.0;
    let warm_tick1_semantic_ms = app
        .world()
        .resource::<RendererCounters>()
        .total_semantic_postupdate_ms
        - semantic_before_warm;
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none()
    );
    assert!(
        warm_tick1_semantic_ms < 50.0,
        "warm reopen synchronize_live_stage Tick 1 must stay < 50 ms, got {warm_tick1_semantic_ms:.2} ms"
    );

    let warm_phase1_started = Instant::now();
    assert!(wait_until(&mut app, Duration::from_secs(240), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
    }));
    let warm_phase1_ms = warm_phase1_started.elapsed().as_secs_f64() * 1000.0;

    let warm_phase2_started = Instant::now();
    assert!(wait_until(&mut app, Duration::from_secs(240), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .test_derived_index()
            .is_some()
    }));
    let warm_phase2_ms = warm_phase2_started.elapsed().as_secs_f64() * 1000.0;
    let warm_index_id = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("warm derived index installed")
        .index_id;
    assert_eq!(warm_index_id, cold_derived.index_id);
    assert_eq!(query_table_count(&db_path, "derived_indices")?, 1);
    assert_eq!(query_table_count(&db_path, "derived_comparisons")?, 0);
    eprintln!(
        "[DIAG_FEDERATED] WARM direct_cached_turso_hit_ms={probe_hit_ms:.2} tick1_semantic_ms={warm_tick1_semantic_ms:.2} tick1_app_ms={warm_tick1_ms:.2} phase1_ms={warm_phase1_ms:.2} phase2_ms={warm_phase2_ms:.2} index_id={}",
        warm_index_id.to_hex()
    );

    // 4. Concurrent lock contention on the populated 4-RVT Turso database must NEVER destroy cache.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        let lock_holder = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&db_path)?;
        let contended = rt.block_on(TursoSemanticStore::open_or_rebuild(&db_path));
        assert!(
            contended.is_err(),
            "open_or_rebuild must fail cleanly while another handle holds an exclusive lock"
        );
        drop(lock_holder);
    }

    let post_contention_started = Instant::now();
    let post_probe = rt.block_on(probe_derived_index_cache(
        &db_path,
        &cold_derived.provenance,
    ));
    let post_hit_ms = post_contention_started.elapsed().as_secs_f64() * 1000.0;
    assert!(
        matches!(post_probe, DerivedIndexProbeOutcome::Hit(idx) if idx.index_id == cold_derived.index_id),
        "valid 4-RVT cache must survive concurrent lock contention completely intact"
    );
    assert_eq!(query_table_count(&db_path, "derived_indices")?, 1);
    eprintln!(
        "[DIAG_FEDERATED] POST_CONTENTION cached_turso_hit_ms={post_hit_ms:.2} derived_indices=1 db_bytes={}",
        fs::metadata(&db_path)?.len()
    );

    Ok(())
}

#[test]
fn derived_ready_publishes_before_turso_persist_and_edit_during_persist_uses_incremental_without_overwrite()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("early_derived_ready.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    // Pre-initialize the Turso cache DB (0 derived_indices rows) and hold a real
    // SQLite write transaction (`BEGIN IMMEDIATE`) on a separate thread. In WAL
    // mode, `probe_derived_index_cache`'s SELECT succeeds immediately as a Miss,
    // while `persist_rebuilt_derived_index`'s INSERT waits cleanly inside
    // `busy_timeout` until we release the lock.
    let db_path = temp.path().join(SEMANTIC_CACHE_RELATIVE_PATH);
    let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::channel::<Result<()>>();
    let (release_lock_tx, release_lock_rx) = std::sync::mpsc::channel::<()>();
    let lock_db_path = db_path.clone();
    let lock_thread = std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                let _ = lock_acquired_tx.send(Err(err.into()));
                return;
            }
        };
        rt.block_on(async move {
            let store = match TursoSemanticStore::open(&lock_db_path).await {
                Ok(store) => store,
                Err(err) => {
                    let _ = lock_acquired_tx.send(Err(err));
                    return;
                }
            };
            if let Err(err) = store.connection().execute("BEGIN IMMEDIATE", ()).await {
                let _ = lock_acquired_tx.send(Err(err.into()));
                return;
            }
            let _ = lock_acquired_tx.send(Ok(()));
            let _ = release_lock_rx.recv();
            let _ = store.connection().execute("ROLLBACK", ()).await;
            drop(store);
        });
    });
    lock_acquired_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("lock thread responded")?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);

    // Tick 1 launches the background initial semantic worker non-blockingly.
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_none(),
        "Tick 1 must remain non-blocking"
    );

    // While the write transaction is STILL held (so Turso persist cannot finish yet),
    // both Phase 1 SnapshotReady AND Phase 2 in-memory DerivedReady MUST land promptly.
    let derived_ready_while_locked = wait_until(&mut app, Duration::from_millis(2500), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
            && app
                .world()
                .resource::<SemanticSyncState>()
                .test_derived_index()
                .is_some()
    });
    if !derived_ready_while_locked {
        let _ = release_lock_tx.send(());
        let _ = lock_thread.join();
        panic!(
            "Phase 2 DerivedReady must publish in-memory BEFORE background Turso persistence finishes"
        );
    }

    let clean_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("clean derived index installed while Turso write is blocked")
        .clone();
    assert!(
        !clean_derived.provenance.is_dirty_working,
        "initial DerivedReady must install clean baseline provenance"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .as_ref()
            .is_some_and(|job| job.snapshot_installed && job.derived_installed),
        "active_initial_job must remain tracked with derived_installed=true while background Turso persistence is in flight"
    );

    // Apply a pure transform edit WHILE background Turso persistence is still blocked.
    // Because the worker shares the same Arc<DerivedSemanticIndex> without cloning,
    // the transform edit updates SemanticSnapshot/BimReadIndex synchronously, defers
    // the derived-index transform update without cloning on the main thread, hides
    // stale working_derived, and keeps background clean-baseline persistence alive.
    let changed_info_before = app
        .world()
        .resource::<RendererCounters>()
        .semantic_changed_info_updates;
    let fallback_before = app
        .world()
        .resource::<RendererCounters>()
        .semantic_fallback_extractions;
    let moved_dmat = bevy::math::DMat4::from_translation(bevy::math::DVec3::new(15.0, -3.5, 8.25));
    let moved_mat4d = openusd::gf::Mat4d(moved_dmat.to_cols_array());
    {
        let live = app.world().get_non_send::<LiveStage>().unwrap();
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Valve", &moved_mat4d)?;
    }
    app.update();

    assert_eq!(
        app.world()
            .resource::<RendererCounters>()
            .semantic_changed_info_updates,
        changed_info_before + 1,
        "transform edit after early DerivedReady must take the fast incremental changed-info path"
    );
    assert_eq!(
        app.world()
            .resource::<RendererCounters>()
            .semantic_fallback_extractions,
        fallback_before,
        "transform edit after early DerivedReady must not trigger a fallback full rebuild"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .has_pending_deferred_derived_transforms(),
        "transform edit while Turso worker shares Arc must defer derived update instead of cloning"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .test_derived_index()
            .is_none(),
        "stale clean derived_index must not be exposed while deferred transforms are pending"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .test_derived_arc_strong_count()
            .is_some_and(|count| count >= 2),
        "clean Arc remains shared with the background Turso persistence worker with zero clone"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .is_some(),
        "transform edit AFTER DerivedReady on the same activation must NOT cancel clean-baseline Turso persist"
    );

    // Release the SQLite write lock so background Turso persistence finishes cleanly.
    let _ = release_lock_tx.send(());
    lock_thread.join().expect("lock thread exited cleanly");

    let persist_finished = wait_until(&mut app, Duration::from_secs(10), |app| {
        let state = app.world().resource::<SemanticSyncState>();
        state.active_initial_job.is_none() && !state.has_pending_deferred_derived_transforms()
    });
    assert!(
        persist_finished,
        "background clean-baseline Turso persistence must complete and flush deferred transforms in place"
    );

    // Verify deferred transforms flushed in place cleanly and DerivedPersisted
    // NEVER overwrote the live dirty working derived index!
    let final_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("dirty derived index flushed in place after DerivedPersisted")
        .clone();
    assert!(final_derived.provenance.is_dirty_working);
    assert_ne!(
        final_derived.index_id, clean_derived.index_id,
        "flushed dirty working derived index must reflect the moved transform"
    );

    // Verify the clean baseline was persisted to Turso for subsequent warm CachedTurso reopen
    // and left a 0-byte steady-state WAL.
    assert_eq!(derived_indices_row_count(&db_path)?, 1);
    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_len, 0, "steady-state WAL must be truncated to 0 bytes");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let warm_probe = rt.block_on(probe_derived_index_cache(
        &db_path,
        &clean_derived.provenance,
    ));
    let DerivedIndexProbeOutcome::Hit(cached) = warm_probe else {
        panic!("expected subsequent warm reopen probe to hit CachedTurso clean baseline");
    };
    assert_eq!(cached.index_id, clean_derived.index_id);
    Ok(())
}

#[test]
fn edit_before_derived_ready_fences_stale_clean_derived_and_retains_dirty_ownership() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("fence_before_derived_ready.usda");
    write_bim_stage(&stage_path, "Valve", 42.0)?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);

    // Tick 1 spawns the clean background worker job.
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .is_some()
    );

    // Let the background worker finish and enqueue SnapshotReady + DerivedReady into
    // its channel WITHOUT draining them on the main thread yet.
    std::thread::sleep(Duration::from_millis(250));

    // Author a live transform edit BEFORE the main thread drains the clean DerivedReady.
    let moved_dmat = bevy::math::DMat4::from_translation(bevy::math::DVec3::new(-7.0, 4.0, 11.0));
    let moved_mat4d = openusd::gf::Mat4d(moved_dmat.to_cols_array());
    {
        let live = app.world().get_non_send::<LiveStage>().unwrap();
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Valve", &moved_mat4d)?;
    }

    // Next update must cancel the clean job, fence out the queued clean SnapshotReady
    // and DerivedReady, and install the dirty working index.
    app.update();
    let dirty_index = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("dirty working derived index must be installed")
        .clone();
    assert!(
        dirty_index.provenance.is_dirty_working,
        "edit before DerivedReady must retain dirty working revision ownership"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .active_initial_job
            .is_none(),
        "edit before DerivedReady must cancel and clear the clean background job"
    );

    // Additional frames must never allow any late clean event to overwrite dirty ownership.
    std::thread::sleep(Duration::from_millis(50));
    for _ in 0..5 {
        app.update();
    }
    let after_index = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("dirty derived index still installed");
    assert_eq!(after_index.index_id, dirty_index.index_id);
    assert!(after_index.provenance.is_dirty_working);
    Ok(())
}

#[test]
fn baseline_capture_flushes_deferred_derived_transforms_on_demand() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage_path = temp.path().join("flush_baseline_stage.usda");
    write_bim_stage(&stage_path, "Valve", 25.0)?;

    let db_path = temp.path().join(SEMANTIC_CACHE_RELATIVE_PATH);
    let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::channel::<Result<()>>();
    let (release_lock_tx, release_lock_rx) = std::sync::mpsc::channel::<()>();
    let lock_db_path = db_path.clone();
    let lock_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("lock thread runtime");
        rt.block_on(async move {
            let store = match TursoSemanticStore::open(&lock_db_path).await {
                Ok(store) => store,
                Err(err) => {
                    let _ = lock_acquired_tx.send(Err(err));
                    return;
                }
            };
            if let Err(err) = store.connection().execute("BEGIN IMMEDIATE", ()).await {
                let _ = lock_acquired_tx.send(Err(err.into()));
                return;
            }
            let _ = lock_acquired_tx.send(Ok(()));
            let _ = release_lock_rx.recv();
            let _ = store.connection().execute("ROLLBACK", ()).await;
        });
    });
    lock_acquired_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("lock acquired")?;

    let mut app = build_bridge_test_app(temp.path(), &stage_path, 1);
    app.update();
    let ready = wait_until(&mut app, Duration::from_millis(2500), |app| {
        app.world()
            .resource::<SemanticSyncState>()
            .test_derived_index()
            .is_some()
    });
    assert!(ready, "DerivedReady must arrive while Turso write is held");
    let clean_id = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("clean derived index")
        .index_id;

    let moved_mat4d = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(3.0, 4.0, 5.0)).to_cols_array(),
    );
    {
        let live = app.world().get_non_send::<LiveStage>().unwrap();
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Valve", &moved_mat4d)?;
    }
    app.update();
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .has_pending_deferred_derived_transforms()
    );

    // Explicit baseline capture flushes deferred transforms on demand so
    // SemanticDiffState never captures a missing or stale derived index.
    assert!(SemanticDiffState::capture_baseline_from_world(
        app.world_mut()
    ));
    assert!(
        !app.world()
            .resource::<SemanticSyncState>()
            .has_pending_deferred_derived_transforms()
    );
    let flushed = app
        .world()
        .resource::<SemanticSyncState>()
        .test_derived_index()
        .expect("on-demand flush installs up-to-date dirty derived index")
        .clone();
    assert!(flushed.provenance.is_dirty_working);
    assert_ne!(flushed.index_id, clean_id);

    let _ = release_lock_tx.send(());
    lock_thread.join().expect("lock thread exits");
    Ok(())
}

#[test]
fn portable_source_proof_hash_from_stage_matches_disk_closure_for_nested_accented_layers()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let project_root = temp.path().join("project");
    let scene_dir = project_root.join("scenes");
    let wrapper_dir = project_root.join("imports/models/model_a");
    let accented_dir = project_root.join("models/XFS0_BW1_MEP_détaché");
    fs::create_dir_all(&scene_dir)?;
    fs::create_dir_all(&wrapper_dir)?;
    fs::create_dir_all(&accented_dir)?;

    let model_path = accented_dir.join("model.usda");
    write_bim_stage(&model_path, "Duct", 14.0)?;

    let wrapper_path = wrapper_dir.join("model.usda");
    fs::write(
        &wrapper_path,
        r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)
def Xform "ModelRoot" (
    prepend references = @../../../models/XFS0_BW1_MEP_détaché/model.usda@
)
{
}
"#,
    )?;

    let scene_path = scene_dir.join("scene.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
)
def Xform "SceneRoot"
{
    def Xform "Member_01" (
        prepend references = @../imports/models/model_a/model.usda@
    )
    {
    }
}
"#,
    )?;

    let live = LiveStage::open_document(&scene_path)?;
    let sealed_files = live
        .opened_source_files()
        .expect("file-backed stage has sealed source files");
    let from_disk = crate::semantic::store::compute_portable_stage_source_proof_hash(
        &scene_path,
        Some(&project_root),
    )?;
    let from_stage = crate::semantic::store::compute_portable_stage_source_proof_hash_from_stage(
        &live.stage,
        &scene_path,
        Some(&project_root),
        Some(&sealed_files),
    )?;
    assert_eq!(
        from_stage, from_disk,
        "in-memory stage portable proof hash must match disk closure hash bit-for-bit across nested and accented paths"
    );
    Ok(())
}
