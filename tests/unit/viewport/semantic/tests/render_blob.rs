use anyhow::Result;
use bevy::prelude::*;
use usd_bevy::{LiveRevision, LiveStage, StageChange, StageChangeBatch};
use usd_model::{EntityKey, SnapshotSource};
use usd_semantic::{SemanticConfig, SemanticExtractor};

use super::super::sync::{
    RuntimePayloadPolicy, SemanticSyncAction, attach_render_blobs_to_action, resync_subtree_update,
};
use super::super::{
    SemanticResponse, SemanticSyncState, SemanticWorkingStore, synchronize_live_stage,
};
use super::fixtures::response;

#[test]
fn test_regression_resync_subtree_render_blob_enrichment_scoped_to_affected_entities() -> Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let usda = String::from(
        r#"#usda 1.0
def Xform "World"
{
    def Xform "A"
    {
        def Mesh "MeshA"
        {
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
    def Xform "B"
    {
        def Mesh "MeshB"
        {
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    );

    let stage = usd_bevy::UsdSnippet::new(&usda)
        .open_stage()
        .expect("synthetic stage opens");
    let live = LiveStage::new(stage);

    let mut app = viewport_support::semantic_test_app();
    app.insert_resource(crate::document::stages::recovery::RecoverySettings {
        project_root: temp_dir.path().to_path_buf(),
    });
    app.insert_resource(crate::cache::historical_geometry::HistoricalGeometryCache::default());
    app.insert_resource(SemanticWorkingStore::default());
    app.insert_resource(SemanticSyncState::default());
    app.world_mut().insert_non_send(live);
    app.add_systems(PostUpdate, synchronize_live_stage);

    // Frame 1: Full replace load
    app.update();

    let resp = response(app.world().resource::<SemanticWorkingStore>());
    assert!(matches!(resp, SemanticResponse::SnapshotLoaded { .. }));

    // Get initial blob reference on /World/B/MeshB
    let sync_state = app.world().resource::<SemanticSyncState>();
    let snapshot = sync_state.snapshot.as_ref().expect("snapshot present");
    let b_key = EntityKey::from("/World/B/MeshB");
    let b_blob_before = snapshot
        .entities
        .get(&b_key)
        .and_then(|e| e.geometry.as_ref())
        .and_then(|g| g.render_blob.clone())
        .expect("/World/B/MeshB has render_blob");

    // Reset cache counters to 0 to measure only the subtree resync delta work
    {
        let mut cache = app
            .world_mut()
            .resource_mut::<crate::cache::historical_geometry::HistoricalGeometryCache>();
        *cache = crate::cache::historical_geometry::HistoricalGeometryCache::default();
    }

    // Resync /World/A (affected prims: /World/A and /World/A/MeshA)
    app.world()
        .get_non_send::<LiveStage>()
        .unwrap()
        .load_payload("/World/A")?;

    // Frame 2: Subtree delta update
    app.update();

    let resp = response(app.world().resource::<SemanticWorkingStore>());
    assert!(matches!(resp, SemanticResponse::DeltaApplied { .. }));

    // Verify HistoricalGeometryCache: only /World/A affected entities and mesh were scanned!
    let cache = *app
        .world()
        .resource::<crate::cache::historical_geometry::HistoricalGeometryCache>();
    assert_eq!(cache.snapshots_seen, 1);
    // Scanned ONLY the affected /World/A entities (2: /World/A and /World/A/MeshA), NOT the whole stage (5 prims)!
    assert_eq!(cache.semantic_entities_scanned, 2);
    // Scanned ONLY the affected mesh handle for /World/A/MeshA (1 mesh), NOT all meshes (2 meshes)!
    assert_eq!(cache.mesh_handles_scanned, 1);

    // Verify unaffected /World/B/MeshB render blob identity is unchanged
    let sync_state = app.world().resource::<SemanticSyncState>();
    let snapshot = sync_state.snapshot.as_ref().expect("snapshot present");
    let b_blob_after = snapshot
        .entities
        .get(&b_key)
        .and_then(|e| e.geometry.as_ref())
        .and_then(|g| g.render_blob.clone())
        .expect("/World/B/MeshB has render_blob");

    assert_eq!(b_blob_before, b_blob_after);
    Ok(())
}

#[test]
fn test_fallback_missing_prim_entities_triggers_full_attach() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let usda = String::from(
        r#"#usda 1.0
def Xform "World"
{
    def Xform "A"
    {
        def Mesh "MeshA"
        {
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    );
    let stage = usd_bevy::UsdSnippet::new(&usda)
        .open_stage()
        .expect("stage opens");
    let extractor = SemanticExtractor::new(SemanticConfig::default());
    let source_1 = SnapshotSource::Working {
        session: "fallback-test".to_owned(),
        live_revision: 1,
    };
    let snapshot_1 = extractor.extract(&stage, source_1)?;

    let mut batch = StageChangeBatch {
        revision: LiveRevision(2),
        changes: Vec::new(),
    };
    batch.changes.push(StageChange {
        changed_info: Vec::new(),
        resynced: vec!["/World/A".to_owned()],
    });

    let source_2 = SnapshotSource::Working {
        session: "fallback-test".to_owned(),
        live_revision: 2,
    };
    let delta = resync_subtree_update(&stage, &extractor, snapshot_1, &batch, source_2)?;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<bevy::image::Image>()
        .init_asset::<StandardMaterial>()
        .add_plugins(usd_bevy::UsdPlugin);
    app.insert_resource(crate::document::stages::recovery::RecoverySettings {
        project_root: temp_dir.path().to_path_buf(),
    });
    app.insert_resource(crate::cache::historical_geometry::HistoricalGeometryCache::default());

    // Spawn a Mesh directly with UsdPrimRef
    let mut mesh = Mesh::new(
        bevy::mesh::PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::default(),
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    mesh.insert_indices(bevy::mesh::Indices::U32(vec![0, 1, 2]));
    let handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    app.world_mut().spawn((
        usd_bevy::UsdPrimRef::new("/World/A/MeshA"),
        bevy::mesh::Mesh3d(handle),
    ));

    // Note: app.world does NOT have PrimEntities resource!
    assert!(
        app.world()
            .get_resource::<usd_bevy::PrimEntities>()
            .is_none()
    );

    let mut action = SemanticSyncAction::Delta(delta);
    attach_render_blobs_to_action(
        app.world_mut(),
        &mut action,
        LiveRevision(2),
        1,
        RuntimePayloadPolicy::Rebuild,
    );

    let SemanticSyncAction::Delta(result_delta) = action else {
        panic!("expected Delta action");
    };

    // Verifies fallback attached the blob via full attach safely
    let blob = result_delta
        .snapshot
        .entities
        .get(&EntityKey::from("/World/A/MeshA"))
        .and_then(|e| e.geometry.as_ref())
        .and_then(|g| g.render_blob.clone());
    assert!(
        blob.is_some(),
        "blob safely attached via full attach fallback"
    );
    Ok(())
}

#[test]
fn test_fallback_partial_prim_entities_index_corruption_triggers_full_attach() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let usda = String::from(
        r#"#usda 1.0
def Xform "World"
{
    def Xform "A"
    {
        def Mesh "MeshA"
        {
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    );
    let stage = usd_bevy::UsdSnippet::new(&usda)
        .open_stage()
        .expect("stage opens");
    let extractor = SemanticExtractor::new(SemanticConfig::default());
    let source_1 = SnapshotSource::Working {
        session: "fallback-test".to_owned(),
        live_revision: 1,
    };
    let snapshot_1 = extractor.extract(&stage, source_1)?;

    let mut batch = StageChangeBatch {
        revision: LiveRevision(2),
        changes: Vec::new(),
    };
    batch.changes.push(StageChange {
        changed_info: Vec::new(),
        resynced: vec!["/World/A".to_owned()],
    });

    let source_2 = SnapshotSource::Working {
        session: "fallback-test".to_owned(),
        live_revision: 2,
    };
    let delta = resync_subtree_update(&stage, &extractor, snapshot_1, &batch, source_2)?;

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<bevy::image::Image>()
        .init_asset::<StandardMaterial>()
        .add_plugins(usd_bevy::UsdPlugin);
    app.insert_resource(crate::document::stages::recovery::RecoverySettings {
        project_root: temp_dir.path().to_path_buf(),
    });
    app.insert_resource(crate::cache::historical_geometry::HistoricalGeometryCache::default());

    // Spawn a Mesh directly with UsdPrimRef
    let mut mesh = Mesh::new(
        bevy::mesh::PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::default(),
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    mesh.insert_indices(bevy::mesh::Indices::U32(vec![0, 1, 2]));
    let handle = app.world_mut().resource_mut::<Assets<Mesh>>().add(mesh);
    let entity = app
        .world_mut()
        .spawn((
            usd_bevy::UsdPrimRef::new("/World/A/MeshA"),
            bevy::mesh::Mesh3d(handle),
        ))
        .id();

    // PrimEntities EXISTS in World, but does NOT contain /World/A/MeshA (partial corruption)
    let mut map = usd_bevy::PrimEntities::default();
    let mut paths = usd_bevy::PathStore::default();
    map.insert(&mut paths, "/World", entity);
    // /World/A/MeshA is intentionally omitted from map!
    app.insert_resource(paths);
    app.insert_resource(map);

    let mut action = SemanticSyncAction::Delta(delta);
    attach_render_blobs_to_action(
        app.world_mut(),
        &mut action,
        LiveRevision(2),
        1,
        RuntimePayloadPolicy::Rebuild,
    );

    let SemanticSyncAction::Delta(result_delta) = action else {
        panic!("expected Delta action");
    };

    // Verifies partial index corruption triggers full attach fallback and successfully attaches blob
    let blob = result_delta
        .snapshot
        .entities
        .get(&EntityKey::from("/World/A/MeshA"))
        .and_then(|e| e.geometry.as_ref())
        .and_then(|g| g.render_blob.clone());
    assert!(
        blob.is_some(),
        "blob safely attached via full attach fallback after partial index corruption"
    );
    Ok(())
}

#[test]
fn runtime_payload_cache_gates_on_ready_reuses_when_ready_and_invalidates_on_visual_resync_and_stage_replace()
-> Result<()> {
    use std::sync::Arc;

    let temp_dir = tempfile::tempdir()?;
    let payload_path = temp_dir.path().join("payload.usda");
    std::fs::write(
        &payload_path,
        r#"#usda 1.0
(
    defaultPrim = "PayloadRoot"
)
def Xform "PayloadRoot"
{
    def Material "MatPayload"
    {
        token outputs:surface.connect = </PayloadRoot/MatPayload/Pbr.outputs:surface>
        def Shader "Pbr"
        {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.1, 0.8, 0.2)
        }
    }
    def Mesh "PayloadMesh" (
        prepend apiSchemas = ["MaterialBindingAPI"]
    )
    {
        rel material:binding = </PayloadRoot/MatPayload>
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
    }
}
"#,
    )?;

    let root_path = temp_dir.path().join("scene.usda");
    std::fs::write(
        &root_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World"
{
    def Material "MatA"
    {
        token outputs:surface.connect = </World/MatA/Pbr.outputs:surface>
        def Shader "Pbr"
        {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.9, 0.1, 0.1)
        }
    }
    def Material "MatB"
    {
        token outputs:surface.connect = </World/MatB/Pbr.outputs:surface>
        def Shader "Pbr"
        {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.1, 0.2, 0.9)
        }
    }
    def Xform "A"
    {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
        def Mesh "MeshA" (
            prepend apiSchemas = ["MaterialBindingAPI"]
        )
        {
            rel material:binding = </World/MatA>
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
    def Xform "B"
    {
        def Mesh "MeshB" (
            prepend apiSchemas = ["MaterialBindingAPI"]
        )
        {
            rel material:binding = </World/MatB>
            point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
    def Xform "Payloaded" (
        prepend payload = @./payload.usda@
    )
    {
    }
}
"#,
    )?;

    let live = LiveStage::open_document(&root_path)?;
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, bevy::asset::AssetPlugin::default()))
        .init_asset::<Mesh>()
        .init_asset::<bevy::image::Image>()
        .init_asset::<StandardMaterial>()
        .add_plugins(usd_bevy::LiveStagePlugin)
        .insert_resource(usd_bevy::ProjectionBudget::work_items(2))
        .insert_resource(crate::api::RenderServerInterface::default())
        .insert_resource(crate::document::stages::recovery::RecoverySettings {
            project_root: temp_dir.path().to_path_buf(),
        })
        .insert_resource(crate::cache::historical_geometry::HistoricalGeometryCache::default())
        .init_resource::<SemanticWorkingStore>()
        .init_resource::<SemanticSyncState>()
        .init_resource::<super::super::SemanticDiffState>()
        .init_resource::<crate::viewport::stage::StageInfo>()
        .add_systems(PostUpdate, synchronize_live_stage);
    app.world_mut().insert_non_send(live);

    // Helper to drain the next RuntimeDeliveryRuntime worker result produced by
    // synchronize_live_stage -> queue_runtime_delivery -> flush_pending_runtime_delivery.
    let wait_next_delivery_payloads =
        |app: &App,
         label: &str|
         -> Arc<crate::document::runtime::payload::PreparedRuntimePayloads> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let mut results = app
                    .world()
                    .resource::<super::super::sync::RuntimeDeliveryRuntime>()
                    .drain_results();
                if let Some(last) = results.pop() {
                    return last.prepared_runtime_payloads;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{label}: timed out waiting for runtime delivery result"
                );
                std::thread::yield_now();
            }
        };

    // Frame 1: bounded budget leaves projection mid-flight (Planning/Projecting) while
    // synchronize_live_stage runs initial Replace sync. Partial payloads must NOT poison cache.
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    assert_ne!(
        app.world()
            .resource::<usd_bevy::ProgressiveProjectionState>()
            .readiness(),
        usd_bevy::ProjectionReadiness::Ready,
        "test fixture requires multi-frame progressive projection"
    );
    let partial_frame1_payloads = Arc::clone(
        &app.world()
            .resource::<super::super::sync::RuntimeDeliveryRuntime>()
            .pending
            .as_ref()
            .expect("frame 1 queues pending runtime delivery while Planning/Projecting")
            .prepared_runtime_payloads,
    );
    assert!(
        partial_frame1_payloads.material_by_entity.len() < 3,
        "frame 1 bounded projection must be genuinely partial before Ready: {:?}",
        partial_frame1_payloads
            .material_by_entity
            .keys()
            .collect::<Vec<_>>()
    );

    // Drain remaining frames until Ready (and discard any pre-Ready queued delivery).
    for _ in 0..32 {
        app.update();
        let _ = app
            .world()
            .resource::<SemanticWorkingStore>()
            .drain_responses();
        if app
            .world()
            .resource::<usd_bevy::ProgressiveProjectionState>()
            .readiness()
            == usd_bevy::ProjectionReadiness::Ready
        {
            break;
        }
    }
    assert_eq!(
        app.world()
            .resource::<usd_bevy::ProgressiveProjectionState>()
            .readiness(),
        usd_bevy::ProjectionReadiness::Ready
    );
    // Drain any initial pending delivery flushed once Ready.
    let _ = app
        .world()
        .resource::<super::super::sync::RuntimeDeliveryRuntime>()
        .drain_results();

    // Transform edit #1 while Ready must rebuild and capture ALL authored meshes' materials.
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(
            &live.stage,
            "/World/A",
            &openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 3.0, 0.0, 0.0, 1.0,
            ]),
        )?;
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let payloads_tx1 = wait_next_delivery_payloads(&app, "tx1");
    assert!(
        !Arc::ptr_eq(&partial_frame1_payloads, &payloads_tx1),
        "Ready tx1 must rebuild rather than reusing mid-projection partial payloads"
    );
    assert!(
        payloads_tx1
            .material_by_entity
            .contains_key("/World/A/MeshA"),
        "MeshA material missing after Ready: {:?}",
        payloads_tx1.material_by_entity.keys().collect::<Vec<_>>()
    );
    assert!(
        payloads_tx1
            .material_by_entity
            .contains_key("/World/B/MeshB"),
        "MeshB material missing after Ready (mid-projection partial cache poisoned): {:?}",
        payloads_tx1.material_by_entity.keys().collect::<Vec<_>>()
    );
    assert!(
        payloads_tx1
            .material_by_entity
            .contains_key("/World/Payloaded/PayloadMesh"),
        "PayloadMesh material missing after Ready: {:?}",
        payloads_tx1.material_by_entity.keys().collect::<Vec<_>>()
    );

    // Transform edit #2 while Ready reuses cached payloads in O(1).
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(
            &live.stage,
            "/World/A",
            &openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 6.0, 0.0, 0.0, 1.0,
            ]),
        )?;
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let payloads_tx2 = wait_next_delivery_payloads(&app, "tx2");
    assert!(
        Arc::ptr_eq(&payloads_tx1, &payloads_tx2),
        "steady-state Ready transform edit must reuse cached runtime payloads"
    );

    // Visual-only payload unload must advance resident_revision and invalidate cached
    // runtime payloads so subsequent transform edits drop the unloaded payload's material.
    let resident_rev_before_unload = app
        .world()
        .resource::<usd_bevy::ProgressiveProjectionState>()
        .resident_revision();
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.unload_payload("/World/Payloaded")?;
    }
    app.update();
    assert!(
        app.world()
            .resource::<usd_bevy::ProgressiveProjectionState>()
            .resident_revision()
            > resident_rev_before_unload,
        "visual-only payload unload must advance resident_revision"
    );
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(
            &live.stage,
            "/World/A",
            &openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 9.0, 0.0, 0.0, 1.0,
            ]),
        )?;
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let payloads_after_unload = wait_next_delivery_payloads(&app, "after_unload");
    assert!(
        !Arc::ptr_eq(&payloads_tx2, &payloads_after_unload),
        "visual-only payload unload must invalidate cached runtime payloads"
    );
    assert!(
        !payloads_after_unload
            .material_by_entity
            .contains_key("/World/Payloaded/PayloadMesh"),
        "unloaded payload mesh must no longer appear in runtime payloads"
    );
    assert!(
        payloads_after_unload
            .material_by_entity
            .contains_key("/World/A/MeshA")
            && payloads_after_unload
                .material_by_entity
                .contains_key("/World/B/MeshB"),
        "remaining authored meshes must remain present after payload unload"
    );

    // Non-transform material edit must rebuild runtime payloads (not reuse stale material blob).
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        live.stage
            .prim("/World/MatA/Pbr")?
            .attribute("inputs:diffuseColor")
            .set(openusd::vt::Value::Vec3f(openusd::gf::Vec3f::from([
                0.2, 0.95, 0.3,
            ])))?;
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let payloads_after_mat_edit = wait_next_delivery_payloads(&app, "after_mat_edit");
    assert!(
        !Arc::ptr_eq(&payloads_after_unload, &payloads_after_mat_edit),
        "material edit must rebuild runtime payloads"
    );
    assert_ne!(
        payloads_after_unload
            .material_by_entity
            .get("/World/A/MeshA"),
        payloads_after_mat_edit
            .material_by_entity
            .get("/World/A/MeshA"),
        "material shader edit must produce a new MeshA material blob digest"
    );

    // replace_stage on the same LiveStage (same session_id, incremented stage_generation)
    // must invalidate cached runtime payloads cleanly.
    let replaced_stage = usd_bevy::UsdSnippet::new(
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World"
{
    def Material "MatC"
    {
        token outputs:surface.connect = </World/MatC/Pbr.outputs:surface>
        def Shader "Pbr"
        {
            uniform token info:id = "UsdPreviewSurface"
            color3f inputs:diffuseColor = (0.7, 0.7, 0.1)
        }
    }
    def Xform "C"
    {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
        def Mesh "MeshC" (
            prepend apiSchemas = ["MaterialBindingAPI"]
        )
        {
            rel material:binding = </World/MatC>
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    )
    .open_stage()?;
    {
        let mut live = app
            .world_mut()
            .get_non_send_mut::<LiveStage>()
            .expect("live stage");
        live.replace_stage(replaced_stage);
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let _ = wait_next_delivery_payloads(&app, "replace_stage_initial");
    {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        usd_bevy::live::author_transform_matrix(
            &live.stage,
            "/World/C",
            &openusd::gf::Mat4d([
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 2.0, 3.0, 1.0,
            ]),
        )?;
    }
    app.update();
    let _ = app
        .world()
        .resource::<SemanticWorkingStore>()
        .drain_responses();
    let payloads_replaced = wait_next_delivery_payloads(&app, "replace_stage_tx");
    assert!(
        !Arc::ptr_eq(&payloads_after_mat_edit, &payloads_replaced),
        "replace_stage must invalidate cached runtime payloads"
    );
    assert!(
        payloads_replaced
            .material_by_entity
            .contains_key("/World/C/MeshC"),
        "replaced stage MeshC material missing: {:?}",
        payloads_replaced
            .material_by_entity
            .keys()
            .collect::<Vec<_>>()
    );
    assert!(
        !payloads_replaced
            .material_by_entity
            .contains_key("/World/A/MeshA"),
        "old stage MeshA material must not leak after replace_stage"
    );
    Ok(())
}
