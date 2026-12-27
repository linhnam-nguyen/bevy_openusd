use project_protocol::{ProjectCommitRequest, ProjectCommitTarget, ProjectWriteTarget};
use std::fs;
use std::process::Command;
use tempfile::tempdir;
use usd_git::GitRepository;

use super::ProjectApplicationService;

#[path = "scoped_commit_tests.rs"]
mod scoped_commit_tests;

#[path = "../graph_comparison_tests.rs"]
mod graph_comparison_tests;

#[test]
fn project_commit_publishes_revision_and_clears_authoritative_worktree() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    std::fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service
        .create_project(&parent, "Committed Project")
        .unwrap();
    let project_root = parent.join("Committed Project");

    let response = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Create Project baseline".to_owned(),
        })
        .unwrap();

    assert_eq!(response.project.id, project.id);
    assert_eq!(response.revision.id.len(), 40);
    assert_eq!(response.repository.head.unwrap().id, response.revision.id);
    assert!(!response.repository.dirty);
    let repository = usd_git::Repository::open(&project_root).unwrap();
    assert!(!repository.working_tree_status().unwrap().dirty);
    assert_eq!(
        repository
            .read_commit(&usd_git::RevisionId::new(response.revision.id))
            .unwrap()
            .message,
        "Create Project baseline\n"
    );
}
#[test]
fn scene_commit_targets_scene_scope_and_returns_new_revision() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    std::fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service
        .create_project(&parent, "Scene Commit Project")
        .unwrap();
    let scene = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Architecture",
        )
        .unwrap();
    let sibling = service
        .create_scene(project.id, ProjectWriteTarget::Project(project.id), "MEP")
        .unwrap();
    let project_root = parent.join("Scene Commit Project");
    let cache = crate::cache::SceneCacheStore::new(&project_root);

    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Create Project baseline".to_owned(),
        })
        .unwrap();
    let scene_generation = cache
        .load_descriptor(scene.scene_id)
        .unwrap()
        .unwrap()
        .generation;
    let sibling_generation = cache
        .load_descriptor(sibling.scene_id)
        .unwrap()
        .unwrap()
        .generation;
    add_scene_marker(&project_root, scene.scene_id, "ArchitectureChanged");

    let response = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Scene(scene.scene_id),
            message: "Add Architecture scene".to_owned(),
        })
        .unwrap();

    assert_eq!(response.project.id, project.id);
    assert!(
        cache
            .load_descriptor(scene.scene_id)
            .unwrap()
            .unwrap()
            .generation
            > scene_generation
    );
    assert_eq!(
        cache
            .load_descriptor(sibling.scene_id)
            .unwrap()
            .unwrap()
            .generation,
        sibling_generation
    );
    assert_eq!(response.repository.head.unwrap().id, response.revision.id);
    if response.repository.dirty {
        let git_status = Command::new("git")
            .args(["status", "--porcelain=v1", "--untracked-files=all"])
            .current_dir(&project_root)
            .output()
            .expect("inspect Project status after scene commit");
        assert!(git_status.status.success(), "git status failed");
        panic!(
            "repository remains dirty after scene commit: {}",
            String::from_utf8_lossy(&git_status.stdout)
        );
    }
    assert_eq!(response.revision.id.len(), 40);
}

