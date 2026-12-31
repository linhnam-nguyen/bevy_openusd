use std::fs;
use std::path::Path;

use anyhow::Result;
use openusd::sdf;
use openusd::usd::TimeCode;
use openusd::vt::Value;
use tempfile::tempdir;
use usd_model::HashDigest;
use usd_project::{
    ProjectId, ProjectManifestV1, ProjectRoot, SceneId, SceneManifestEntry, SceneMember,
    SceneMemberId, SceneMemberTarget, ScenePlacementTransform, StorageKey,
};
use viewport_protocol::RuntimeProfile;

use crate::cache::changes::{
    FullRebuildReason, SceneDeltaHint, capture_scene_delta_base, complete_scene_delta_save,
};
use crate::cache::contract::{
    ProjectCacheTarget, SceneCacheDescriptorV3, SceneCacheEntry, SceneCacheEntryKind,
    SceneCacheIndex, SceneCacheState,
};
use crate::cache::identity::compute_scene_revision_identity;
use crate::cache::retention::ImmutableRevisionStore;
use crate::cache::scene::build::build_scene_cache_index_from_snapshot;
use crate::cache::scene::store::SceneCacheStore;
use crate::cache::scene::update::IncrementalBuildStats;
use crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation_with_delta;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::scene::authoring::{
    author_scene_atomic, replace_scene_members_atomic, scene_path,
};

fn vec3f(x: f32, y: f32, z: f32) -> openusd::gf::Vec3f {
    openusd::gf::Vec3f { x, y, z }
}

fn vec3d(x: f64, y: f64, z: f64) -> openusd::gf::Vec3d {
    openusd::gf::Vec3d { x, y, z }
}

fn init_managed_scene_project(
    usda: &str,
) -> Result<(tempfile::TempDir, SceneId, std::path::PathBuf)> {
    let dir = tempdir()?;
    usd_git::Repository::init(dir.path())?;
    let scene_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Incremental Cache Test Project",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("main-scene").expect("valid storage key"),
            display_name: "Main Scene".to_owned(),
        }],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(dir.path(), &manifest)?;
    let path = scene_path(dir.path(), scene_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let rendered = usda.replace("__SCENE_ID__", &scene_id.to_string());
    fs::write(&path, rendered)?;
    Ok((dir, scene_id, path))
}

fn default_config_hash() -> HashDigest {
    crate::cache::compatibility::project_runtime_cache_config_hash(
        usd_semantic::SemanticConfig::default().hash(),
    )
}

fn build_and_publish(
    project_root: &Path,
    scene_id: SceneId,
    delta_hint: Option<&SceneDeltaHint>,
) -> Result<(
    SceneCacheDescriptorV3,
    SceneCacheIndex,
    IncrementalBuildStats,
)> {
    let config = default_config_hash();
    let store = SceneCacheStore::new(project_root);
    let generation = store.advance_generation(scene_id, config)?;
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, generation, config);
    descriptor.state = SceneCacheState::Ready;
    let (index, stats) = build_and_publish_managed_scene_cache_generation_with_delta(
        project_root,
        &descriptor,
        delta_hint,
        &crate::cache::layer_mirror::active_binary_backing_qualification(),
    )?
    .expect("managed Scene cache generation must commit");
    let committed = store
        .load_descriptor(scene_id)?
        .expect("committed descriptor must exist");
    Ok((committed, index, stats))
}

fn revision_digest(project_root: &Path, scene_id: SceneId) -> Result<HashDigest> {
    Ok(compute_scene_revision_identity(
        project_root,
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
    )?
    .digest())
}

fn save_with_qualified_delta(
    project_root: &Path,
    scene_id: SceneId,
    path: &Path,
    live: &usd_bevy::LiveStage,
) -> Result<Option<SceneDeltaHint>> {
    let base = capture_scene_delta_base(project_root, scene_id, live);
    usd_bevy::authoring::save_stage_as(&live.stage, path.to_str().expect("utf8 path"))?;
    Ok(complete_scene_delta_save(project_root, scene_id, live, base).delta_hint)
}

fn assert_equivalent_to_full_build(
    project_root: &Path,
    scene_id: SceneId,
    generation: u64,
    incremental_index: &SceneCacheIndex,
) -> Result<()> {
    let path = scene_path(project_root, scene_id);
    let live = usd_bevy::LiveStage::open_document(&path)?;
    let (full_index, full_spatial) =
        build_scene_cache_index_from_snapshot(project_root, scene_id, generation, &live)?;
    let incremental_spatial = SceneCacheStore::new(project_root)
        .load_spatial(scene_id)?
        .expect("published spatial index must exist");
    assert_eq!(
        *incremental_index, full_index,
        "incremental SceneCacheIndex must match clean full build"
    );
    assert_eq!(
        incremental_spatial, full_spatial,
        "incremental SceneSpatialIndex must match clean full build"
    );
    Ok(())
}

fn owned_entry<'a>(index: &'a SceneCacheIndex, path: &str) -> &'a SceneCacheEntry {
    index
        .entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.kind,
                SceneCacheEntryKind::OwnedPrim { prim_path } if prim_path == path
            )
        })
        .unwrap_or_else(|| panic!("missing owned entry {path}"))
}

const TWO_BOX_SCENE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def Scope "Looks"
    {
        def Material "MatA"
        {
            token outputs:surface.connect = </SceneRoot/Looks/MatA/Shader.outputs:surface>
            def Shader "Shader"
            {
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor = (0.8, 0.2, 0.2)
                token outputs:surface
            }
        }
    }

    def Xform "GroupA"
    {
        def Mesh "BoxA" (
            prepend apiSchemas = ["MaterialBindingAPI"]
        )
        {
            float3[] points = [(-1, -1, 0), (1, -1, 0), (1, 1, 0), (-1, 1, 0)]
            int[] faceVertexCounts = [4]
            int[] faceVertexIndices = [0, 1, 2, 3]
            rel material:binding = </SceneRoot/Looks/MatA>
            double3 xformOp:translate = (0, 0, 0)
            uniform token[] xformOpOrder = ["xformOp:translate"]
            custom string bim:fireRating = "60min"
        }
    }

    def Xform "GroupB"
    {
        def Mesh "BoxB"
        {
            float3[] points = [(2, -1, 0), (4, -1, 0), (4, 1, 0), (2, 1, 0)]
            int[] faceVertexCounts = [4]
            int[] faceVertexIndices = [0, 1, 2, 3]
            double3 xformOp:translate = (5, 0, 0)
            uniform token[] xformOpOrder = ["xformOp:translate"]
        }
    }
}
"#;

const SKINNED_ANIM_SCENE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
    startTimeCode = 0
    endTimeCode = 10
    timeCodesPerSecond = 24
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def SkelRoot "ArmRoot"
    {
        def Skeleton "Skel"
        {
            uniform token[] joints = ["Root"]
            uniform matrix4d[] bindTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
            uniform matrix4d[] restTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
            rel skel:animationSource = </SceneRoot/ArmRoot/Anim>
        }

        def SkelAnimation "Anim"
        {
            uniform token[] joints = ["Root"]
            float3[] translations.timeSamples = {
                0: [(0, 0, 0)],
                10: [(0, 2, 0)],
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
            rel skel:skeleton = </SceneRoot/ArmRoot/Skel>
        }
    }
}
"#;

