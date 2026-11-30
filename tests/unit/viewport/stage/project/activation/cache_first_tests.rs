use project_protocol::{ProjectActivationCommand, ProjectStageTarget};
use tempfile::tempdir;
use usd_bevy::LiveStage;

use super::ProductionActivationWorld;
use crate::cache::SceneCacheStore;
use crate::cache::contract::{
    SCENE_CACHE_INDEX_SCHEMA_VERSION, SCENE_SPATIAL_INDEX_SCHEMA_VERSION, SceneCacheDescriptorV3,
    SceneCacheIndex, SceneCacheState, SceneSpatialIndex,
};
use crate::cache::hydration::default_project_cache_config_hash;
use crate::project::service::{ProjectStageActivationTarget, ProjectStagePresentationContext};
use crate::viewport::stage::SceneCachePresentation;

#[test]
fn scene_cache_presentation_is_published_before_blocking_stage_open() {
    let directory = tempdir().expect("activation cache fixture directory");
    let scene_id = usd_project::SceneId::new_v4();
    let config_hash = default_project_cache_config_hash();
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, 1, config_hash);
    descriptor.state = SceneCacheState::Partial;
    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 1,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 1,
        entries: Vec::new(),
    };
    let store = SceneCacheStore::new(directory.path());
    store
        .publish_generation(&descriptor, &index, &spatial)
        .expect("publish cache-first fixture");
    let activation = store
        .load_activation(scene_id)
        .expect("load cache-first fixture")
        .expect("cache-first fixture activation");

    let project_id = usd_project::ProjectId::new_v4();
    let command = ProjectActivationCommand::new(
        "cache-first-before-open",
        1,
        project_id,
        ProjectStageTarget::Scene(scene_id),
    );
    let target = ProjectStageActivationTarget {
        project_id,
        target: command.target.clone(),
        project_root: directory.path().to_path_buf(),
        path: directory.path().join("blocking-stage-open.usda"),
        archive_paths: Vec::new(),
        cache_identity: None,
        scene_cache: Some(activation),
        presentation: ProjectStagePresentationContext::default(),
    };
    let mut production = ProductionActivationWorld::new();
    assert!(production.admit("cache-first-session", &command));
    let reply = production.apply("cache-first-session", &command, Ok(Some(target)));
    assert!(
        reply.is_none(),
        "cache-first bootstrap must defer its reply"
    );
    assert_eq!(
        production
            .world()
            .resource::<SceneCachePresentation>()
            .generation,
        1
    );
    assert!(production.world().get_non_send::<LiveStage>().is_none());
    production.update();
    assert!(production.world().get_non_send::<LiveStage>().is_none());
    assert!(
        !production
            .world()
            .resource::<crate::viewport::stage::CachePresentationGate>()
            .rendered()
    );
    assert!(
        production
            .world()
            .resource::<crate::api::RenderServerInterface>()
            .shared()
            .take_project_activation_result(&viewport_protocol::SessionId::new(
                "cache-first-session"
            ))
            .is_none()
    );
    production.mark_cache_rendered_for_test();
    production.update();
    let reply = production
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared()
        .take_project_activation_result(&viewport_protocol::SessionId::new("cache-first-session"))
        .expect("deferred Stage-open failure publishes a reply");
    assert!(matches!(
        reply.reply.result,
        project_protocol::ProjectActivationResult::Failed { .. }
    ));
    assert!(
        production
            .world()
            .get_resource::<SceneCachePresentation>()
            .is_none()
    );
}