#[test]
fn scene_commit_uses_fixed_point_ancestors_and_preserves_unrelated_dirty_manifest() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service.create_project(&parent, "Closure Project").unwrap();
    let project_root = parent.join("Closure Project");
    let first = service
        .create_scene(project.id, ProjectWriteTarget::Project(project.id), "First")
        .unwrap();
    let target = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Scene(first.scene_id),
            "Target",
        )
        .unwrap();
    let unrelated = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Unrelated",
        )
        .unwrap();
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "baseline closure".to_owned(),
        })
        .unwrap();

    let root_scene_id =
        match crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .unwrap()
            .raw()
            .root
        {
            usd_project::ProjectRoot::Scene(scene_id) => scene_id,
            usd_project::ProjectRoot::Empty | usd_project::ProjectRoot::Model(_) => {
                panic!("project has a protected root scene")
            }
        };
    add_scene_marker(&project_root, root_scene_id, "ChangedRoot");
    add_scene_marker(&project_root, first.scene_id, "ChangedFirst");
    add_scene_marker(&project_root, target.scene_id, "ChangedTarget");
    let mut manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .unwrap()
            .raw()
            .clone();
    manifest
        .scenes
        .iter_mut()
        .find(|scene| scene.id == unrelated.scene_id)
        .unwrap()
        .display_name = "Unrelated Renamed".to_owned();
    crate::project::catalog::manifest_store::ManifestStore::write_manifest_atomic(
        &project_root,
        &manifest,
    )
    .unwrap();

    let response = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Scene(target.scene_id),
            message: "target closure".to_owned(),
        })
        .unwrap();
    let repository = usd_git::Repository::open(&project_root).unwrap();
    let materialized = tempdir().unwrap();
    repository
        .materialize_revision(
            &usd_git::RevisionId::new(response.revision.id.clone()),
            materialized.path(),
        )
        .unwrap();

    let committed_manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .unwrap();
    for (scene_id, marker) in [
        (root_scene_id, "ChangedRoot"),
        (first.scene_id, "ChangedFirst"),
        (target.scene_id, "ChangedTarget"),
    ] {
        let path = if scene_id == root_scene_id {
            materialized.path().join("Closure Project.usda")
        } else {
            let scene = committed_manifest.scene(scene_id).unwrap();
            materialized
                .path()
                .join("scenes")
                .join(format!("{}.usda", scene.storage_key))
        };
        let content = fs::read_to_string(path).unwrap();
        assert!(
            content.contains(marker),
            "closure omitted {scene_id}: {marker}"
        );
    }
    let staged_manifest: usd_project::ProjectManifestV1 =
        serde_json::from_slice(&fs::read(materialized.path().join("project.json")).unwrap())
            .unwrap();
    assert_eq!(
        staged_manifest
            .scenes
            .iter()
            .find(|scene| scene.id == unrelated.scene_id)
            .unwrap()
            .display_name,
        "Unrelated"
    );
    assert!(repository.working_tree_status().unwrap().dirty);
    assert!(response.repository.dirty);
}

fn add_scene_marker(project_root: &std::path::Path, scene_id: usd_project::SceneId, name: &str) {
    let path = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let stage = openusd::usd::Stage::open(path.to_string_lossy().as_ref()).unwrap();
    usd_bevy::authoring::define_prim(&stage, &format!("/SceneRoot/{name}"), "Xform").unwrap();
    let temporary = path.with_file_name(format!(".{}.{}.tmp.usda", scene_id, name));
    stage
        .root_layer()
        .export(temporary.to_string_lossy().as_ref())
        .unwrap();
    fs::rename(temporary, path).unwrap();
}

#[test]
fn commit_rejects_empty_message_without_changing_repository() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    std::fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service.create_project(&parent, "Message Project").unwrap();

    let result = service.commit(ProjectCommitRequest {
        project_id: project.id,
        target: ProjectCommitTarget::Project,
        message: "   ".to_owned(),
    });

    assert!(matches!(
        result,
        Err(project_protocol::ProjectWriteError::Invalid {
            code: project_protocol::ProjectWriteErrorCode::CommitMessageInvalid
        })
    ));
    let repository = usd_git::Repository::open(parent.join("Message Project")).unwrap();
    assert!(repository.head().unwrap().is_none());
}