#[test]
fn bim_metadata_edit_updates_semantic_fields_without_rebuilding_geometry() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    // Drain per-frame projection queue to verify persisted delta log is independent.
    let _ = live.drain_change_batch();
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("120min".to_owned()),
    )?;
    let _ = live.drain_change_batch();
    let snapshot = live.snapshot_persisted_changes();
    assert!(
        !snapshot.is_empty(),
        "persisted changes must survive frame drains"
    );
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("BIM metadata interval must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        stats.used_incremental,
        "BIM metadata edit must use incremental path"
    );
    assert_eq!(stats.metadata_prims_updated, 1);
    assert_eq!(
        stats.geometry_prims_rebuilt, 0,
        "BIM edit must never rebuild geometry"
    );
    assert_eq!(
        stats.material_prims_rebuilt, 0,
        "BIM edit must never rebuild materials"
    );
    assert_eq!(
        stats.animation_prims_rebuilt, 0,
        "BIM edit must never rebuild animations"
    );
    assert_eq!(stats.geometry_blobs_reused, 2);
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupB/BoxB").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupB/BoxB").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn transform_only_edit_updates_occurrence_transform_and_reuses_geometry() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "xformOp:translate",
        "double3",
        Value::Vec3d(vec3d(12.5, -3.0, 4.25)),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted change must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        stats.used_incremental,
        "transform-only edit must use incremental path"
    );
    assert_eq!(stats.transform_prims_updated, 1);
    assert_eq!(
        stats.geometry_prims_rebuilt, 0,
        "transform edit must never rebuild geometry"
    );
    assert_eq!(stats.geometry_blobs_reused, 2);
    assert_ne!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").transform,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").transform
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn localized_geometry_edit_rebuilds_only_affected_mesh_and_reuses_unchanged_blobs() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    let new_points = vec![
        vec3f(-2.0, -2.0, 0.0),
        vec3f(2.0, -2.0, 0.0),
        vec3f(2.0, 2.0, 0.0),
        vec3f(-2.0, 2.0, 0.0),
    ];
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "points",
        "point3f[]",
        Value::Vec3fVec(new_points),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted change must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        stats.used_incremental,
        "single-prim geometry edit must use incremental path"
    );
    assert_eq!(
        stats.geometry_prims_rebuilt, 1,
        "only edited mesh must be re-extracted"
    );
    assert_eq!(
        stats.geometry_blobs_reused, 1,
        "unchanged mesh blob must be reused"
    );
    assert_ne!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupB/BoxB").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupB/BoxB").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn material_shader_edit_rebuilds_material_without_reextracting_geometry() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/Looks/MatA/Shader",
        "inputs:diffuseColor",
        "color3f",
        Value::Vec3f(vec3f(0.1, 0.9, 0.2)),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted change must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        stats.used_incremental,
        "material shader edit must use incremental path"
    );
    assert_eq!(
        stats.geometry_prims_rebuilt, 0,
        "material edit must never rebuild geometry"
    );
    assert_eq!(stats.geometry_blobs_reused, 2);
    assert!(stats.material_prims_rebuilt >= 1);
    assert_ne!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").material,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").material
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn animation_only_edit_rebuilds_animation_blob_and_reuses_static_geometry() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(SKINNED_ANIM_SCENE_USDA)?;
    let (_base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;
    assert!(
        owned_entry(&base_index, "/SceneRoot/ArmRoot/ArmMesh")
            .animation
            .is_some(),
        "base skinned mesh must have an animation blob"
    );

    let live = usd_bevy::LiveStage::open_document(&path)?;
    let attr = live
        .stage
        .attribute(sdf::path("/SceneRoot/ArmRoot/Anim.translations")?)?;
    attr.set_at(
        Value::Vec3fVec(vec![vec3f(0.0, 7.5, 0.0)]),
        TimeCode::new(10.0),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted change must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        stats.used_incremental,
        "animation-only edit must use incremental path"
    );
    assert_eq!(
        stats.geometry_prims_rebuilt, 0,
        "animation edit must never re-extract static geometry"
    );
    assert_eq!(stats.geometry_blobs_reused, 1);
    assert_eq!(stats.animation_prims_rebuilt, 1);
    assert_ne!(
        owned_entry(&next_index, "/SceneRoot/ArmRoot/ArmMesh").animation,
        owned_entry(&base_index, "/SceneRoot/ArmRoot/ArmMesh").animation
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/ArmRoot/ArmMesh").geometry,
        owned_entry(&base_index, "/SceneRoot/ArmRoot/ArmMesh").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn structural_add_uses_conservative_full_build_with_identical_output() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::define_prim(&live.stage, "/SceneRoot/GroupA/BoxC", "Mesh")?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxC",
        "points",
        "point3f[]",
        Value::Vec3fVec(vec![
            vec3f(0.0, 0.0, 0.0),
            vec3f(1.0, 0.0, 0.0),
            vec3f(0.0, 1.0, 0.0),
        ]),
    )?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxC",
        "faceVertexCounts",
        "int[]",
        Value::IntVec(vec![3]),
    )?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxC",
        "faceVertexIndices",
        "int[]",
        Value::IntVec(vec![0, 1, 2]),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?;
    let structural = SceneDeltaHint {
        base_revision_identity: base_desc.revision_identity,
        result_revision_identity: Some(revision_digest(dir.path(), scene_id)?),
        changes: vec![usd_bevy::StageChange {
            resynced: vec!["/SceneRoot/GroupA/BoxC".to_owned()],
            changed_info: vec![],
        }],
        truncated: false,
    };
    let hint = hint.unwrap_or(structural);
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        !stats.used_incremental,
        "unqualified structural edit requires full rebuild"
    );
    assert_eq!(
        stats.fallback_reason,
        Some(FullRebuildReason::StructuralResync)
    );
    assert!(
        owned_entry(&next_index, "/SceneRoot/GroupA/BoxC")
            .geometry
            .is_some()
    );
    assert_eq!(
        owned_entry(&next_index, "/SceneRoot/GroupB/BoxB").geometry,
        owned_entry(&base_index, "/SceneRoot/GroupB/BoxB").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn unknown_property_and_root_resync_fall_back_conservatively_to_full_build() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (base_desc, _, _) = build_and_publish(dir.path(), scene_id, None)?;

    // 1. Unrecognized property falls back cleanly to full rebuild.
    let mut hint = SceneDeltaHint {
        base_revision_identity: base_desc.revision_identity,
        result_revision_identity: None,
        changes: vec![usd_bevy::StageChange {
            resynced: Vec::new(),
            changed_info: vec!["/SceneRoot/GroupA/BoxA.mysteryOpaqueField".to_owned()],
        }],
        truncated: false,
    };
    // Edit file slightly so revision_identity differs and doesn't hit exact-revision reuse.
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("90min".to_owned()),
    )?;
    usd_bevy::authoring::save_stage_as(&live.stage, path.to_str().expect("utf8 path"))?;

    hint.result_revision_identity = Some(revision_digest(dir.path(), scene_id)?);
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;
    assert!(!stats.used_incremental);
    assert_eq!(
        stats.fallback_reason,
        Some(FullRebuildReason::UnrecognizedProperty)
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;

    // 2. Root resync "/" falls back cleanly to full rebuild.
    let live2 = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live2.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("180min".to_owned()),
    )?;
    usd_bevy::authoring::save_stage_as(&live2.stage, path.to_str().expect("utf8 path"))?;
    let root_hint = SceneDeltaHint {
        base_revision_identity: next_desc.revision_identity,
        result_revision_identity: Some(revision_digest(dir.path(), scene_id)?),
        changes: vec![usd_bevy::StageChange {
            resynced: vec!["/".to_owned()],
            changed_info: Vec::new(),
        }],
        truncated: false,
    };
    let (third_desc, third_index, third_stats) =
        build_and_publish(dir.path(), scene_id, Some(&root_hint))?;
    assert!(!third_stats.used_incremental);
    assert_eq!(
        third_stats.fallback_reason,
        Some(FullRebuildReason::RootResync)
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, third_desc.generation, &third_index)?;
    Ok(())
}

