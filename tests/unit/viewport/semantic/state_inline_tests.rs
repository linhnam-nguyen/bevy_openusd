use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::Arc;

use bevy::MinimalPlugins;
use bevy::prelude::{App, PostUpdate};
use usd_bevy::{LiveStage, LiveStagePlugin};
use usd_model::{
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    HashDigest, SemanticIndexProvenance, SemanticSnapshot, SnapshotId, SnapshotSource,
    StageUnitContext,
};
use usd_project::SceneId;
use usd_semantic::SemanticConfig;

use super::super::diff::SemanticDiffState;
use super::super::sync::synchronize_live_stage;
use super::super::worker::SemanticWorkingStore;
use super::SemanticSyncState;
use crate::semantic::store::SEMANTIC_CACHE_RELATIVE_PATH;
use crate::viewport::stage::{SceneCacheOwnershipContext, StageInfo};

const LIVE_STAGE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "World"
{
    def Xform "Valve" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "valve-101"
                string name = "Main Valve"
            }
        }
    )
    {
        custom double customPressure = 5.0
    }
}
"#;

fn synthetic_derived_index(
    config: &SemanticConfig,
    revision_id: &str,
) -> Arc<DerivedSemanticIndex> {
    Arc::new(DerivedSemanticIndex {
        index_id: HashDigest::new([0x42; HashDigest::BYTE_LEN]),
        provenance: SemanticIndexProvenance {
            source_proof_hash: HashDigest::new([0x11; HashDigest::BYTE_LEN]),
            revision_id: revision_id.to_owned(),
            is_dirty_working: false,
            profile_id: None,
            profile_version: None,
            profile_hash: None,
            config_hash: config.hash(),
            extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
            schema_version: DERIVED_INDEX_SCHEMA_VERSION,
        },
        stage_units: StageUnitContext {
            meters_per_unit: 1.0,
            up_axis: "Z".to_owned(),
            time_codes_per_second: None,
            frames_per_second: None,
            start_time_code: None,
            end_time_code: None,
        },
        technical_specs: BTreeMap::new(),
        engineering_entities: BTreeMap::new(),
        engineering_types: BTreeMap::new(),
        physical_occurrences: BTreeMap::new(),
        dependencies: Vec::new(),
        diagnostics: Vec::new(),
    })
}

#[test]
fn activation_reset_invalidates_snapshot_and_records_generation() {
    let snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("activation-reset".to_owned()),
        source: SnapshotSource::Working {
            session: "activation-reset".to_owned(),
            live_revision: 1,
        },
        config_hash: HashDigest::new([0; HashDigest::BYTE_LEN]),
        entities: HashMap::new(),
    };
    let mut state = SemanticSyncState::from_test_snapshot(snapshot);
    let derived = synthetic_derived_index(&state.config(), "working:1:0:clean");
    assert!(state.set_derived_index(derived, 0));

    assert!(state.snapshot().is_some());
    assert!(state.shared_bim_index().is_some());
    assert!(state.derived_index.is_some());
    state.reset_for_activation(42);

    assert!(state.snapshot().is_none());
    assert!(state.shared_bim_index().is_none());
    assert!(state.derived_index.is_none());
    assert_eq!(state.activation_generation(), 42);
}

#[test]
fn derived_index_setter_and_provisional_read_model_enforce_generation_and_config_fences() {
    let default_config = SemanticConfig::default();
    let mut custom_config = SemanticConfig::default();
    custom_config.rotation_quantization = 10.0;
    assert_ne!(default_config.hash(), custom_config.hash());

    let mut canonical = SemanticSyncState::with_config(default_config.clone());
    canonical.reset_for_activation(7);

    // Reject stale generation.
    let matching_derived = synthetic_derived_index(&default_config, "working:7:0:clean");
    assert!(!canonical.set_derived_index(Arc::clone(&matching_derived), 6));
    assert!(canonical.derived_index.is_none());

    // Reject mismatched config hash even at the active generation.
    let mismatched_derived = synthetic_derived_index(&custom_config, "working:7:0:clean");
    assert!(!canonical.set_derived_index(mismatched_derived, 7));
    assert!(canonical.derived_index.is_none());

    // Accept matching generation and config hash.
    assert!(canonical.set_derived_index(Arc::clone(&matching_derived), 7));
    assert_eq!(
        canonical.derived_index.as_deref(),
        Some(matching_derived.as_ref())
    );

    // Provisional read-only candidate state remains detached and rejects mismatched config hashes.
    let matching_snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("candidate-match".to_owned()),
        source: SnapshotSource::GitCommit {
            oid: "abc".to_owned(),
        },
        config_hash: default_config.hash(),
        entities: HashMap::new(),
    };
    let mismatched_snapshot = SemanticSnapshot {
        snapshot_id: SnapshotId("candidate-mismatch".to_owned()),
        source: SnapshotSource::GitCommit {
            oid: "def".to_owned(),
        },
        config_hash: custom_config.hash(),
        entities: HashMap::new(),
    };

    let rejected_candidate = SemanticSyncState::from_cached_read_model(
        default_config.clone(),
        Some(mismatched_snapshot),
        7,
    );
    assert!(rejected_candidate.snapshot().is_none());
    assert!(rejected_candidate.derived_index.is_none());

    let detached_candidate = SemanticSyncState::from_cached_read_model(
        default_config.clone(),
        Some(matching_snapshot),
        8,
    );
    assert!(detached_candidate.snapshot().is_some());
    assert!(detached_candidate.derived_index.is_none());

    // Canonical state ignores candidate from mismatched generation and keeps its active derived index.
    canonical.prepare_canonical_initial(detached_candidate, 7);
    assert!(canonical.prepared_initial.is_none());
    assert_eq!(
        canonical.derived_index.as_deref(),
        Some(matching_derived.as_ref())
    );
}

