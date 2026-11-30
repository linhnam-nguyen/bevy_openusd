use super::*;
use crate::cache::contract::{
    CachedTransform, SCENE_CACHE_INDEX_SCHEMA_VERSION, SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
    SceneCacheAddress, SceneCacheEntry, SceneCacheEntryKind, SceneCacheOccurrence,
};
use tempfile::tempdir;

#[test]
fn timeline_domain_is_revision_scoped_and_corrupt_data_is_rejected() -> Result<()> {
    let directory = tempdir()?;
    let mut service = crate::project::service::ProjectApplicationService::open(
        directory.path().join("registry.json"),
    )?;
    service.create_project(directory.path(), "Timeline sidecar")?;
    let project_root = directory.path().join("Timeline sidecar");
    assert!(service.wait_for_cache_idle(&project_root));
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)?;
    let usd_project::ProjectRoot::Scene(scene_id) = manifest.raw().root else {
        anyhow::bail!("test Project needs its protected root Scene");
    };
    let config_hash = HashDigest::new([1; HashDigest::BYTE_LEN]);
    let store = SceneCacheStore::new(&project_root);
    let generation = store.advance_generation(scene_id, config_hash)?;
    let revision = crate::cache::identity::compute_scene_revision_identity(
        &project_root,
        scene_id,
        viewport_protocol::RuntimeProfile::NativeMedium,
        config_hash,
    )?;
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, generation, config_hash);
    descriptor.state = SceneCacheState::Partial;
    descriptor.source_content_hash = Some(revision.source_closure_digest);
    descriptor.revision_identity = Some(revision.digest());
    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation,
        entries: Vec::new(),
    };
    let published = store.publish_generation(&descriptor, &index, &spatial)?;
    let domain = crate::cache::scene::payload::SceneTimelineDomain {
        start_time_code: 10.0,
        end_time_code: 58.0,
        time_codes_per_second: 24.0,
    };
    assert!(store.load_timeline_domain(&published)?.is_none());
    store.publish_timeline_domain(&published, &domain)?;
    assert_eq!(store.load_timeline_domain(&published)?, Some(domain));
    let mut stale = published.clone();
    stale.revision_identity = Some(HashDigest::new([9; HashDigest::BYTE_LEN]));
    assert!(store.load_timeline_domain(&stale)?.is_none());
    let path = store
        .layout
        .scene_cache_index_path(scene_id)
        .with_extension("timeline.json");
    let mut record: CachedSceneTimeline = serde_json::from_slice(&fs::read(&path)?)?;
    record.payload_digest = HashDigest::new([17; HashDigest::BYTE_LEN]);
    fs::write(&path, serde_json::to_vec(&record)?)?;
    assert!(store.load_timeline_domain(&published)?.is_none());
    fs::write(&path, b"corrupt")?;
    assert!(store.load_timeline_domain(&published).is_err());
    Ok(())
}

#[test]
fn partial_scene_activation_reads_descriptor_and_index_before_stage_open() {
    let directory = tempdir().expect("Scene cache test directory");
    let scene_id = SceneId::new_v4();
    let config_hash = HashDigest::new([1; HashDigest::BYTE_LEN]);
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, 7, config_hash);
    descriptor.state = SceneCacheState::Partial;
    descriptor.source_content_hash = Some(HashDigest::new([2; HashDigest::BYTE_LEN]));
    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 7,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 7,
        entries: Vec::new(),
    };
    let store = SceneCacheStore::new(directory.path());
    let published = store
        .publish_generation(&descriptor, &index, &spatial)
        .expect("publish Partial Scene cache");

    let activation = store
        .load_activation(scene_id)
        .expect("load Scene activation metadata")
        .expect("Partial Scene cache is usable");
    assert_eq!(activation.descriptor, published);
    assert_eq!(activation.index, index);

    descriptor.state = SceneCacheState::Building;
    store
        .publish_descriptor(&descriptor)
        .expect("publish Building descriptor");
    assert!(
        store
            .load_activation(scene_id)
            .expect("probe Building Scene cache")
            .is_none()
    );
}