#[test]
fn unsaved_live_edits_and_transient_state_do_not_mutate_persistent_cache() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (base_desc, base_index, _) = build_and_publish(dir.path(), scene_id, None)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    // Apply an unsaved live edit in memory only.
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "xformOp:translate",
        "double3",
        Value::Vec3d(vec3d(99.0, 0.0, 0.0)),
    )?;
    // Persisted descriptor & index on disk must be completely untouched.
    let store = SceneCacheStore::new(dir.path());
    assert_eq!(store.load_descriptor(scene_id)?, Some(base_desc));
    assert_eq!(store.load_index(scene_id)?, Some(base_index));

    // Simulating a failed save (not clearing persisted changes) preserves the chain.
    let first_snapshot = live.snapshot_persisted_changes();
    assert!(!first_snapshot.is_empty());
    let second_snapshot = live.snapshot_persisted_changes();
    assert_eq!(first_snapshot, second_snapshot);
    Ok(())
}

#[test]
fn missing_or_corrupt_base_revision_falls_back_to_full_build_cleanly() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (base_desc, _, _) = build_and_publish(dir.path(), scene_id, None)?;

    // Corrupt the retained base revision index on disk.
    let base_key = base_desc
        .revision_identity
        .expect("base revision identity")
        .to_hex();
    let revision_store = ImmutableRevisionStore::new(dir.path());
    let corrupt_index_path = revision_store.revision_dir(&base_key).join("index.bin");
    fs::write(&corrupt_index_path, b"corrupted-json-payload")?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("240min".to_owned()),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted change must qualify");
    let (next_desc, next_index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;

    assert!(
        !stats.used_incremental,
        "corrupt base revision must fall back to full build"
    );
    assert_eq!(
        stats.fallback_reason,
        Some(FullRebuildReason::MissingBaseRevision)
    );
    assert_eq!(next_desc.state, SceneCacheState::Ready);
    assert_equivalent_to_full_build(dir.path(), scene_id, next_desc.generation, &next_index)?;
    Ok(())
}

#[test]
fn parent_scene_dependency_propagation_does_not_copy_child_geometry() -> Result<()> {
    let dir = tempdir()?;
    usd_git::Repository::init(dir.path())?;
    let parent_id = SceneId::new_v4();
    let child_id = SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Parent Child Incremental Project",
        ProjectRoot::Scene(parent_id),
        vec![
            SceneManifestEntry {
                id: parent_id,
                storage_key: StorageKey::new("parent-scene").expect("valid key"),
                display_name: "Parent Scene".to_owned(),
            },
            SceneManifestEntry {
                id: child_id,
                storage_key: StorageKey::new("child-scene").expect("valid key"),
                display_name: "Child Scene".to_owned(),
            },
        ],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(dir.path(), &manifest)?;
    author_scene_atomic(dir.path(), parent_id)?;
    let child_path = scene_path(dir.path(), child_id);
    if let Some(parent) = child_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        &child_path,
        TWO_BOX_SCENE_USDA.replace("__SCENE_ID__", &child_id.to_string()),
    )?;

    let parent_path = scene_path(dir.path(), parent_id);
    let member = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Scene(child_id),
        transform: ScenePlacementTransform::identity(),
        name: Some("Child Scene".to_owned()),
    };
    replace_scene_members_atomic(&parent_path, dir.path(), parent_id, &[member])?;

    let (_base_child_desc, base_child_index, _) = build_and_publish(dir.path(), child_id, None)?;
    let (_, base_parent_index, _) = build_and_publish(dir.path(), parent_id, None)?;
    // Parent Scene must reference Child Scene via ChildScene member entry without copying child geometry.
    assert!(
        base_parent_index
            .entries
            .iter()
            .all(|entry| entry.geometry.is_none()),
        "parent Scene must not duplicate child Scene geometry blobs"
    );

    // Verify expand_affected_targets propagates from child -> parent + ProjectRoot.
    let expanded = crate::cache::warming::expand_affected_targets(
        dir.path(),
        vec![ProjectCacheTarget::Scene {
            id: child_id.to_string(),
        }],
    );
    assert!(expanded.contains(&ProjectCacheTarget::Scene {
        id: child_id.to_string()
    }));
    assert!(expanded.contains(&ProjectCacheTarget::Scene {
        id: parent_id.to_string()
    }));
    assert!(expanded.contains(&ProjectCacheTarget::ProjectRoot));

    // Edit child BIM metadata, verify child updates incrementally and parent revision advances cleanly.
    let live = usd_bevy::LiveStage::open_document(&child_path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("90min".to_owned()),
    )?;
    let hint = save_with_qualified_delta(dir.path(), child_id, &child_path, &live)?
        .expect("child persisted change must qualify");
    let (next_child_desc, next_child_index, child_stats) =
        build_and_publish(dir.path(), child_id, Some(&hint))?;
    assert!(child_stats.used_incremental);
    assert_eq!(child_stats.geometry_prims_rebuilt, 0);
    assert_eq!(
        owned_entry(&next_child_index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&base_child_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_equivalent_to_full_build(
        dir.path(),
        child_id,
        next_child_desc.generation,
        &next_child_index,
    )?;

    let parent_identity = compute_scene_revision_identity(
        dir.path(),
        parent_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
    )?;
    let (next_parent_desc, next_parent_index, _) = build_and_publish(dir.path(), parent_id, None)?;
    assert_eq!(
        next_parent_desc.revision_identity,
        Some(parent_identity.digest())
    );
    assert!(
        next_parent_index
            .entries
            .iter()
            .all(|entry| entry.geometry.is_none()),
        "updated parent Scene must not duplicate child Scene geometry blobs"
    );
    Ok(())
}

#[test]
fn external_change_before_open_uses_actual_base_not_retained_pointer() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (a, a_index, _) = build_and_publish(dir.path(), scene_id, None)?;
    let external = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &external.stage,
        "/SceneRoot/GroupB/BoxB",
        "points",
        "point3f[]",
        Value::Vec3fVec(vec![
            vec3f(2.0, -2.0, 0.0),
            vec3f(6.0, -2.0, 0.0),
            vec3f(6.0, 2.0, 0.0),
            vec3f(2.0, 2.0, 0.0),
        ]),
    )?;
    usd_bevy::authoring::save_stage_as(&external.stage, path.to_str().expect("utf8 path"))?;
    let b = revision_digest(dir.path(), scene_id)?;
    assert_ne!(a.revision_identity, Some(b));
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("120min".to_owned()),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("B is the actual persisted notice base");
    assert_eq!(hint.base_revision_identity, Some(b));
    let (c, index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;
    assert!(!stats.used_incremental, "no retained B artifact exists");
    assert_ne!(
        owned_entry(&index, "/SceneRoot/GroupB/BoxB").geometry,
        owned_entry(&a_index, "/SceneRoot/GroupB/BoxB").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, c.generation, &index)
}