#[test]
fn live_stage_sync_separates_clean_and_dirty_derived_revisions_and_caches_clean_project_stage() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let project_root = dir.path().join("project");
    fs::create_dir_all(&project_root).expect("project dir creates");
    let stage_path = project_root.join("scene.usda");
    fs::write(&stage_path, LIVE_STAGE_USDA).expect("stage writes");

    let live = LiveStage::open_document(&stage_path).expect("sealed live stage opens");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).add_plugins(LiveStagePlugin);
    app.insert_resource(SemanticWorkingStore::default());
    app.insert_resource(SemanticSyncState::default());
    app.insert_resource(StageInfo {
        activation_generation: 3,
        ..Default::default()
    });
    app.insert_resource(SceneCacheOwnershipContext {
        project_root: project_root.clone(),
        scene_id: SceneId::new_v4(),
        config_hash: SemanticConfig::default().hash(),
    });
    app.world_mut().insert_non_send(live);
    app.add_systems(PostUpdate, synchronize_live_stage);

    // Initial sync on clean file-backed project stage populates derived_index and caches in Turso.
    app.update();
    let clean_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("clean live stage populates derived index");
    assert!(!clean_derived.provenance.is_dirty_working);
    assert!(
        clean_derived
            .provenance
            .revision_id
            .starts_with("clean:scene:"),
        "expected session-independent clean revision id, got {}",
        clean_derived.provenance.revision_id
    );
    assert!(
        project_root.join(SEMANTIC_CACHE_RELATIVE_PATH).is_file(),
        "clean project-backed sync should persist derived index into Turso cache"
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .snapshot()
            .is_some()
    );
    assert!(
        app.world()
            .resource::<SemanticSyncState>()
            .shared_bim_index()
            .is_some()
    );

    // Mutate the live stage to enter dirty working state and re-run the Bevy schedule.
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage exists");
        let prim = live.stage.prim("/World/Valve").expect("valve prim exists");
        prim.attribute("customPressure")
            .set(openusd::vt::Value::Double(9.5))
            .expect("pressure edit commits");
    }
    app.update();

    let dirty_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("dirty live stage updates derived index");
    assert!(dirty_derived.provenance.is_dirty_working);
    assert!(
        dirty_derived.provenance.revision_id.ends_with(":dirty"),
        "expected dirty revision id, got {}",
        dirty_derived.provenance.revision_id
    );
    assert_ne!(
        dirty_derived.provenance.source_proof_hash,
        clean_derived.provenance.source_proof_hash
    );
    assert_ne!(dirty_derived.index_id, clean_derived.index_id);
}