#[test]
fn project_commit_advances_only_scene_owned_paths_changed_by_the_commit() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service
        .create_project(&parent, "Precise Project Commit")
        .unwrap();
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "baseline".to_owned(),
        })
        .unwrap();
    let changed = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Changed",
        )
        .unwrap();
    let sibling = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Sibling",
        )
        .unwrap();
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "add scenes".to_owned(),
        })
        .unwrap();
    let project_root = parent.join("Precise Project Commit");
    let store = crate::cache::SceneCacheStore::new(&project_root);
    let changed_generation = store
        .load_descriptor(changed.scene_id)
        .unwrap()
        .unwrap()
        .generation;
    let sibling_generation = store
        .load_descriptor(sibling.scene_id)
        .unwrap()
        .unwrap()
        .generation;

    add_scene_marker(&project_root, changed.scene_id, "OnlyChangedScene");
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "change one scene".to_owned(),
        })
        .unwrap();

    assert!(
        store
            .load_descriptor(changed.scene_id)
            .unwrap()
            .unwrap()
            .generation
            > changed_generation
    );
    assert_eq!(
        store
            .load_descriptor(sibling.scene_id)
            .unwrap()
            .unwrap()
            .generation,
        sibling_generation
    );
}

#[test]
fn excluded_project_metadata_descendants_match_path_components() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service
        .create_project(&parent, "Metadata Exclusion Project")
        .unwrap();
    let project_root = parent.join("Metadata Exclusion Project");

    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "baseline metadata exclusion project".to_owned(),
        })
        .unwrap();

    let managed_paths = ["cache", "recovery", "links", ".transactions"].map(|directory| {
        std::path::Path::new(".usdhub")
            .join(directory)
            .join("nested/state.bin")
    });
    let sibling_paths = [
        "cache-old",
        "recovery-old",
        "links-old",
        ".transactions-old",
    ]
    .map(|directory| {
        std::path::Path::new(".usdhub")
            .join(directory)
            .join("nested/state.bin")
    });

    for path in managed_paths.iter().chain(&sibling_paths) {
        let absolute = project_root.join(path);
        fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        fs::write(absolute, b"runtime metadata").unwrap();
    }

    let response = service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "verify metadata exclusions".to_owned(),
        })
        .unwrap();

    let repository = usd_git::Repository::open(&project_root).unwrap();
    let materialized = tempdir().unwrap();
    repository
        .materialize_revision(
            &usd_git::RevisionId::new(response.revision.id),
            materialized.path(),
        )
        .unwrap();

    for path in &managed_paths {
        assert!(
            !materialized.path().join(path).exists(),
            "managed metadata descendant was committed: {path:?}"
        );
    }
    for path in &sibling_paths {
        assert_eq!(
            fs::read(materialized.path().join(path)).unwrap(),
            b"runtime metadata",
            "similarly named sibling path should remain eligible: {path:?}"
        );
    }
}

struct StaticRuntimeAuthority {
    snapshot: super::ProjectRuntimeSnapshot,
}

impl super::ProjectRuntimeAuthority for StaticRuntimeAuthority {
    fn begin_commit(
        &self,
        _project_root: &std::path::Path,
        _project_id: usd_project::ProjectId,
        _target: &ProjectCommitTarget,
    ) -> Result<Option<super::ProjectRuntimeSnapshot>, project_protocol::ProjectWriteError> {
        Ok(Some(self.snapshot.clone()))
    }

    fn finish_commit(
        &self,
        _project_root: &std::path::Path,
        _project_id: usd_project::ProjectId,
        _lease_id: &str,
        _revision: &str,
        _live_revision: usd_bevy::LiveRevision,
    ) -> Result<(), project_protocol::ProjectWriteError> {
        Ok(())
    }

    fn validate_commit(
        &self,
        _project_root: &std::path::Path,
        _project_id: usd_project::ProjectId,
        _lease_id: &str,
        _live_revision: usd_bevy::LiveRevision,
    ) -> Result<(), project_protocol::ProjectWriteError> {
        Ok(())
    }

    fn abort_commit(
        &self,
        _project_root: &std::path::Path,
        _project_id: usd_project::ProjectId,
        _lease_id: &str,
    ) {
    }

    fn snapshot_for_export(
        &self,
        _project_root: &std::path::Path,
        _project_id: usd_project::ProjectId,
        _scene_id: usd_project::SceneId,
    ) -> Result<Option<super::ProjectRuntimeSnapshot>, project_protocol::ProjectWriteError> {
        Ok(None)
    }
}