#[test]
fn consecutive_saves_merge_exact_intervals_and_reject_wrong_result() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (a, a_index, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "points",
        "point3f[]",
        Value::Vec3fVec(vec![
            vec3f(-2.0, -2.0, 0.0),
            vec3f(2.0, -2.0, 0.0),
            vec3f(2.0, 2.0, 0.0),
            vec3f(-2.0, 2.0, 0.0),
        ]),
    )?;
    let ab = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("first persisted interval");
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupB/BoxB",
        "xformOp:translate",
        "double3",
        Value::Vec3d(vec3d(20.0, 0.0, 0.0)),
    )?;
    let bc = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("second persisted interval on the same live stage");
    assert_eq!(ab.base_revision_identity, a.revision_identity);
    assert_eq!(ab.result_revision_identity, bc.base_revision_identity);
    assert!(SceneDeltaHint::coalesce(None, Some(bc.clone())).is_none());
    assert!(SceneDeltaHint::coalesce(Some(ab.clone()), None).is_none());
    assert!(SceneDeltaHint::coalesce(Some(bc.clone()), Some(ab.clone())).is_none());
    let ac = SceneDeltaHint::coalesce(Some(ab.clone()), Some(bc.clone()))
        .expect("adjacent qualified intervals merge");
    assert_eq!(ac.base_revision_identity, a.revision_identity);
    assert_eq!(ac.result_revision_identity, bc.result_revision_identity);
    // Wrong result must be rejected before the incremental builder. Do this
    // first so exact C reuse cannot mask the mismatch test.
    let (c, index, stats) = build_and_publish(dir.path(), scene_id, Some(&ab))?;
    assert!(!stats.used_incremental);
    assert_eq!(
        stats.fallback_reason,
        Some(FullRebuildReason::UnqualifiedChangeChain)
    );
    assert_ne!(
        owned_entry(&index, "/SceneRoot/GroupA/BoxA").geometry,
        owned_entry(&a_index, "/SceneRoot/GroupA/BoxA").geometry
    );
    assert_ne!(
        owned_entry(&index, "/SceneRoot/GroupB/BoxB").transform,
        owned_entry(&a_index, "/SceneRoot/GroupB/BoxB").transform
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, c.generation, &index)?;
    Ok(())
}

#[test]
fn consecutive_save_chain_reuses_original_base_without_intermediate_build() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_, a, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "points",
        "point3f[]",
        Value::Vec3fVec(vec![
            vec3f(-2.0, -2.0, 0.0),
            vec3f(2.0, -2.0, 0.0),
            vec3f(2.0, 2.0, 0.0),
            vec3f(-2.0, 2.0, 0.0),
        ]),
    )?;
    let ab = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupB/BoxB",
        "xformOp:translate",
        "double3",
        Value::Vec3d(vec3d(25.0, 0.0, 0.0)),
    )?;
    let bc = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?;
    let ac = SceneDeltaHint::coalesce(ab, bc).expect("adjacent intervals");
    let (c, index, stats) = build_and_publish(dir.path(), scene_id, Some(&ac))?;
    assert!(stats.used_incremental);
    assert_eq!(stats.geometry_prims_rebuilt, 1);
    assert_eq!(stats.geometry_blobs_reused, 1);
    assert_eq!(
        owned_entry(&index, "/SceneRoot/GroupB/BoxB").geometry,
        owned_entry(&a, "/SceneRoot/GroupB/BoxB").geometry
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, c.generation, &index)
}

#[test]
fn external_change_after_open_invalidates_persisted_notice_baseline() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (_, _, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    let external = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &external.stage,
        "/SceneRoot/GroupB/BoxB",
        "xformOp:translate",
        "double3",
        Value::Vec3d(vec3d(42.0, 0.0, 0.0)),
    )?;
    usd_bevy::authoring::save_stage_as(&external.stage, path.to_str().expect("utf8 path"))?;
    let external_bytes = fs::read(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("180min".to_owned()),
    )?;
    assert!(capture_scene_delta_base(dir.path(), scene_id, &live).is_none());

    // Canonical save rejects the stale baseline rather than clobbering external
    // bytes on disk, while reopening re-establishes a valid baseline for both
    // canonical persistence and incremental cache-delta qualification.
    let manifest = ManifestStore::read_validated(dir.path())?;
    let stale_baseline = live
        .canonical_root_baseline()
        .expect("opened stage has canonical baseline")
        .1;
    let conflict = crate::project::scene::timeline::save_scene_with_timelines_atomic(
        &live.stage,
        dir.path(),
        manifest.raw(),
        scene_id,
        &path,
        stale_baseline,
    )
    .expect_err("externally modified canonical scene must reject stale save");
    assert!(
        conflict
            .downcast_ref::<crate::project::scene::timeline::CanonicalPreimageConflict>()
            .is_some()
    );
    assert_eq!(fs::read(&path)?, external_bytes);

    let (_, _, _) = build_and_publish(dir.path(), scene_id, None)?;
    let reloaded = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &reloaded.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("180min".to_owned()),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &reloaded)?
        .expect("reloaded stage save must qualify cache delta");
    let (gen_after, index_after, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;
    assert!(stats.used_incremental);
    assert_equivalent_to_full_build(dir.path(), scene_id, gen_after.generation, &index_after)
}

#[test]
fn removed_shared_material_subtree_cannot_reuse_old_consumer_payload() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (a, index_a, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::remove_prim(&live.stage, "/SceneRoot/Looks/MatA")?;
    let base = capture_scene_delta_base(dir.path(), scene_id, &live);
    usd_bevy::authoring::save_stage_as(&live.stage, path.to_str().expect("utf8 path"))?;
    let _hint = complete_scene_delta_save(dir.path(), scene_id, &live, base).delta_hint;
    // Isolate structural classification even if composition changes already
    // made the production hint unavailable.
    let structural = SceneDeltaHint {
        base_revision_identity: a.revision_identity,
        result_revision_identity: Some(revision_digest(dir.path(), scene_id)?),
        changes: vec![usd_bevy::StageChange {
            resynced: vec!["/SceneRoot/Looks/MatA".to_owned()],
            changed_info: vec![],
        }],
        truncated: false,
    };
    let (b, index_b, stats) = build_and_publish(dir.path(), scene_id, Some(&structural))?;
    assert!(!stats.used_incremental);
    assert!(
        owned_entry(&index_a, "/SceneRoot/GroupA/BoxA")
            .material
            .is_some()
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, b.generation, &index_b)
}

#[test]
fn managed_timeline_save_qualifies_persisted_metadata_interval() -> Result<()> {
    // Explicit user range is preserved by the real canonical Scene save owner.
    let source = TWO_BOX_SCENE_USDA.replace(
        "    upAxis = \"Y\"",
        "    upAxis = \"Y\"\n    startTimeCode = 0\n    endTimeCode = 10",
    );
    let (dir, scene_id, path) = init_managed_scene_project(&source)?;
    let (a, _, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("120min".to_owned()),
    )?;
    assert!(live.try_freeze_authoring());
    let base = capture_scene_delta_base(dir.path(), scene_id, &live);
    let manifest = ManifestStore::read_validated(dir.path())?;
    let expected_preimage = live
        .canonical_root_baseline()
        .expect("opened stage has canonical baseline")
        .1;
    let result = crate::project::scene::timeline::save_scene_with_timelines_atomic(
        &live.stage,
        dir.path(),
        manifest.raw(),
        scene_id,
        &path,
        expected_preimage,
    );
    // The production helper is deliberately called only after canonical success.
    let hint = match result {
        Ok(_) => complete_scene_delta_save(dir.path(), scene_id, &live, base).delta_hint,
        Err(error) => {
            live.unfreeze_authoring();
            return Err(error);
        }
    };
    live.unfreeze_authoring();
    let hint = hint.expect("metadata save with preserved source interval must qualify");
    assert_eq!(hint.base_revision_identity, a.revision_identity);
    let (b, index, stats) = build_and_publish(dir.path(), scene_id, Some(&hint))?;
    assert!(stats.used_incremental);
    assert_eq!(stats.geometry_prims_rebuilt, 0);
    assert_equivalent_to_full_build(dir.path(), scene_id, b.generation, &index)
}