#[test]
fn stale_cache_first_continuation_rolls_back_without_replacing_newer_authority() {
    let directory = tempdir().expect("activation cache fixture directory");
    let scene_id = usd_project::SceneId::new_v4();
    let config_hash = default_project_cache_config_hash();
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, 1, config_hash);
    descriptor.state = SceneCacheState::Partial;
    let index = SceneCacheIndex {
        schema_version: SCENE_CACHE_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 1,
        entries: Vec::new(),
    };
    let spatial = SceneSpatialIndex {
        schema_version: SCENE_SPATIAL_INDEX_SCHEMA_VERSION,
        scene_id,
        generation: 1,
        entries: Vec::new(),
    };
    let store = SceneCacheStore::new(directory.path());
    store
        .publish_generation(&descriptor, &index, &spatial)
        .expect("publish stale-continuation fixture");
    let activation = store
        .load_activation(scene_id)
        .expect("load stale-continuation fixture")
        .expect("stale-continuation fixture activation");
    let project_id = usd_project::ProjectId::new_v4();
    let first = ProjectActivationCommand::new(
        "cache-first-stale",
        1,
        project_id,
        ProjectStageTarget::Scene(scene_id),
    );
    let target = ProjectStageActivationTarget {
        project_id,
        target: first.target.clone(),
        project_root: directory.path().to_path_buf(),
        path: directory.path().join("stale-stage-open.usda"),
        archive_paths: Vec::new(),
        cache_identity: None,
        scene_cache: Some(activation),
        presentation: ProjectStagePresentationContext::default(),
    };
    let newer = ProjectActivationCommand::new(
        "cache-first-newer",
        2,
        project_id,
        ProjectStageTarget::ProjectRoot(usd_project::ProjectRoot::Empty),
    );
    let mut production = ProductionActivationWorld::new();
    assert!(production.admit("cache-first-session", &first));
    assert!(
        production
            .apply("cache-first-session", &first, Ok(Some(target)))
            .is_none()
    );
    assert!(production.admit("cache-first-session", &newer));
    production.update();
    production.mark_cache_rendered_for_test();
    production.update();
    let reply = production
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared()
        .take_project_activation_result(&viewport_protocol::SessionId::new("cache-first-session"))
        .expect("stale continuation publishes a reply");
    assert!(matches!(
        reply.reply.result,
        project_protocol::ProjectActivationResult::Failed { .. }
    ));
    assert!(
        production
            .world()
            .get_resource::<SceneCachePresentation>()
            .is_none()
    );
}