fn save_scene_edit_and_affected_targets(
    project_root: &std::path::Path,
    scene_id: usd_project::SceneId,
    prim_name: &str,
) -> Vec<crate::cache::ProjectCacheTarget> {
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(project_root)
            .unwrap();
    let scene_entry = manifest.scene(scene_id).unwrap();
    let layout = crate::project::storage::ProjectStorageLayout::new(project_root);
    let scene_path = layout.readable_scene_path(manifest.raw(), scene_entry);
    let live = usd_bevy::LiveStage::open_project_document(&scene_path, project_root).unwrap();
    let expected_preimage = live
        .canonical_root_baseline()
        .expect("opened project document must record canonical baseline")
        .1;
    usd_bevy::authoring::define_prim(&live.stage, &format!("/SceneRoot/{prim_name}"), "Xform")
        .unwrap();
    let updated = crate::project::scene::timeline::save_scene_with_timelines_atomic(
        &live.stage,
        project_root,
        manifest.raw(),
        scene_id,
        &scene_path,
        expected_preimage,
    )
    .unwrap();
    let mut initial_targets: Vec<crate::cache::ProjectCacheTarget> = updated
        .into_iter()
        .map(|id| crate::cache::ProjectCacheTarget::Scene { id: id.to_string() })
        .collect();
    initial_targets.push(crate::cache::ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    });
    crate::cache::warming::expand_affected_targets(project_root, initial_targets)
}

fn open_committed_scene_project(
    name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    ProjectApplicationService,
    usd_project::ProjectId,
    usd_project::SceneId,
) {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service.create_project(&parent, name).unwrap();
    let scene = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Architecture",
        )
        .unwrap();
    let project_root = parent.join(name);
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Create Project baseline".to_owned(),
        })
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "baseline cache warm should settle cleanly"
    );
    (directory, project_root, service, project.id, scene.scene_id)
}

#[test]
fn commit_already_saved_and_warmed_scene_without_additional_edits_preserves_cache_generation() {
    let (_directory, project_root, mut service, project_id, scene_id) =
        open_committed_scene_project("Saved Warmed Scene");

    let affected_targets =
        save_scene_edit_and_affected_targets(&project_root, scene_id, "SavedEdit");
    service
        .cache_warm
        .enqueue_targets_for_mutation(&project_root, affected_targets)
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "save-triggered cache warm should settle before publishing Ready state"
    );

    let config_hash = crate::cache::hydration::default_project_cache_config_hash();
    let store = crate::cache::SceneCacheStore::new(&project_root);
    let ready_generation = store.advance_generation(scene_id, config_hash).unwrap();
    let mut ready_descriptor =
        crate::cache::SceneCacheDescriptorV3::invalidated(scene_id, ready_generation, config_hash);
    ready_descriptor.state = crate::cache::SceneCacheState::Ready;
    assert!(
        crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation(
            &project_root,
            &ready_descriptor,
        )
        .unwrap()
        .is_some(),
        "managed Scene cache Ready generation should publish cleanly"
    );

    let before = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(before.generation, ready_generation);
    assert_eq!(before.state, crate::cache::SceneCacheState::Ready);

    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(scene_id),
            message: "Commit saved and warmed scene".to_owned(),
        })
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "commit should leave cache warm queue idle"
    );

    assert_eq!(response.repository.head.unwrap().id, response.revision.id);
    assert!(
        !response.repository.dirty,
        "worktree should be clean after committing the saved scene"
    );
    let after = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(
        after.generation, ready_generation,
        "commit without additional edits must not advance Scene cache generation"
    );
    assert_eq!(
        after.state,
        crate::cache::SceneCacheState::Ready,
        "Scene cache descriptor must remain Ready"
    );
}