#[test]
fn incompatible_or_missing_interval_is_never_used_for_sparse_build() -> Result<()> {
    let (dir, scene_id, path) = init_managed_scene_project(TWO_BOX_SCENE_USDA)?;
    let (a, _, _) = build_and_publish(dir.path(), scene_id, None)?;
    let live = usd_bevy::LiveStage::open_document(&path)?;
    usd_bevy::authoring::set_attribute(
        &live.stage,
        "/SceneRoot/GroupA/BoxA",
        "bim:fireRating",
        "string",
        Value::String("120min".to_owned()),
    )?;
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?
        .expect("ordinary persisted interval");
    let target = compute_scene_revision_identity(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
    )?;
    let base = ImmutableRevisionStore::new(dir.path())
        .load_verified_revision_by_key(&a.revision_identity.expect("base digest").to_hex(), None)?
        .expect("verified retained base");
    assert!(hint.matches_revisions(&base.record.identity, &target));
    let mut incompatible = base.record.identity.clone();
    incompatible.projection_recipe_digest = HashDigest::new([0x19; 32]);
    let mut forged = hint.clone();
    forged.base_revision_identity = Some(incompatible.digest());
    assert!(!forged.matches_revisions(&incompatible, &target));
    let mut unknown = hint;
    unknown.result_revision_identity = None;
    let (b, index, stats) = build_and_publish(dir.path(), scene_id, Some(&unknown))?;
    assert!(!stats.used_incremental);
    assert_eq!(
        stats.fallback_reason,
        Some(FullRebuildReason::UnqualifiedChangeChain)
    );
    assert_equivalent_to_full_build(dir.path(), scene_id, b.generation, &index)
}

fn build_four_model_composed_scene_project(
    prims_per_model: usize,
) -> Result<(
    tempfile::TempDir,
    SceneId,
    std::path::PathBuf,
    Vec<SceneMember>,
    Vec<std::path::PathBuf>,
)> {
    use crate::project::models::wrapper::model_wrapper_path;
    use crate::project::storage::ProjectStorageLayout;
    use usd_project::{ModelId, ModelManifestEntry, ModelSourceKind};

    let dir = tempdir()?;
    usd_git::Repository::init(dir.path())?;
    let scene_id = SceneId::new_v4();
    let mut model_entries = Vec::new();
    let mut members = Vec::new();
    let mut model_sources = Vec::new();

    for index in 0..4 {
        let model_id = ModelId::new_v4();
        let key = StorageKey::new(format!("model-{index}")).expect("valid storage key");
        model_entries.push(ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: key,
            display_name: format!("Model {index}"),
            engineering_profile: None,
            source_baseline: None,
        });
        members.push(SceneMember {
            id: SceneMemberId::new_v4(),
            target: SceneMemberTarget::Model(model_id),
            name: Some(format!("Model {index}")),
            transform: ScenePlacementTransform::identity(),
        });
    }

    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Four Model Parity Project",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("federated-scene").expect("valid storage key"),
            display_name: "Federated Scene".to_owned(),
        }],
        model_entries,
    );
    ManifestStore::write_manifest_atomic(dir.path(), &manifest)?;
    let layout = ProjectStorageLayout::new(dir.path());

    for (index, model) in manifest.models.iter().enumerate() {
        let source_dir = layout.canonical_model_import_dir(model.id);
        fs::create_dir_all(&source_dir)?;
        let source_path = source_dir.join("model.usda");
        let mut usda = String::from(
            "#usda 1.0\n(\n    defaultPrim = \"Root\"\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\n\ndef Xform \"Root\"\n{\n",
        );
        for p in 0..prims_per_model {
            use std::fmt::Write as _;
            let _ = writeln!(
                usda,
                "    def Cube \"Part_{index}_{p}\" {{\n        double size = 1\n        custom string bim:tag = \"M{index}-P{p}\"\n    }}"
            );
        }
        usda.push_str("}\n");
        fs::write(&source_path, usda)?;
        model_sources.push(source_path.clone());

        let wrapper_path = model_wrapper_path(dir.path(), model.id);
        if let Some(parent) = wrapper_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let rel_source = crate::project::storage::authored_relative_project_asset_path(
            dir.path(),
            &wrapper_path,
            &source_path,
        )?;
        let wrapper_usda = format!(
            r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "ModelRoot" (
    customData = {{
        string "usdhub:modelId" = "{model_id}"
        int "usdhub:schemaVersion" = 1
    }}
)
{{
    def Xform "Source" (
        customData = {{
            string "usdhub:hierarchyRole" = "transparentSource"
        }}
        prepend references = @{rel_source}@</Root>
    )
    {{
    }}
}}
"#,
            model_id = model.id
        );
        fs::write(&wrapper_path, wrapper_usda)?;
    }

    let scene_file = author_scene_atomic(dir.path(), scene_id)?;
    replace_scene_members_atomic(&scene_file, dir.path(), scene_id, &members)?;
    Ok((dir, scene_id, scene_file, members, model_sources))
}

