use super::*;
use std::collections::HashMap;
use usd_model::{SemanticSnapshot, SnapshotId, SnapshotSource};
use usd_semantic::SemanticConfig;

fn candidate(
    generation: u64,
    config: SemanticConfig,
    snapshot: Option<SemanticSnapshot>,
) -> CandidateReadModel {
    CandidateReadModel {
        descriptor: SceneCacheDescriptorV3::invalidated(
            usd_project::SceneId::new_v4(),
            1,
            config.hash(),
        ),
        metadata_prepared: true,
        source_proof: None,
        info: StageInfo {
            activation_generation: generation,
            ..Default::default()
        },
        index: SceneAnchorIndex::default(),
        projection: CurrentHierarchyProjection::empty(HierarchySource::Prim, 0),
        selection: SelectedTargets::default(),
        selected_prim: SelectedPrim::default(),
        semantic: SemanticSyncState::from_cached_read_model(config, snapshot, generation),
    }
}

#[test]
fn late_metadata_cannot_restore_a_retired_candidate_or_replace_a_newer_one() {
    let config = SemanticConfig::default();
    let mut world = World::new();
    candidate(2, config.clone(), Some(snapshot(&config))).install_if_pending(&mut world);
    assert!(!world.contains_resource::<CandidateReadModel>());

    let mut pending = candidate(3, config.clone(), None);
    pending.metadata_prepared = false;
    let descriptor = pending.descriptor.clone();
    pending.install_pending(&mut world);
    let mut stale = candidate(2, config.clone(), Some(snapshot(&config)));
    stale.descriptor = descriptor.clone();
    stale.install_if_pending(&mut world);
    assert!(
        world
            .resource::<CandidateReadModel>()
            .semantic
            .snapshot()
            .is_none()
    );

    let mut ready = candidate(3, config.clone(), Some(snapshot(&config)));
    ready.descriptor = descriptor;
    ready.install_if_pending(&mut world);
    assert!(
        world
            .resource::<CandidateReadModel>()
            .semantic
            .snapshot()
            .is_some()
    );
}

fn snapshot(config: &SemanticConfig) -> SemanticSnapshot {
    SemanticSnapshot {
        snapshot_id: SnapshotId("qualified-fixture".to_owned()),
        source: SnapshotSource::Working {
            session: "fixture".to_owned(),
            live_revision: 0,
        },
        config_hash: config.hash(),
        entities: HashMap::new(),
    }
}

#[test]
fn candidate_removal_is_generation_scoped_and_preserves_canonical_state() {
    let mut world = World::new();
    world.insert_resource(StageInfo {
        activation_generation: 1,
        ..Default::default()
    });
    world.insert_resource(SemanticSyncState::default());
    let config = SemanticConfig::default();
    world.insert_resource(candidate(2, config.clone(), Some(snapshot(&config))));
    assert!(CandidateReadModel::take(&mut world, 1).is_none());
    assert!(
        world
            .resource::<CandidateReadModel>()
            .semantic
            .snapshot()
            .is_some()
    );
    assert!(
        world
            .resource::<CandidateReadModel>()
            .semantic
            .shared_bim_index()
            .is_some()
    );
    assert!(world.resource::<SemanticSyncState>().snapshot().is_none());
    assert_eq!(world.resource::<StageInfo>().activation_generation, 1);
    assert!(CandidateReadModel::take(&mut world, 2).is_some());
    assert!(!world.contains_resource::<CandidateReadModel>());
    assert_eq!(world.resource::<StageInfo>().activation_generation, 1);
}

#[test]
fn incompatible_semantic_configuration_does_not_publish_cached_properties() {
    let config = SemanticConfig::default();
    let mut different = config.clone();
    different.include_custom_properties = !different.include_custom_properties;
    let candidate = candidate(3, different, Some(snapshot(&config)));
    assert_eq!(candidate.semantic.activation_generation(), 3);
    assert!(candidate.semantic.snapshot().is_none());
    assert!(candidate.semantic.shared_bim_index().is_none());
}

#[test]
fn empty_prepared_result_cannot_replace_pending_plane_after_config_change() {
    let matching = SemanticConfig::default();
    let mut different = matching.clone();
    different.include_custom_properties = !different.include_custom_properties;
    let mut world = World::new();
    world.insert_resource(SemanticSyncState::with_config(different.clone()));
    assert_eq!(
        CandidateReadModel::effective_semantic_config(&world).hash(),
        different.hash()
    );

    let mut pending = candidate(3, matching.clone(), None);
    pending.metadata_prepared = false;
    let descriptor = pending.descriptor.clone();
    pending.install_pending(&mut world);

    let mut ready = candidate(3, matching.clone(), Some(snapshot(&matching)));
    ready.descriptor = descriptor.clone();
    ready.install_if_pending(&mut world);
    let pending = world.resource::<CandidateReadModel>();
    assert!(!pending.metadata_prepared);
    assert!(!pending.has_metadata());
    assert_eq!(pending.semantic.config().hash(), different.hash());

    let mut compatible = candidate(3, different.clone(), Some(snapshot(&different)));
    compatible.descriptor = descriptor;
    compatible.install_if_pending(&mut world);
    let installed = world.resource::<CandidateReadModel>();
    assert!(installed.metadata_prepared);
    assert!(installed.has_metadata());
}