#[test]
fn managed_generation_cas_rejects_same_generation_descriptor_mutation() {
    let directory = tempdir().expect("Scene cache test directory");
    let scene_id = SceneId::new_v4();
    let config_hash = HashDigest::new([3; HashDigest::BYTE_LEN]);
    let descriptor = SceneCacheDescriptorV3::invalidated(scene_id, 11, config_hash);
    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 11,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 11,
        entries: Vec::new(),
    };
    let store = SceneCacheStore::new(directory.path());
    let published = store
        .publish_generation(&descriptor, &index, &spatial)
        .expect("publish expected Scene generation");

    let mut stale_expected = published.clone();
    stale_expected.config_hash = HashDigest::new([4; HashDigest::BYTE_LEN]);
    stale_expected.source_content_hash = Some(HashDigest::new([5; HashDigest::BYTE_LEN]));
    stale_expected.state = SceneCacheState::Ready;
    assert!(
        store
            .publish_generation_if_current(&stale_expected, &published, &index, &spatial)
            .expect("compare descriptor")
            .is_none()
    );
}

#[test]
fn concurrent_distinct_payload_cas_loser_preserves_winner_for_retry() {
    let directory = tempdir().expect("Scene cache test directory");
    let scene_id = SceneId::new_v4();
    let mut descriptor = SceneCacheDescriptorV3::invalidated(
        scene_id,
        12,
        HashDigest::new([6; HashDigest::BYTE_LEN]),
    );
    descriptor.state = SceneCacheState::Partial;
    let empty = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 12,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 12,
        entries: Vec::new(),
    };
    let store = SceneCacheStore::new(directory.path());
    let expected = store
        .publish_generation(&descriptor, &empty, &spatial)
        .expect("publish expected generation");
    let winner_index = SceneCacheIndex {
        entries: vec![owned_entry(scene_id, "/SceneRoot/Winner")],
        ..empty.clone()
    };
    let winner_descriptor = store
        .publish_generation_if_current(&expected, &expected, &winner_index, &spatial)
        .expect("publish first distinct payload")
        .expect("first payload wins CAS");

    let loser_index = SceneCacheIndex {
        entries: vec![owned_entry(scene_id, "/SceneRoot/ZLoser")],
        ..empty
    };
    assert!(
        store
            .publish_generation_if_current(&expected, &winner_descriptor, &loser_index, &spatial)
            .expect("compare loser descriptor")
            .is_none()
    );
    let mut retry_entries = winner_index.entries.clone();
    retry_entries.extend(loser_index.entries);
    let retry_index = SceneCacheIndex {
        entries: retry_entries,
        ..winner_index
    };
    assert!(
        store
            .publish_generation_if_current(
                &winner_descriptor,
                &winner_descriptor,
                &retry_index,
                &spatial,
            )
            .expect("retry loser against current winner")
            .is_some()
    );
    let current = store
        .load_activation(scene_id)
        .expect("load winning activation")
        .expect("winning activation remains published");
    let paths = current
        .index
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            SceneCacheEntryKind::OwnedPrim { prim_path } => Some(prim_path.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(paths, ["/SceneRoot/Winner", "/SceneRoot/ZLoser"]);
}

fn owned_entry(scene_id: SceneId, path: &str) -> SceneCacheEntry {
    SceneCacheEntry {
        address: SceneCacheAddress {
            scene_id,
            occurrence: SceneCacheOccurrence::PrimPath(path.to_owned()),
        },
        parent: None,
        transform: CachedTransform::Placement(usd_project::ScenePlacementTransform::IDENTITY),
        bounds: None,
        cacheable: false,
        bim_enabled: false,
        geometry: None,
        material: None,
        animation: None,
        semantic_key: None,
        kind: SceneCacheEntryKind::OwnedPrim {
            prim_path: path.to_owned(),
        },
        content_hash: None,
        hierarchy: Default::default(),
    }
}