#[test]
fn sealed_delta_hint_and_save_avoid_full_reopen_and_match_open_document_identity() -> Result<()> {
    use crate::cache::identity::scene_revision_identity_from_snapshot;

    let (dir, scene_id, scene_file, members, model_sources) =
        build_four_model_composed_scene_project(400)?;
    let manifest = ManifestStore::read_validated(dir.path())?;
    let member0_path = crate::project::scene::authoring::scene_member_path(members[0].id);

    // Measure a single LiveStage::open_document baseline and capture ground-truth pre-save identity.
    let open_started = std::time::Instant::now();
    let live = usd_bevy::LiveStage::open_document(&scene_file)?;
    let open_elapsed = open_started.elapsed();
    let ground_truth_pre = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &live,
    )?;

    // Author a transform edit on Member 0 (same operation as ApplyImportReposition).
    let moved_1 = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(10.0, 2.0, -5.0))
            .to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live.stage, &member0_path, &moved_1)?;

    let preimage_1 = live
        .canonical_root_baseline()
        .expect("opened stage has canonical baseline")
        .1;
    let save_started = std::time::Instant::now();
    let base_1 = capture_scene_delta_base(dir.path(), scene_id, &live);
    let verification_1 = if base_1.is_some() {
        crate::project::scene::timeline::LiveClosureVerification::NonRootVerified
    } else {
        crate::project::scene::timeline::LiveClosureVerification::Unverified
    };
    let _updated = crate::project::scene::timeline::save_scene_with_timelines_atomic_with_live(
        &live,
        dir.path(),
        manifest.raw(),
        scene_id,
        &scene_file,
        preimage_1,
        verification_1,
    )?;
    let hint_1 = complete_scene_delta_save(dir.path(), scene_id, &live, base_1)
        .delta_hint
        .expect("transform save on 4-model composed scene must qualify delta hint");
    let save_elapsed = save_started.elapsed();

    // Ground-truth post-save identity via independent LiveStage::open_document.
    let reopened_1 = usd_bevy::LiveStage::open_document(&scene_file)?;
    let ground_truth_post_1 = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &reopened_1,
    )?;
    assert_eq!(
        hint_1.base_revision_identity,
        Some(ground_truth_pre.digest()),
        "fast delta base CacheRevisionIdentity must match LiveStage::open_document bit-for-bit"
    );
    assert_eq!(
        hint_1.result_revision_identity,
        Some(ground_truth_post_1.digest()),
        "fast delta target CacheRevisionIdentity must match LiveStage::open_document bit-for-bit"
    );
    assert!(
        save_elapsed < open_elapsed,
        "saving a 4-model composed scene must avoid full re-parses (save={save_elapsed:?} must be < open={open_elapsed:?})"
    );

    // Consecutive save #2 on the SAME live stage must match ground-truth revision identity bit-for-bit.
    let new_digest_1 = crate::project::scene::timeline::capture_canonical_file_digest(&scene_file)?;
    live.record_canonical_root_baseline(fs::canonicalize(&scene_file)?, new_digest_1);
    let moved_2 = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(-4.0, 7.5, 3.0)).to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live.stage, &member0_path, &moved_2)?;
    let hint_2 = save_with_qualified_delta(dir.path(), scene_id, &scene_file, &live)?
        .expect("consecutive save on 4-model scene must qualify");
    let reopened_2 = usd_bevy::LiveStage::open_document(&scene_file)?;
    let ground_truth_post_2 = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &reopened_2,
    )?;
    assert_eq!(
        hint_2.base_revision_identity, hint_1.result_revision_identity,
        "consecutive save base must match previous save target bit-for-bit"
    );
    assert_eq!(
        hint_2.result_revision_identity,
        Some(ground_truth_post_2.digest()),
        "consecutive save target must match LiveStage::open_document bit-for-bit"
    );

    // External root edit MUST invalidate capture_scene_delta_base.
    let saved_root_bytes = fs::read(&scene_file)?;
    let mut mutated_root = String::from_utf8(saved_root_bytes.clone())?;
    mutated_root.push_str("\n# external root disk edit\n");
    fs::write(&scene_file, &mutated_root)?;
    let moved_root_check = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(9.0, 1.0, 1.0)).to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live.stage, &member0_path, &moved_root_check)?;
    assert!(
        capture_scene_delta_base(dir.path(), scene_id, &live).is_none(),
        "external edit to the canonical root Scene file must invalidate capture_scene_delta_base"
    );
    fs::write(&scene_file, &saved_root_bytes)?;

    // External non-root model edit MUST invalidate capture_scene_delta_base.
    let original_model_bytes = fs::read(&model_sources[1])?;
    let mut mutated_model = String::from_utf8(original_model_bytes.clone())?;
    mutated_model.push_str("\n# external non-root disk edit\n");
    fs::write(&model_sources[1], &mutated_model)?;
    let moved_3 = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(1.0, 2.0, 3.0)).to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live.stage, &member0_path, &moved_3)?;
    assert!(
        capture_scene_delta_base(dir.path(), scene_id, &live).is_none(),
        "external edit to a referenced non-root model must invalidate capture_scene_delta_base"
    );

    // Restore non-root model, capture base cleanly, then mutate non-root model BETWEEN capture and complete.
    fs::write(&model_sources[1], &original_model_bytes)?;
    let live_mid = usd_bevy::LiveStage::open_document(&scene_file)?;
    usd_bevy::live::author_transform_matrix(&live_mid.stage, &member0_path, &moved_3)?;
    let base_mid = capture_scene_delta_base(dir.path(), scene_id, &live_mid)
        .expect("restored non-root model must qualify capture_scene_delta_base");
    usd_bevy::authoring::save_stage_as(&live_mid.stage, scene_file.to_str().expect("utf8 path"))?;
    fs::write(&model_sources[1], &mutated_model)?;
    let mid_qualification =
        complete_scene_delta_save(dir.path(), scene_id, &live_mid, Some(base_mid));
    assert!(
        mid_qualification.delta_hint.is_none(),
        "external non-root edit between capture and complete must invalidate SceneDeltaHint"
    );
    assert!(
        mid_qualification.precomputed_identities.is_empty(),
        "external non-root edit between capture and complete must fail closed on precomputed identities"
    );
    assert!(
        live_mid.persisted_source_root_bytes().is_none(),
        "failed complete_scene_delta_save must clear persisted notice baseline"
    );

    // Variant-bearing scene parity: CacheRevisionIdentity must still match LiveStage::open_document bit-for-bit.
    let variant_usda = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def Xform "VariantNode" (
        variants = {
            string lod = "high"
        }
        prepend variantSets = "lod"
    )
    {
        custom string bim:fireRating = "60min"
        variantSet "lod" = {
            "high" {
                def Cube "Box" { double size = 2 }
            }
            "low" {
                def Cube "Box" { double size = 1 }
            }
        }
    }
}
"#;
    let (vdir, vscene_id, vpath) = init_managed_scene_project(variant_usda)?;
    let vlive = usd_bevy::LiveStage::open_document(&vpath)?;
    let v_pre = scene_revision_identity_from_snapshot(
        vdir.path(),
        vscene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &vlive,
    )?;
    usd_bevy::authoring::set_attribute(
        &vlive.stage,
        "/SceneRoot/VariantNode",
        "bim:fireRating",
        "string",
        Value::String("120min".to_owned()),
    )?;
    let vhint = save_with_qualified_delta(vdir.path(), vscene_id, &vpath, &vlive)?
        .expect("variant-bearing scene metadata edit must qualify");
    let vreopened = usd_bevy::LiveStage::open_document(&vpath)?;
    let v_post = scene_revision_identity_from_snapshot(
        vdir.path(),
        vscene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &vreopened,
    )?;
    assert_eq!(vhint.base_revision_identity, Some(v_pre.digest()));
    assert_eq!(vhint.result_revision_identity, Some(v_post.digest()));
    Ok(())
}

#[test]
fn clearing_root_asset_attribute_invalidates_delta_hint_and_matches_reopened_identity() -> Result<()>
{
    use crate::cache::identity::scene_revision_identity_from_snapshot;

    let asset_usda = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def Scope "Looks"
    {
        def Material "MatA"
        {
            def Shader "Shader"
            {
                uniform token info:id = "UsdUVTexture"
                asset inputs:file = @./tex.png@
            }
        }
    }
}
"#;
    let (dir, scene_id, path) = init_managed_scene_project(asset_usda)?;
    let tex_path = path.parent().expect("scene parent dir").join("tex.png");
    fs::write(&tex_path, b"fake-png-bytes")?;
    let tex_canonical = fs::canonicalize(&tex_path)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    assert!(
        live.opened_source_files()
            .is_some_and(|files| files.contains_key(&tex_canonical)),
        "opened stage closure must include referenced root-layer asset file"
    );
    let pre_identity = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &live,
    )?;

    let cleared = usd_bevy::authoring::clear_attribute(
        &live.stage,
        "/SceneRoot/Looks/MatA/Shader",
        "inputs:file",
    )?;
    assert!(
        cleared,
        "clearing existing root-layer asset attribute must report true"
    );

    assert!(
        capture_scene_delta_base(dir.path(), scene_id, &live).is_none(),
        "clearing an existing root-layer asset attribute must invalidate capture_scene_delta_base"
    );
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?;
    assert!(
        hint.is_none(),
        "clearing an existing root-layer asset attribute must fall back to full cache rebuild"
    );
    assert!(
        live.persisted_source_root_bytes().is_none(),
        "unqualified asset removal save must clear persisted notice baseline"
    );

    let reopened = usd_bevy::LiveStage::open_document(&path)?;
    assert!(
        reopened
            .opened_source_files()
            .is_some_and(|files| !files.contains_key(&tex_canonical)),
        "reopened stage closure must drop the cleared asset file"
    );
    let reopened_identity = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &reopened,
    )?;
    assert_ne!(
        reopened_identity.digest(),
        pre_identity.digest(),
        "reopened CacheRevisionIdentity must reflect dropped asset dependency"
    );
    Ok(())
}