#[test]
fn clean_project_stage_reuses_turso_derived_cache_across_live_stage_sessions() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let project_root = dir.path().join("project");
    fs::create_dir_all(&project_root).expect("project dir creates");
    let stage_path = project_root.join("scene.usda");
    fs::write(&stage_path, LIVE_STAGE_USDA).expect("stage writes");
    let scene_id = SceneId::new_v4();

    // Session 1: initial clean open populates Turso derived_indices cache.
    let live_session_1 = LiveStage::open_document(&stage_path).expect("session 1 opens");
    let session_1_id = live_session_1.session_id();
    let mut app_1 = App::new();
    app_1
        .add_plugins(MinimalPlugins)
        .add_plugins(LiveStagePlugin);
    app_1.insert_resource(SemanticWorkingStore::default());
    app_1.insert_resource(SemanticSyncState::default());
    app_1.insert_resource(StageInfo {
        activation_generation: 1,
        ..Default::default()
    });
    app_1.insert_resource(SceneCacheOwnershipContext {
        project_root: project_root.clone(),
        scene_id,
        config_hash: SemanticConfig::default().hash(),
    });
    app_1.world_mut().insert_non_send(live_session_1);
    app_1.add_systems(PostUpdate, synchronize_live_stage);
    app_1.update();

    let session_1_derived = app_1
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("session 1 derived index exists");

    // Session 2: brand-new LiveStage session + fresh SemanticSyncState reopens unchanged Scene.
    let live_session_2 = LiveStage::open_document(&stage_path).expect("session 2 opens");
    let session_2_id = live_session_2.session_id();
    assert_ne!(session_1_id, session_2_id);

    let mut app_2 = App::new();
    app_2
        .add_plugins(MinimalPlugins)
        .add_plugins(LiveStagePlugin);
    app_2.insert_resource(SemanticWorkingStore::default());
    app_2.insert_resource(SemanticSyncState::default());
    app_2.insert_resource(StageInfo {
        activation_generation: 2,
        ..Default::default()
    });
    app_2.insert_resource(SceneCacheOwnershipContext {
        project_root: project_root.clone(),
        scene_id,
        config_hash: SemanticConfig::default().hash(),
    });
    app_2.world_mut().insert_non_send(live_session_2);
    app_2.add_systems(PostUpdate, synchronize_live_stage);
    app_2.update();

    let session_2_derived = app_2
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("session 2 derived index exists");
    assert_eq!(session_2_derived.index_id, session_1_derived.index_id);
    assert_eq!(session_2_derived, session_1_derived);

    let db_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime builds");
    let row_count: i64 = runtime.block_on(async {
        let store = crate::semantic::store::TursoSemanticStore::open(&db_path)
            .await
            .expect("derived Turso store opens");
        store
            .connection()
            .query("SELECT COUNT(*) FROM derived_indices", ())
            .await
            .expect("count query executes")
            .next()
            .await
            .expect("count row reads")
            .expect("count row exists")
            .get::<i64>(0)
            .expect("count decodes")
    });
    assert_eq!(
        row_count, 1,
        "reopening an unchanged clean project stage must hit Turso cache without inserting duplicate rows"
    );
}

#[test]
fn dirty_sublayer_edit_changes_source_proof_hash_and_derived_index_id() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let sublayer_path = dir.path().join("sub.usda");
    fs::write(
        &sublayer_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World"
{
    def Xform "Valve" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "valve-sub-1"
            }
        }
    )
    {
        double customPressure = 4.0
    }
}
"#,
    )
    .expect("sublayer writes");

    let root_path = dir.path().join("root.usda");
    fs::write(
        &root_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
    subLayers = [
        @./sub.usda@
    ]
)
"#,
    )
    .expect("root layer writes");

    let live = LiveStage::open_document(&root_path).expect("sublayered live stage opens");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).add_plugins(LiveStagePlugin);
    app.insert_resource(SemanticWorkingStore::default());
    app.insert_resource(SemanticSyncState::default());
    app.insert_resource(StageInfo {
        activation_generation: 5,
        ..Default::default()
    });
    app.world_mut().insert_non_send(live);
    app.add_systems(PostUpdate, synchronize_live_stage);

    app.update();
    let clean_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("clean sublayered derived index exists");
    assert!(!clean_derived.provenance.is_dirty_working);

    // Edit an attribute directly on the sublayer via EditTarget (leaving root layer bytes unchanged).
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage exists");
        let root_before = live
            .stage
            .root_layer()
            .export_to_string()
            .expect("root layer exports before sublayer edit");
        let sub_id = live
            .stage
            .layer_identifiers()
            .into_iter()
            .find(|id| id.ends_with("sub.usda"))
            .expect("sublayer identifier exists in stage");
        live.stage
            .set_edit_target(openusd::usd::EditTarget::for_layer(sub_id))
            .expect("sublayer edit target sets");
        let prim = live.stage.prim("/World/Valve").expect("valve prim exists");
        prim.attribute("customPressure")
            .set(openusd::vt::Value::Double(11.25))
            .expect("sublayer edit commits");
        let root_after = live
            .stage
            .root_layer()
            .export_to_string()
            .expect("root layer exports after sublayer edit");
        assert_eq!(
            root_after, root_before,
            "sublayer edit must leave root layer bytes completely unchanged"
        );
    }
    app.update();

    let dirty_derived = app
        .world()
        .resource::<SemanticSyncState>()
        .derived_index
        .as_ref()
        .cloned()
        .expect("dirty sublayer derived index exists");
    assert!(dirty_derived.provenance.is_dirty_working);
    assert_ne!(
        dirty_derived.provenance.source_proof_hash, clean_derived.provenance.source_proof_hash,
        "editing a non-root sublayer must change the dirty working source_proof_hash"
    );
    assert_ne!(
        dirty_derived.index_id, clean_derived.index_id,
        "editing a non-root sublayer must produce a distinct derived index_id"
    );
    let sub_pressure_spec = dirty_derived
        .technical_specs
        .iter()
        .find(|(key, _)| {
            key.logical_layer_id() == "sub.usda" && key.spec_path() == "/World/Valve.customPressure"
        })
        .map(|(_, record)| record)
        .expect("sub.usda attribute spec for /World/Valve.customPressure exists");
    assert_eq!(
        sub_pressure_spec
            .fields
            .get("customPressure")
            .and_then(|field| field.default_value.as_ref()),
        Some(&usd_model::CanonicalValue::Real(11.25)),
        "dirty derived index must capture the edited sublayer attribute value"
    );
}