#[test]
fn geometry_cache_hit_without_preview_admits_metadata_and_never_waits_for_it() -> anyhow::Result<()>
{
    use openusd::usd::Stage;
    use usd_project::{ProjectManifestV1, ProjectRoot, SceneManifestEntry, StorageKey};
    use viewport_protocol::SessionId;
    use viewport_streaming::ProjectActivationRequest;

    use super::super::flow::test_support::{
        dispatch_target_and_metadata_for_test, publish_prepared_metadata_for_test,
    };
    use crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation;
    use crate::project::catalog::manifest_store::ManifestStore;
    use crate::project::scene::authoring::author_scene_atomic;
    use crate::viewport::rendering::residency::activation_preview::WarmScenePreview;
    use crate::viewport::stage::{CandidateReadModel, StageInfo};

    let directory = tempdir()?;
    let root = directory.path();
    usd_git::Repository::init(root)?;
    let project_id = usd_project::ProjectId::new_v4();
    let scene_id = usd_project::SceneId::new_v4();
    let manifest = ProjectManifestV1::new(
        project_id,
        "Metadata-only activation fixture",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: StorageKey::new("scene")?,
            display_name: "Metadata-only activation fixture".to_owned(),
        }],
        Vec::new(),
    );
    ManifestStore::write_manifest_atomic(root, &manifest)?;
    let path = author_scene_atomic(root, scene_id)?;
    let dependency = path.with_file_name("metadata-dependency.usda");
    std::fs::write(&dependency, "#usda 1.0\ndef Xform \"Original\" {}\n")?;
    let stage = Stage::open(path.to_str().expect("UTF-8 Scene path"))?;
    stage.root_layer().edit(|edit| {
        edit.pseudo_root_mut()?
            .add_sublayer("./metadata-dependency.usda");
        Ok(())
    })?;
    stage
        .define_prim("/SceneRoot/Wall")?
        .set_type_name("Xform")?;
    let authored = path.with_extension("fixture.usda");
    stage
        .root_layer()
        .export(authored.to_str().expect("UTF-8 authored path"))?;
    std::fs::rename(authored, &path)?;
    drop(stage);

    let session = SessionId::new("metadata-only-session");
    let mut target = ProjectStageActivationTarget {
        project_id,
        target: ProjectStageTarget::Scene(scene_id),
        project_root: root.to_path_buf(),
        path,
        archive_paths: Vec::new(),
        cache_identity: None,
        scene_cache: None,
        presentation: ProjectStagePresentationContext::default(),
    };
    let mut production = ProductionActivationWorld::new();
    let first =
        ProjectActivationCommand::new("metadata-only-first", 1, project_id, target.target.clone());
    assert!(production.admit(&session.0, &first));
    let reply = production
        .apply(&session.0, &first, Ok(Some(target.clone())))
        .expect("initial canonical reply");
    assert!(matches!(
        reply.result,
        project_protocol::ProjectActivationResult::Activated { .. }
    ));
    assert!(production.world().get_non_send::<LiveStage>().is_some());
    let store = SceneCacheStore::new(root);
    let config = default_project_cache_config_hash();
    let cache_generation = store.advance_generation(scene_id, config)?;
    let mut descriptor = SceneCacheDescriptorV3::invalidated(scene_id, cache_generation, config);
    descriptor.state = SceneCacheState::Ready;
    assert!(build_and_publish_managed_scene_cache_generation(root, &descriptor)?.is_some());
    let mut qualified_source = None;
    let (geometry, pin) = store
        .load_activation_pinned_with_source(scene_id, &mut qualified_source)?
        .expect("qualified Scene cache");
    let qualified_source = qualified_source.expect("managed activation supplies reusable source proof");
    drop(pin);
    let host_config = usd_semantic::SemanticConfig::for_nvidia_revit_connector();
    production.app.world_mut().insert_resource(
        crate::semantic::viewport::SemanticSyncState::with_config(host_config.clone()),
    );

    for generation in 2..=5 {
        // The same dispatcher admits metadata with or without a geometry cache.
        target.scene_cache = (generation != 3).then(|| geometry.clone());
        let command = ProjectActivationCommand::new(
            format!("metadata-only-{generation}"),
            generation,
            project_id,
            target.target.clone(),
        );
        let request = ProjectActivationRequest {
            session_id: session.clone(),
            command: command.clone(),
        };
        assert!(production.admit(&session.0, &command));
        let mut incompatible = qualified_source.clone();
        incompatible.0.projection_recipe_digest = usd_model::HashDigest::new([0; usd_model::HashDigest::BYTE_LEN]);
        assert!(CandidateReadModel::prepare_with_source(
            &target, generation, host_config.clone(), Some(&incompatible),
        ).is_none());
        let ready = CandidateReadModel::prepare_with_source(
            &target, generation, host_config.clone(), Some(&qualified_source),
        ).expect("qualified metadata reuses the geometry source proof");
        assert!(ready.has_metadata());
        assert!(ready.semantic.snapshot().is_some());
        let late = CandidateReadModel::prepare(&target, generation, host_config.clone())
            .expect("matching late metadata");
        if generation == 3 {
            production.app.world_mut().insert_resource(
                crate::semantic::viewport::SemanticSyncState::with_config(Default::default()),
            );
        }
        // ProductionActivationWorld supplies preview=None. The old LiveStage
        // deliberately makes cold bootstrap ineligible too.
        if generation <= 3 {
            dispatch_target_and_metadata_for_test(
                production.app.world_mut(),
                request.clone(),
                target.clone(),
                ready,
            );
        } else {
            assert!(
                production
                    .apply(&session.0, &command, Ok(Some(target.clone())))
                    .is_none()
            );
            if generation == 5 {
                std::fs::write(&dependency, "#usda 1.0\ndef Xform \"Changed\" {}\n")?;
                publish_prepared_metadata_for_test(production.app.world_mut(), &request, ready);
            }
        }
        let candidate = production.world().resource::<CandidateReadModel>();
        assert_eq!(candidate.info.activation_generation, generation);
        assert_eq!(candidate.has_metadata(), generation <= 3);
        if generation == 3 {
            assert!(candidate.index.logical_hierarchy_available());
            assert!(candidate.semantic.snapshot().is_none());
        } else if generation == 2 {
            assert!(candidate.semantic.snapshot().is_some());
        }
        assert_eq!(
            production.active().expect("retained authority").generation,
            generation - 1,
        );
        assert!(
            production
                .world()
                .resource::<super::super::PendingCanonicalStageActivation>()
                .warm
        );
        assert!(!production.world().contains_resource::<WarmScenePreview>());
        // The standard continuation consumes one update, then opens the
        // canonical stage even if the optional metadata never arrived.
        production.update();
        production.update();
        assert_eq!(
            production.active().expect("canonical authority").generation,
            generation,
        );
        assert_eq!(
            production
                .world()
                .resource::<StageInfo>()
                .activation_generation,
            generation,
        );
        assert!(!production.world().contains_resource::<CandidateReadModel>());
        if generation == 5 {
            let current = production
                .world()
                .get_non_send::<LiveStage>()
                .expect("canonical source after dependency replacement")
                .opened_source_files()
                .expect("sealed canonical source");
            assert_eq!(
                current
                    .get(&dependency.canonicalize()?)
                    .expect("changed canonical dependency")
                    .as_ref(),
                b"#usda 1.0\ndef Xform \"Changed\" {}\n",
            );
        }
        publish_prepared_metadata_for_test(production.app.world_mut(), &request, late);
        assert!(!production.world().contains_resource::<CandidateReadModel>());
        if generation == 3 {
            production.app.world_mut().insert_resource(
                crate::semantic::viewport::SemanticSyncState::with_config(host_config.clone()),
            );
        }
    }

    std::fs::write(&dependency, "#usda 1.0\ndef Xform \"Original\" {}\n")?;
    let command =
        ProjectActivationCommand::new("metadata-pending", 6, project_id, target.target.clone());
    let request = ProjectActivationRequest {
        session_id: session.clone(),
        command: command.clone(),
    };
    assert!(production.admit(&session.0, &command));
    let stale = CandidateReadModel::prepare(&target, 6, host_config.clone())
        .expect("prepared before supersession");
    assert!(
        production
            .apply(&session.0, &command, Ok(Some(target.clone())))
            .is_none()
    );
    let recovery_pending = CandidateReadModel::prepare(&target, 6, host_config.clone())
        .expect("prepared before storage recovery becomes pending");
    let transaction = crate::project::storage::ProjectStorageLayout::new(root)
        .metadata_dir()
        .join(".transactions")
        .join("migration-test");
    std::fs::create_dir_all(&transaction)?;
    publish_prepared_metadata_for_test(production.app.world_mut(), &request, recovery_pending);
    assert!(
        transaction.is_dir(),
        "optional admission must not recover storage"
    );
    assert!(
        !production
            .world()
            .resource::<CandidateReadModel>()
            .has_metadata()
    );
    std::fs::remove_dir(&transaction)?;

    let superseding = ProjectActivationRequest {
        session_id: session.clone(),
        command: ProjectActivationCommand::new(
            "metadata-superseding",
            7,
            project_id,
            target.target.clone(),
        ),
    };
    production
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared()
        .submit_project_activation(superseding.clone())
        .expect("queue newer request before metadata admission");
    publish_prepared_metadata_for_test(production.app.world_mut(), &request, stale);
    assert!(
        !production
            .world()
            .resource::<CandidateReadModel>()
            .has_metadata()
    );

    let empty = target
        .scene_cache
        .as_mut()
        .expect("geometry descriptor remains available");
    empty.index.entries.clear();
    let timeline = store
        .load_timeline_domain(&empty.descriptor)?
        .expect("warmed timeline sidecar");
    let index_path = crate::project::storage::ProjectStorageLayout::new(root)
        .scene_cache_index_path(scene_id);
    std::fs::remove_file(index_path.with_extension("bim.json"))?;
    let timeline_only = CandidateReadModel::prepare(&target, 7, host_config.clone())
        .expect("timeline is independently usable");
    dispatch_target_and_metadata_for_test(
        production.app.world_mut(),
        superseding,
        target.clone(),
        timeline_only,
    );
    let admitted = production.world().resource::<CandidateReadModel>();
    assert_eq!(admitted.info.activation_generation, 7);
    assert_eq!(admitted.timeline_domain(), Some(timeline));
    assert!(!admitted.index.logical_hierarchy_available());
    assert!(admitted.semantic.snapshot().is_none());
    let clock = admitted.timeline_clock();
    assert_eq!(
        clock.playback_readiness,
        viewport_protocol::TimelinePlaybackReadiness::Preparing,
    );
    assert!(!clock.read_model().can_play(true));
    assert_eq!(production.active().expect("retained authority").generation, 5);
    production.update();
    production.update();
    assert_eq!(production.active().expect("canonical authority").generation, 7);
    assert!(!production.world().contains_resource::<CandidateReadModel>());

    std::fs::remove_file(index_path.with_extension("timeline.json"))?;
    assert!(CandidateReadModel::prepare(&target, 7, host_config).is_none());
    Ok(())
}