#[test]
fn editing_asset_time_samples_and_nested_asset_dictionary_invalidate_delta_hint() -> Result<()> {
    use crate::cache::identity::scene_revision_identity_from_snapshot;

    let time_samples_usda = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def Scope "Looks"
    {
        def Material "MatA"
        {
            def Shader "Shader"
            {
                uniform token info:id = "UsdUVTexture"
                asset inputs:file.timeSamples = {
                    0: @./frame0.png@,
                }
            }
        }
    }
}
"#;
    let (dir, scene_id, path) = init_managed_scene_project(time_samples_usda)?;
    let parent = path.parent().expect("scene parent dir");
    let frame0 = parent.join("frame0.png");
    let frame1 = parent.join("frame1.png");
    fs::write(&frame0, b"frame-0")?;
    fs::write(&frame1, b"frame-1")?;
    let frame0_canonical = fs::canonicalize(&frame0)?;
    let frame1_canonical = fs::canonicalize(&frame1)?;

    let live = usd_bevy::LiveStage::open_document(&path)?;
    assert!(
        live.opened_source_files().is_some_and(|files| {
            files.contains_key(&frame0_canonical) && !files.contains_key(&frame1_canonical)
        }),
        "opened stage closure must track initial timeSample asset"
    );
    let pre_identity = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &live,
    )?;

    let attr = live
        .stage
        .attribute(sdf::path("/SceneRoot/Looks/MatA/Shader.inputs:file")?)?;
    attr.set_at(
        Value::AssetPath(sdf::AssetPath::new("./frame1.png")),
        TimeCode::new(10.0),
    )?;

    assert!(
        capture_scene_delta_base(dir.path(), scene_id, &live).is_none(),
        "editing an asset-typed timeSamples attribute must invalidate capture_scene_delta_base"
    );
    let hint = save_with_qualified_delta(dir.path(), scene_id, &path, &live)?;
    assert!(
        hint.is_none(),
        "editing an asset-typed timeSamples attribute must fall back to full cache rebuild"
    );
    let reopened = usd_bevy::LiveStage::open_document(&path)?;
    assert!(
        reopened
            .opened_source_files()
            .is_some_and(|files| files.contains_key(&frame1_canonical)),
        "reopened stage closure must include newly authored timeSample asset"
    );
    let reopened_identity = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        default_config_hash(),
        &reopened,
    )?;
    assert_ne!(
        reopened_identity.digest(),
        pre_identity.digest(),
        "reopened CacheRevisionIdentity must reflect newly authored timeSample asset"
    );

    // Nested Dictionary holding an AssetPath inside attribute customData:
    // both removing a baseline nested asset and authoring a live nested asset
    // must invalidate the fast delta hint.
    let nested_dict_usda = r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "SceneRoot" (
    customData = {
        string "usdhub:sceneId" = "__SCENE_ID__"
        int "usdhub:schemaVersion" = 1
    }
)
{
    def Scope "Looks"
    {
        def Material "MatA"
        {
            def Shader "Shader"
            {
                custom string custom:meta = "v1" (
                    customData = {
                        dictionary nested = {
                            asset refTex = @./nested.png@
                        }
                    }
                )
                custom string custom:label = "plain"
            }
        }
    }
}
"#;
    let (ndir, nscene_id, npath) = init_managed_scene_project(nested_dict_usda)?;
    let nparent = npath.parent().expect("scene parent dir");
    let nested_tex = nparent.join("nested.png");
    let added_tex = nparent.join("added.png");
    fs::write(&nested_tex, b"nested-bytes")?;
    fs::write(&added_tex, b"added-bytes")?;
    let nested_canonical = fs::canonicalize(&nested_tex)?;
    let added_canonical = fs::canonicalize(&added_tex)?;

    let nlive = usd_bevy::LiveStage::open_document(&npath)?;
    assert!(
        nlive
            .opened_source_files()
            .is_some_and(|files| files.contains_key(&nested_canonical)),
        "opened stage closure must discover nested dictionary AssetPath inside attribute customData"
    );
    assert!(
        usd_bevy::authoring::clear_attribute(
            &nlive.stage,
            "/SceneRoot/Looks/MatA/Shader",
            "custom:meta",
        )?,
        "clearing attribute with nested customData AssetPath must report true"
    );
    assert!(
        capture_scene_delta_base(ndir.path(), nscene_id, &nlive).is_none(),
        "clearing an attribute whose baseline customData held a nested AssetPath must invalidate delta base"
    );
    assert!(
        save_with_qualified_delta(ndir.path(), nscene_id, &npath, &nlive)?.is_none(),
        "saving cleared nested-asset attribute must fall back to full rebuild"
    );

    let nlive_add = usd_bevy::LiveStage::open_document(&npath)?;
    assert!(
        nlive_add
            .opened_source_files()
            .is_some_and(|files| !files.contains_key(&nested_canonical)),
        "reopened stage must drop removed nested dictionary asset"
    );
    nlive_add
        .stage
        .attribute(sdf::path("/SceneRoot/Looks/MatA/Shader.custom:label")?)?
        .update_metadata("customData", |_| {
            let mut inner = openusd::vt::Dictionary::new();
            inner.insert(
                "addedTex".to_owned(),
                Value::AssetPath(sdf::AssetPath::new("./added.png")),
            );
            let mut outer = openusd::vt::Dictionary::new();
            outer.insert("nested".to_owned(), Value::Dictionary(inner));
            Some(Value::Dictionary(outer))
        })?;
    assert!(
        capture_scene_delta_base(ndir.path(), nscene_id, &nlive_add).is_none(),
        "authoring a nested Dictionary AssetPath in attribute customData must invalidate delta base"
    );
    assert!(
        save_with_qualified_delta(ndir.path(), nscene_id, &npath, &nlive_add)?.is_none(),
        "saving newly authored nested-asset customData must fall back to full rebuild"
    );
    let nreopened = usd_bevy::LiveStage::open_document(&npath)?;
    assert!(
        nreopened
            .opened_source_files()
            .is_some_and(|files| files.contains_key(&added_canonical)),
        "reopened stage must discover newly authored nested dictionary asset"
    );
    Ok(())
}