#[test]
fn semantic_diff_state_tracks_typed_summary_incompatible_errors_and_resets_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let project_root = dir.path().join("project");
    fs::create_dir_all(&project_root).expect("project dir creates");
    let stage_path = project_root.join("scene.usda");
    fs::write(&stage_path, LIVE_STAGE_USDA).expect("stage writes");

    let live = LiveStage::open_document(&stage_path).expect("live stage opens");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).add_plugins(LiveStagePlugin);
    app.insert_resource(SemanticWorkingStore::default());
    app.insert_resource(SemanticSyncState::default());
    app.insert_resource(SemanticDiffState::default());
    app.insert_resource(StageInfo {
        activation_generation: 1,
        ..Default::default()
    });
    app.insert_resource(SceneCacheOwnershipContext {
        project_root: project_root.clone(),
        scene_id: SceneId::new_v4(),
        config_hash: SemanticConfig::default().hash(),
    });
    app.world_mut().insert_non_send(live);
    app.add_systems(PostUpdate, synchronize_live_stage);

    // 1. Initial sync populates working derived index; capturing baseline produces unchanged typed summary.
    app.update();
    assert!(
        app.world_mut()
            .resource_mut::<SemanticDiffState>()
            .capture_baseline()
    );
    let initial_summary = app
        .world()
        .resource::<SemanticDiffState>()
        .typed_summary()
        .cloned()
        .expect("capturing baseline populates typed comparison summary");
    assert_eq!(initial_summary.instances.unchanged, 1);
    assert_eq!(initial_summary.instances.modified, 0);
    assert!(
        app.world()
            .resource::<SemanticDiffState>()
            .typed_diff_error()
            .is_none()
    );

    // 2. Edit the live stage -> typed summary updates to 1 modified engineering instance.
    {
        let live = app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage exists");
        let prim = live.stage.prim("/World/Valve").expect("valve prim exists");
        prim.attribute("customPressure")
            .set(openusd::vt::Value::Double(12.5))
            .expect("pressure edit commits");
    }
    app.update();

    let edited_summary = app
        .world()
        .resource::<SemanticDiffState>()
        .typed_summary()
        .cloned()
        .expect("live edit updates typed comparison summary");
    assert_eq!(edited_summary.instances.modified, 1);
    assert_eq!(edited_summary.instance_categories.properties, 1);
    assert!(
        app.world()
            .resource::<SemanticDiffState>()
            .typed_diff_error()
            .is_none()
    );

    // 3. Incompatible profile/config surfaces explicit typed_diff_error and clears typed_summary.
    let mut diff_state = SemanticDiffState::default();
    let default_config = SemanticConfig::default();
    let base_derived = synthetic_derived_index(&default_config, "rev:base");
    let mut mismatched_config = SemanticConfig::default();
    mismatched_config.rotation_quantization = 15.0;
    let incompatible_derived = synthetic_derived_index(&mismatched_config, "rev:incompatible");

    diff_state.update_working_derived(10, Arc::clone(&base_derived), None);
    assert!(diff_state.capture_baseline());
    assert!(diff_state.typed_summary().is_some());

    diff_state.update_working_derived(10, incompatible_derived, None);
    assert!(diff_state.typed_summary().is_none());
    let error_msg = diff_state
        .typed_diff_error()
        .expect("incompatible config must surface typed_diff_error");
    assert!(
        error_msg.contains("incompatible semantic config hash"),
        "unexpected typed_diff_error: {error_msg}"
    );

    // 4. clear_baseline clears typed diff and error while preserving working state.
    diff_state.clear_baseline();
    assert!(!diff_state.has_baseline());
    assert!(diff_state.typed_summary().is_none());
    assert!(diff_state.typed_diff_error().is_none());

    // 5. Re-capture and verify reset_for_activation clears everything.
    diff_state.update_working_derived(10, base_derived, None);
    assert!(diff_state.capture_baseline());
    assert!(diff_state.typed_summary().is_some());
    diff_state.reset_for_activation();
    assert!(!diff_state.has_baseline());
    assert!(diff_state.typed_summary().is_none());
    assert!(diff_state.typed_diff_error().is_none());
}