#[test]
fn commit_with_additional_live_runtime_edits_advances_cache_generation() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let registry_path = directory.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).unwrap();
    let project = service
        .create_project(&parent, "Live Runtime Commit")
        .unwrap();
    let scene = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "Architecture",
        )
        .unwrap();
    let project_root = parent.join("Live Runtime Commit");

    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Create Project baseline".to_owned(),
        })
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "baseline cache warm should settle before live runtime commit"
    );

    let scene_path = crate::project::scene::authoring::scene_path(&project_root, scene.scene_id);
    let original_bytes = fs::read(&scene_path).unwrap();
    let opened_root_digest = *blake3::hash(&original_bytes).as_bytes();
    let stage = openusd::usd::Stage::open(scene_path.to_string_lossy().as_ref()).unwrap();
    usd_bevy::authoring::define_prim(&stage, "/SceneRoot/LiveRuntimeEdit", "Xform").unwrap();
    let modified_root_layer = stage.root_layer().export_to_string().unwrap().into_bytes();
    assert_ne!(
        modified_root_layer, original_bytes,
        "live runtime snapshot must differ from on-disk Scene bytes"
    );

    let store = crate::cache::SceneCacheStore::new(&project_root);
    let generation_before = store
        .load_descriptor(scene.scene_id)
        .unwrap()
        .unwrap()
        .generation;

    let authority = std::sync::Arc::new(StaticRuntimeAuthority {
        snapshot: super::ProjectRuntimeSnapshot {
            lease_id: "live-runtime-edit-lease".to_owned(),
            session_id: 1,
            scene_id: scene.scene_id,
            live_revision: usd_bevy::LiveRevision(1),
            opened_root_digest: Some(opened_root_digest),
            root_layer: modified_root_layer.clone(),
        },
    });
    let coordinator = super::ProjectPublicationCoordinator::with_runtime_authority(authority);
    let mut live_service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    let response = live_service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Scene(scene.scene_id),
            message: "Commit additional live runtime edits".to_owned(),
        })
        .unwrap();
    assert!(
        live_service.wait_for_cache_idle(&project_root),
        "live commit cache warm should settle cleanly"
    );

    assert_eq!(response.repository.head.unwrap().id, response.revision.id);
    assert!(
        !response.repository.dirty,
        "worktree should be clean after persisting live runtime edits"
    );
    assert_eq!(
        fs::read(&scene_path).unwrap(),
        modified_root_layer,
        "LiveWorktreePublication must persist the modified canonical .usda bytes to disk"
    );
    let generation_after = store
        .load_descriptor(scene.scene_id)
        .unwrap()
        .unwrap()
        .generation;
    assert!(
        generation_after > generation_before,
        "commit persisting live runtime edits must advance Scene cache generation"
    );
}

#[test]
fn commit_recovers_orphaned_pending_scene_without_advancing_generation() {
    let (_directory, project_root, mut service, project_id, scene_id) =
        open_committed_scene_project("Orphaned Pending Commit");

    let affected =
        save_scene_edit_and_affected_targets(&project_root, scene_id, "OrphanedWarmEdit");
    let unavailable_queue = crate::cache::warming::ProjectCacheWarmQueue::default();
    unavailable_queue.shutdown_without_waiting();
    let admitted = unavailable_queue
        .enqueue_targets_for_mutation(&project_root, affected)
        .unwrap();
    assert!(
        !admitted,
        "stopped warm queue must leave durable Building/pending state orphaned"
    );

    let store = crate::cache::SceneCacheStore::new(&project_root);
    let before = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(before.state, crate::cache::SceneCacheState::Building);
    let scene_target = crate::cache::ProjectCacheTarget::Scene {
        id: scene_id.to_string(),
    };
    let pending_before = crate::cache::sync::PendingIntentStore::new(&project_root)
        .load_record(&scene_target)
        .unwrap()
        .unwrap();
    assert!(pending_before.pending);
    assert_eq!(pending_before.generation, before.generation);

    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(scene_id),
            message: "Recover orphaned pending warm on commit".to_owned(),
        })
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "live service warm queue should settle re-admitted pending work"
    );

    assert!(!response.repository.dirty);
    let after = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(
        after.generation, before.generation,
        "commit must recover orphaned pending generation without advancing unnecessarily"
    );
    assert!(
        matches!(
            after.state,
            crate::cache::SceneCacheState::Partial | crate::cache::SceneCacheState::Ready
        ),
        "recovered Scene cache must settle to Partial or Ready, got {:?}",
        after.state
    );
    let pending_after = crate::cache::sync::PendingIntentStore::new(&project_root)
        .load_record(&scene_target)
        .unwrap()
        .unwrap();
    assert!(
        !pending_after.pending,
        "recovered pending intent must be acknowledged after warming"
    );
}