#[test]
fn save_owner_document_avoids_double_reopen_during_cache_invalidation() -> Result<()> {
    use crate::cache::ProjectCacheIdentity;
    use crate::cache::changes::PrecomputedAdvanceIdentity;
    use crate::cache::identity::scene_revision_identity_from_snapshot;
    use crate::cache::sync::PendingIntentStore;

    let (dir, scene_id, scene_file, members, model_sources) =
        build_four_model_composed_scene_project(400)?;
    assert_eq!(
        scene_file,
        dir.path().join("federated-scene.usda"),
        "root-named scene layout must place the root scene directly at <project_root>/<storage_key>.usda"
    );
    let member0_path = crate::project::scene::authoring::scene_member_path(members[0].id);

    let open_started = std::time::Instant::now();
    let live = usd_bevy::LiveStage::open_document(&scene_file)?;
    let open_elapsed = open_started.elapsed();

    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(15.0, -2.0, 7.0))
            .to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live.stage, &member0_path, &moved)?;

    let mut world = bevy::prelude::World::new();
    world.insert_non_send(live);
    world.insert_resource(crate::viewport::stage::StageHandle {
        path: scene_file.clone(),
        error: None,
    });
    world.insert_resource(crate::viewport::stage::SceneCacheOwnershipContext {
        project_root: dir.path().to_path_buf(),
        scene_id,
        config_hash: default_config_hash(),
    });

    let warm_queue = crate::cache::warming::ProjectCacheWarmQueue::default();
    warm_queue.shutdown_without_waiting();

    let save_started = std::time::Instant::now();
    crate::api::save_owner_document(&mut world, &warm_queue)?;
    let save_elapsed = save_started.elapsed();

    assert!(
        save_elapsed < open_elapsed,
        "managed Scene save + cache invalidation must avoid synchronous LiveStage::open_document (save={save_elapsed:?}, single_open={open_elapsed:?})"
    );

    // Independent ground-truth digests via LiveStage::open_document for BOTH Scene and ProjectRoot.
    let config_hash = default_config_hash();
    let reopened = usd_bevy::LiveStage::open_document(&scene_file)?;
    let expected_scene_identity = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        config_hash,
        &reopened,
    )?;
    let expected_project_identity = ProjectCacheIdentity::for_project(
        dir.path(),
        ProjectCacheTarget::ProjectRoot,
        RuntimeProfile::NativeMedium,
        config_hash,
    )?;
    let expected_project_revision =
        expected_project_identity.revision_digest_from_snapshot(dir.path(), Some(&reopened))?;

    // Verify exact persisted pending/project.json, pending/scene_*.json, and Scene descriptor.json.
    let pending = PendingIntentStore::new(dir.path());
    let scene_target = ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    let project_intent = pending
        .load_record(&ProjectCacheTarget::ProjectRoot)?
        .expect("pending/project.json must be recorded after save");
    assert_eq!(
        project_intent.desired_source_hash,
        Some(expected_project_identity.target_content_hash),
        "pending/project.json desired_source_hash must match LiveStage::open_document bit-for-bit"
    );
    assert_eq!(
        project_intent.desired_revision_identity,
        Some(expected_project_revision),
        "pending/project.json desired_revision_identity must match LiveStage::open_document bit-for-bit"
    );

    let scene_intent = pending
        .load_record(&scene_target)?
        .expect("pending/scene_*.json must be recorded after save");
    assert_eq!(
        scene_intent.desired_source_hash,
        Some(expected_scene_identity.source_closure_digest),
        "pending/scene_*.json desired_source_hash must match LiveStage::open_document bit-for-bit"
    );
    assert_eq!(
        scene_intent.desired_revision_identity,
        Some(expected_scene_identity.digest()),
        "pending/scene_*.json desired_revision_identity must match LiveStage::open_document bit-for-bit"
    );

    let scene_store = SceneCacheStore::new(dir.path());
    let invalidated_descriptor = scene_store
        .load_descriptor(scene_id)?
        .expect("descriptor.json must exist after save invalidation");
    assert_eq!(invalidated_descriptor.generation, scene_intent.generation);
    assert_eq!(invalidated_descriptor.state, SceneCacheState::Building);
    assert_eq!(invalidated_descriptor.config_hash, config_hash);

    // Building and publishing that exact generation must commit descriptor.json with the exact digest.
    let mut ready_descriptor = invalidated_descriptor.clone();
    ready_descriptor.state = SceneCacheState::Ready;
    let _ = build_and_publish_managed_scene_cache_generation_with_delta(
        dir.path(),
        &ready_descriptor,
        None,
        &crate::cache::layer_mirror::active_binary_backing_qualification(),
    )?
    .expect("precomputed generation must match fresh open_document and commit cleanly");
    let committed_descriptor = scene_store
        .load_descriptor(scene_id)?
        .expect("committed descriptor.json must exist");
    assert_eq!(committed_descriptor.state, SceneCacheState::Ready);
    assert_eq!(
        committed_descriptor.revision_identity,
        Some(expected_scene_identity.digest())
    );
    assert_eq!(
        committed_descriptor.source_content_hash,
        Some(expected_scene_identity.source_closure_digest)
    );

    // Precomputed Scene + ProjectRoot identities must ALSO be produced when delta_base is None.
    let live_no_base = usd_bevy::LiveStage::open_document(&scene_file)?;
    let moved_no_base = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(-9.0, 4.0, 2.5)).to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live_no_base.stage, &member0_path, &moved_no_base)?;
    usd_bevy::authoring::save_stage_as(
        &live_no_base.stage,
        scene_file.to_str().expect("utf8 path"),
    )?;
    let no_base_qualification =
        complete_scene_delta_save(dir.path(), scene_id, &live_no_base, None);
    assert!(
        no_base_qualification.delta_hint.is_none(),
        "delta_base == None must not fabricate a delta hint"
    );
    let reopened_no_base = usd_bevy::LiveStage::open_document(&scene_file)?;
    let expected_scene_no_base = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        config_hash,
        &reopened_no_base,
    )?;
    let expected_project_no_base_id = ProjectCacheIdentity::for_project(
        dir.path(),
        ProjectCacheTarget::ProjectRoot,
        RuntimeProfile::NativeMedium,
        config_hash,
    )?;
    let expected_project_no_base_rev = expected_project_no_base_id
        .revision_digest_from_snapshot(dir.path(), Some(&reopened_no_base))?;
    assert_eq!(
        no_base_qualification
            .precomputed_identities
            .get(&scene_target.key()),
        Some(&PrecomputedAdvanceIdentity::Scene(
            expected_scene_no_base.clone()
        )),
        "delta_base == None must still precompute exact Scene CacheRevisionIdentity"
    );
    assert_eq!(
        no_base_qualification
            .precomputed_identities
            .get(&ProjectCacheTarget::ProjectRoot.key()),
        Some(&PrecomputedAdvanceIdentity::Project {
            config_hash,
            target_content_hash: expected_project_no_base_id.target_content_hash,
            revision_digest: expected_project_no_base_rev,
        }),
        "delta_base == None must still precompute exact ProjectRoot revision digest"
    );

    // Enqueueing with those precomputed identities updates pending/project.json and pending/scene_*.json.
    let _ = warm_queue.enqueue_targets_for_mutation_with_hints_and_identities(
        dir.path(),
        vec![scene_target.clone(), ProjectCacheTarget::ProjectRoot],
        std::collections::HashMap::new(),
        no_base_qualification.precomputed_identities,
    )?;
    assert_eq!(
        pending
            .load_record(&scene_target)?
            .expect("updated pending scene")
            .desired_revision_identity,
        Some(expected_scene_no_base.digest())
    );
    assert_eq!(
        pending
            .load_record(&ProjectCacheTarget::ProjectRoot)?
            .expect("updated pending project")
            .desired_revision_identity,
        Some(expected_project_no_base_rev)
    );

    // Fail-closed: an external non-root model change forces empty precomputed_identities
    // and safe fallback to LiveStage::open_document during enqueue.
    let live_external = usd_bevy::LiveStage::open_document(&scene_file)?;
    let moved_ext = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(3.0, 6.0, -1.0)).to_cols_array(),
    );
    usd_bevy::live::author_transform_matrix(&live_external.stage, &member0_path, &moved_ext)?;
    usd_bevy::authoring::save_stage_as(
        &live_external.stage,
        scene_file.to_str().expect("utf8 path"),
    )?;
    let mut mutated_model = fs::read_to_string(&model_sources[0])?;
    mutated_model.push_str("\n# external non-root edit before qualification\n");
    fs::write(&model_sources[0], mutated_model)?;

    let failed_qualification =
        complete_scene_delta_save(dir.path(), scene_id, &live_external, None);
    assert!(
        failed_qualification.precomputed_identities.is_empty(),
        "external non-root change must fail closed to empty precomputed_identities"
    );
    let _ = warm_queue.enqueue_targets_for_mutation_with_hints_and_identities(
        dir.path(),
        vec![scene_target.clone(), ProjectCacheTarget::ProjectRoot],
        std::collections::HashMap::new(),
        failed_qualification.precomputed_identities,
    )?;
    let reopened_ext = usd_bevy::LiveStage::open_document(&scene_file)?;
    let expected_scene_ext = scene_revision_identity_from_snapshot(
        dir.path(),
        scene_id,
        RuntimeProfile::NativeMedium,
        config_hash,
        &reopened_ext,
    )?;
    let expected_project_ext = ProjectCacheIdentity::for_project(
        dir.path(),
        ProjectCacheTarget::ProjectRoot,
        RuntimeProfile::NativeMedium,
        config_hash,
    )?
    .revision_digest_from_snapshot(dir.path(), Some(&reopened_ext))?;
    assert_eq!(
        pending
            .load_record(&scene_target)?
            .expect("fallback pending scene")
            .desired_revision_identity,
        Some(expected_scene_ext.digest()),
        "fail-closed fallback must recompute exact Scene digest via open_document"
    );
    assert_eq!(
        pending
            .load_record(&ProjectCacheTarget::ProjectRoot)?
            .expect("fallback pending project")
            .desired_revision_identity,
        Some(expected_project_ext),
        "fail-closed fallback must recompute exact ProjectRoot digest via open_document"
    );
    Ok(())
}