#[test]
fn commit_fails_closed_on_corrupt_project_root_descriptor_while_pending() {
    let (_directory, project_root, mut service, project_id, scene_id) =
        open_committed_scene_project("Corrupt Descriptor Commit");

    let affected =
        save_scene_edit_and_affected_targets(&project_root, scene_id, "CorruptRootCheck");
    let unavailable_queue = crate::cache::warming::ProjectCacheWarmQueue::default();
    unavailable_queue.shutdown_without_waiting();
    assert!(
        !unavailable_queue
            .enqueue_targets_for_mutation(&project_root, affected)
            .unwrap()
    );

    let config_hash = crate::cache::hydration::default_project_cache_config_hash();
    let identity = crate::cache::ProjectCacheIdentity::for_project(
        &project_root,
        crate::cache::ProjectCacheTarget::ProjectRoot,
        viewport_protocol::RuntimeProfile::NativeMedium,
        config_hash,
    )
    .unwrap();
    let project_store = crate::cache::ProjectCacheStore::new(&project_root);
    let descriptor_path = project_store.descriptor_path(&identity).unwrap();
    fs::create_dir_all(descriptor_path.parent().unwrap()).unwrap();
    fs::write(&descriptor_path, b"{corrupt project root descriptor").unwrap();

    let pending_before = crate::cache::sync::PendingIntentStore::new(&project_root)
        .load_record(&crate::cache::ProjectCacheTarget::ProjectRoot)
        .unwrap()
        .unwrap();
    assert!(pending_before.pending);

    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: "Commit with corrupt pending ProjectRoot descriptor".to_owned(),
        })
        .unwrap();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "live service should rebuild fresh ProjectRoot descriptor"
    );

    assert!(!response.repository.dirty);
    let pending_after = crate::cache::sync::PendingIntentStore::new(&project_root)
        .load_record(&crate::cache::ProjectCacheTarget::ProjectRoot)
        .unwrap()
        .unwrap();
    assert!(
        pending_after.generation > pending_before.generation,
        "corrupt pending descriptor must fail closed and advance generation"
    );
    assert!(
        !pending_after.pending,
        "rebuilt ProjectRoot generation must be acknowledged"
    );
    let rebuilt = project_store
        .load(&identity)
        .unwrap()
        .expect("fresh valid ProjectRoot descriptor must be published");
    assert!(matches!(
        rebuilt.state,
        crate::cache::ProjectCacheState::Ready | crate::cache::ProjectCacheState::Empty
    ));
}

#[test]
fn commit_reconciles_and_clears_active_invalidation_barrier_on_warmed_scene() {
    let (_directory, project_root, mut service, project_id, scene_id) =
        open_committed_scene_project("Barrier Reconciliation Commit");

    let affected = save_scene_edit_and_affected_targets(&project_root, scene_id, "BarrierEdit");
    service
        .cache_warm
        .enqueue_targets_for_mutation(&project_root, affected)
        .unwrap();
    assert!(service.wait_for_cache_idle(&project_root));

    let store = crate::cache::SceneCacheStore::new(&project_root);
    let before = store.load_descriptor(scene_id).unwrap().unwrap();
    assert!(matches!(
        before.state,
        crate::cache::SceneCacheState::Partial | crate::cache::SceneCacheState::Ready
    ));

    crate::cache::sync::set_cache_invalidation_barrier(&project_root).unwrap();
    assert!(crate::cache::sync::cache_invalidation_barrier(&project_root).unwrap());

    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(scene_id),
            message: "Commit warmed scene under active barrier".to_owned(),
        })
        .unwrap();
    assert!(service.wait_for_cache_idle(&project_root));

    assert!(!response.repository.dirty);
    assert!(
        !crate::cache::sync::cache_invalidation_barrier(&project_root).unwrap(),
        "commit must clear active invalidation barrier after reconciling"
    );
    let after = store.load_descriptor(scene_id).unwrap().unwrap();
    assert!(
        after.generation > before.generation,
        "active invalidation barrier must force generation advancement"
    );
}

#[test]
fn commit_preserves_queue_settled_partial_scene_generation_without_additional_edits() {
    let (_directory, project_root, mut service, project_id, scene_id) =
        open_committed_scene_project("Partial Settled Scene");

    let affected = save_scene_edit_and_affected_targets(&project_root, scene_id, "PartialEdit");
    service
        .cache_warm
        .enqueue_targets_for_mutation(&project_root, affected)
        .unwrap();
    assert!(service.wait_for_cache_idle(&project_root));

    let store = crate::cache::SceneCacheStore::new(&project_root);
    let before = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(before.state, crate::cache::SceneCacheState::Partial);

    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(scene_id),
            message: "Commit queue-settled Partial scene".to_owned(),
        })
        .unwrap();
    assert!(service.wait_for_cache_idle(&project_root));

    assert!(!response.repository.dirty);
    let after = store.load_descriptor(scene_id).unwrap().unwrap();
    assert_eq!(
        after.generation, before.generation,
        "commit without additional edits must preserve queue-settled Partial generation"
    );
    assert_eq!(after.state, crate::cache::SceneCacheState::Partial);
}

#[test]
fn commit_fails_closed_when_warmed_scene_qualification_or_spatial_is_corrupt() {
    for scenario in ["missing_qualification", "corrupt_spatial"] {
        let (_directory, project_root, mut service, project_id, scene_id) =
            open_committed_scene_project(&format!("Corrupt Scene {scenario}"));

        let affected =
            save_scene_edit_and_affected_targets(&project_root, scene_id, "IntegrityCheck");
        service
            .cache_warm
            .enqueue_targets_for_mutation(&project_root, affected)
            .unwrap();
        assert!(service.wait_for_cache_idle(&project_root));

        let store = crate::cache::SceneCacheStore::new(&project_root);
        let before = store.load_descriptor(scene_id).unwrap().unwrap();
        assert!(matches!(
            before.state,
            crate::cache::SceneCacheState::Partial | crate::cache::SceneCacheState::Ready
        ));

        let layout = crate::project::storage::ProjectStorageLayout::new(&project_root);
        if scenario == "missing_qualification" {
            fs::remove_file(
                layout
                    .scene_cache_dir(scene_id)
                    .join("source-qualification.json"),
            )
            .unwrap();
        } else {
            fs::write(
                layout.scene_cache_spatial_path(scene_id),
                b"{corrupt spatial",
            )
            .unwrap();
        }

        let response = service
            .commit(ProjectCommitRequest {
                project_id,
                target: ProjectCommitTarget::Scene(scene_id),
                message: format!("Commit with {scenario}"),
            })
            .unwrap();
        assert!(service.wait_for_cache_idle(&project_root));

        assert!(!response.repository.dirty);
        let after = store.load_descriptor(scene_id).unwrap().unwrap();
        assert!(
            after.generation > before.generation,
            "{scenario} must fail closed and advance Scene cache generation"
        );
        assert!(
            store.load_activation(scene_id).unwrap().is_some(),
            "{scenario} must rebuild a valid Scene activation"
        );
        assert!(
            store.read_source_qualification(scene_id).unwrap().is_some(),
            "{scenario} must restore source-qualification.json"
        );
    }
}
