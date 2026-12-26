use std::sync::Arc;

use project_protocol::{
    BranchMergeConfirmRequest, BranchMergeConflictChoice, BranchMergeConflictKind,
    BranchMergeConflictResolution, BranchMergeOutcome, BranchMergePreviewRequest,
    BranchMergePreviewStatus, PROJECT_BRANCH_MERGE_PROTOCOL_VERSION, ProjectCommitRequest,
    ProjectCommitTarget, ProjectDeleteSceneRequest, ProjectWriteTarget,
};
use usd_bevy::LiveRevision;
use usd_git::RevisionId;
use usd_project::{
    ModelId, ModelManifestEntry, ModelSourceKind, SourceBaselineAssociation,
    source_baseline_ref_name,
};

use super::*;
use crate::cache::blobs::BlobStore;
use crate::document::runtime::authority::{
    ProjectRuntimeAuthority, ProjectRuntimeLiveSummary, ProjectRuntimeSnapshot,
};
use crate::project::service::ProjectPublicationCoordinator;
use crate::project::storage::ProjectStorageLayout;

fn setup_git_project(
    name: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    ProjectApplicationService,
    ProjectId,
    String,
) {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let registry_path = directory.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).unwrap();
    let project = service.create_project(&parent, name).unwrap();
    let project_root = parent.join(name);
    run_git(&project_root, &["config", "user.name", "USDHub Test"]);
    run_git(
        &project_root,
        &["config", "user.email", "test@usdhub.invalid"],
    );
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Initial project baseline".to_owned(),
        })
        .unwrap();
    let default_branch = usd_git::Repository::open(&project_root)
        .unwrap()
        .current_branch()
        .unwrap()
        .expect("committed project has active branch");
    (directory, project_root, service, project.id, default_branch)
}

fn scene_usda_path(project_root: &Path, scene_id: usd_project::SceneId) -> std::path::PathBuf {
    let manifest = ManifestStore::read_validated(project_root).unwrap();
    let scene = manifest.scene(scene_id).expect("scene exists in manifest");
    ProjectStorageLayout::new(project_root).readable_scene_path(manifest.raw(), scene)
}

fn preview_request(project_id: ProjectId, source_branch: &str) -> BranchMergePreviewRequest {
    BranchMergePreviewRequest {
        protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        project_id,
        source_branch: source_branch.to_owned(),
    }
}

fn commit_all(service: &mut ProjectApplicationService, project_id: ProjectId, message: &str) {
    service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: message.to_owned(),
        })
        .unwrap();
}

struct UnsavedLiveAuthority {
    scene_id: usd_project::SceneId,
    has_unsaved_edits: bool,
}

impl ProjectRuntimeAuthority for UnsavedLiveAuthority {
    fn inspect_live_state(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
    ) -> Result<Option<ProjectRuntimeLiveSummary>, ProjectWriteError> {
        Ok(Some(ProjectRuntimeLiveSummary {
            scene_id: self.scene_id,
            live_revision: LiveRevision(3),
            has_unsaved_edits: self.has_unsaved_edits,
            root_layer_digest: [7; 32],
            root_layer: None,
        }))
    }

    fn begin_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _target: &ProjectCommitTarget,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }

    fn finish_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _revision: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn validate_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn abort_commit(&self, _project_root: &Path, _project_id: ProjectId, _lease_id: &str) {}

    fn snapshot_for_export(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _scene_id: usd_project::SceneId,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }
}

#[test]
fn fast_forward_branch_merge_updates_manifest_scenes_and_invalidates_deleted_scene_cache() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("FastForward Merge");

    let retired_scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Retired Scene",
        )
        .unwrap();
    commit_all(&mut service, project_id, "Add retired scene on main");

    service.create_branch(project_id, "feature/ff").unwrap();
    service.switch_branch(project_id, "feature/ff").unwrap();
    service
        .delete_scene(ProjectDeleteSceneRequest {
            project_id,
            scene_id: retired_scene.scene_id,
        })
        .unwrap();
    let added_scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Feature Scene",
        )
        .unwrap();
    commit_all(
        &mut service,
        project_id,
        "Replace retired scene with feature scene",
    );
    let feature_head = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    service.switch_branch(project_id, &main_branch).unwrap();

    // Seed v3 cache state for the scene that will be removed by fast-forward merge.
    let config = crate::cache::hydration::default_project_cache_config_hash();
    let store = crate::cache::SceneCacheStore::new(&project_root);
    let generation = store
        .advance_generation(retired_scene.scene_id, config)
        .unwrap();
    let mut descriptor = crate::cache::contract::SceneCacheDescriptorV3::invalidated(
        retired_scene.scene_id,
        generation,
        config,
    );
    descriptor.state = crate::cache::contract::SceneCacheState::Partial;
    crate::cache::warming::runtime::build_and_publish_scene_cache_generation(
        &project_root,
        &descriptor,
    )
    .unwrap();
    store
        .object_store(retired_scene.scene_id)
        .unwrap()
        .put(b"retired-scene-cache")
        .unwrap();

    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/ff"))
        .expect("fast-forward preview should succeed");
    assert_eq!(preview.status, BranchMergePreviewStatus::FastForward);
    assert_eq!(preview.target_branch, main_branch);
    assert_eq!(preview.source_branch, "feature/ff");
    assert_eq!(preview.binding.source_head, feature_head);
    assert!(preview.validation_notes.is_empty());
    assert!(!preview.changed_paths.is_empty());

    let outcome = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/ff".to_owned(),
            binding: preview.binding.clone(),
            resolutions: Vec::new(),
            message: None,
        })
        .expect("fast-forward merge should execute");

    let BranchMergeOutcome::Merged {
        project,
        repository,
        nodes,
        counts,
        revision,
        fast_forward,
        changed_paths,
    } = outcome
    else {
        panic!("expected Merged outcome, got {outcome:?}");
    };
    assert!(fast_forward);
    assert_eq!(revision.id, feature_head);
    assert_eq!(
        repository.active_branch.as_deref(),
        Some(main_branch.as_str())
    );
    assert_eq!(repository.head.as_ref().unwrap().id, feature_head);
    assert!(!repository.dirty);
    assert_eq!(project.counts, counts);
    assert!(!changed_paths.is_empty());
    assert!(nodes.iter().any(|node| matches!(
        node,
        usd_project::ProjectContentNode::Scene { scene_id, name, .. }
            if *scene_id == added_scene.scene_id && name == "Feature Scene"
    )));
    assert!(!nodes.iter().any(|node| matches!(
        node,
        usd_project::ProjectContentNode::Scene { scene_id, .. }
            if *scene_id == retired_scene.scene_id
    )));

    // Cache descriptor for the removed scene must be retired cleanly.
    assert!(
        store
            .load_descriptor(retired_scene.scene_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .load_activation(retired_scene.scene_id)
            .unwrap()
            .is_none()
    );

    // Subsequent preview and merge report UpToDate.
    let second_preview = service
        .preview_branch_merge(preview_request(project_id, "feature/ff"))
        .unwrap();
    assert_eq!(second_preview.status, BranchMergePreviewStatus::UpToDate);
    let up_to_date = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/ff".to_owned(),
            binding: second_preview.binding,
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(up_to_date, BranchMergeOutcome::UpToDate { .. }));
}

#[test]
fn clean_three_way_merge_creates_two_parent_commit_and_updates_projection() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Clean Three Way");

    let scene_a = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Scene Alpha",
        )
        .unwrap();
    let scene_b = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Scene Beta",
        )
        .unwrap();
    commit_all(&mut service, project_id, "Create alpha and beta scenes");

    service.create_branch(project_id, "feature/beta").unwrap();

    // Edit Scene Alpha on main.
    let alpha_path = scene_usda_path(&project_root, scene_a.scene_id);
    let alpha_stage = Stage::open(alpha_path.to_string_lossy().as_ref()).unwrap();
    alpha_stage
        .define_prim("/SceneRoot/MainOnlyGeometry")
        .unwrap()
        .set_type_name("Xform")
        .unwrap();
    alpha_stage
        .root_layer()
        .export(alpha_path.to_string_lossy().as_ref())
        .unwrap();
    commit_all(&mut service, project_id, "Edit alpha on main");
    let main_head_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    // Edit Scene Beta on feature branch.
    service.switch_branch(project_id, "feature/beta").unwrap();
    let beta_path = scene_usda_path(&project_root, scene_b.scene_id);
    let beta_stage = Stage::open(beta_path.to_string_lossy().as_ref()).unwrap();
    beta_stage
        .define_prim("/SceneRoot/FeatureOnlyGeometry")
        .unwrap()
        .set_type_name("Xform")
        .unwrap();
    beta_stage
        .root_layer()
        .export(beta_path.to_string_lossy().as_ref())
        .unwrap();
    commit_all(&mut service, project_id, "Edit beta on feature");
    let feature_head = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    service.switch_branch(project_id, &main_branch).unwrap();

    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/beta"))
        .expect("clean 3-way preview should succeed");
    assert_eq!(preview.status, BranchMergePreviewStatus::CleanMerge);
    assert!(preview.binding.merge_base.is_some());
    assert!(preview.validation_notes.is_empty());

    let outcome = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/beta".to_owned(),
            binding: preview.binding,
            resolutions: Vec::new(),
            message: Some("Integrate feature beta geometry".to_owned()),
        })
        .expect("clean 3-way merge should succeed");

    let BranchMergeOutcome::Merged {
        project,
        repository,
        nodes,
        counts,
        revision,
        fast_forward,
        ..
    } = outcome
    else {
        panic!("expected Merged outcome, got {outcome:?}");
    };
    assert!(!fast_forward);
    assert!(!repository.dirty);
    assert_eq!(repository.head.as_ref().unwrap().id, revision.id);
    assert_eq!(project.counts, counts);
    assert!(nodes.iter().any(|node| matches!(
        node,
        usd_project::ProjectContentNode::Scene { scene_id, .. } if *scene_id == scene_a.scene_id
    )));
    assert!(nodes.iter().any(|node| matches!(
        node,
        usd_project::ProjectContentNode::Scene { scene_id, .. } if *scene_id == scene_b.scene_id
    )));

    let git_repo = usd_git::Repository::open(&project_root).unwrap();
    let merge_commit = git_repo
        .read_commit(&RevisionId::new(revision.id.clone()))
        .unwrap();
    assert_eq!(merge_commit.parents.len(), 2);
    assert_eq!(merge_commit.parents[0].as_str(), main_head_before);
    assert_eq!(merge_commit.parents[1].as_str(), feature_head);
    assert!(
        merge_commit
            .message
            .contains("Integrate feature beta geometry")
    );

    let merged_alpha = Stage::open(alpha_path.to_string_lossy().as_ref()).unwrap();
    assert!(merged_alpha.prim("/SceneRoot/MainOnlyGeometry").is_ok());
    let merged_beta = Stage::open(beta_path.to_string_lossy().as_ref()).unwrap();
    assert!(merged_beta.prim("/SceneRoot/FeatureOnlyGeometry").is_ok());
}

#[test]
fn conflicting_usda_surfaces_conflicts_blocks_unresolved_and_merges_with_explicit_choice() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Conflicting Usda");

    let shared_scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Shared Scene",
        )
        .unwrap();
    let shared_path = scene_usda_path(&project_root, shared_scene.scene_id);
    let base_stage = Stage::open(shared_path.to_string_lossy().as_ref()).unwrap();
    base_stage
        .define_prim("/SceneRoot/SharedVariant")
        .unwrap()
        .set_type_name("Xform")
        .unwrap();
    base_stage
        .root_layer()
        .export(shared_path.to_string_lossy().as_ref())
        .unwrap();
    commit_all(&mut service, project_id, "Base shared scene");

    service.create_branch(project_id, "feature/theirs").unwrap();
    service.create_branch(project_id, "feature/ours").unwrap();

    // Mutate SharedVariant on main.
    let base_text = fs::read_to_string(&shared_path).unwrap();
    fs::write(
        &shared_path,
        base_text.replace("SharedVariant", "MainVariant"),
    )
    .unwrap();
    commit_all(&mut service, project_id, "Rename prim on main");
    let main_head = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    // Mutate the same line differently on feature/theirs.
    service.switch_branch(project_id, "feature/theirs").unwrap();
    fs::write(
        &shared_path,
        base_text.replace("SharedVariant", "TheirsVariant"),
    )
    .unwrap();
    commit_all(&mut service, project_id, "Rename prim on theirs");

    // Mutate the same line differently on feature/ours.
    service.switch_branch(project_id, "feature/ours").unwrap();
    fs::write(
        &shared_path,
        base_text.replace("SharedVariant", "OtherVariant"),
    )
    .unwrap();
    commit_all(&mut service, project_id, "Rename prim on other");

    service.switch_branch(project_id, &main_branch).unwrap();

    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/theirs"))
        .expect("conflicting preview should succeed");
    let BranchMergePreviewStatus::Conflicts { conflicts } = preview.status else {
        panic!("expected Conflicts status, got {:?}", preview.status);
    };
    assert_eq!(conflicts.len(), 1);
    let conflict = &conflicts[0];
    assert_eq!(conflict.kind, BranchMergeConflictKind::ContentConflict);
    assert!(conflict.conflict_id.starts_with("merge:content:"));
    assert!(
        conflict
            .ours_preview
            .as_deref()
            .is_some_and(|text| text.contains("MainVariant"))
    );
    assert!(
        conflict
            .theirs_preview
            .as_deref()
            .is_some_and(|text| text.contains("TheirsVariant"))
    );
    assert_eq!(
        conflict.allowed_choices,
        vec![
            BranchMergeConflictChoice::KeepOurs,
            BranchMergeConflictChoice::AcceptTheirs,
        ]
    );

    // Unresolved merge must fail closed without mutating HEAD.
    let unresolved = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/theirs".to_owned(),
            binding: preview.binding.clone(),
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(
        unresolved,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeConflict,
            ref conflicts,
            ..
        } if conflicts.len() == 1
    ));

    // Unknown, wrong-kind-tag, and duplicate resolution IDs must also fail closed.
    let unknown = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/theirs".to_owned(),
            binding: preview.binding.clone(),
            resolutions: vec![BranchMergeConflictResolution {
                conflict_id: "merge:content:does/not/exist.usda".to_owned(),
                choice: BranchMergeConflictChoice::KeepOurs,
            }],
            message: None,
        })
        .unwrap();
    assert!(matches!(
        unknown,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeConflict,
            ..
        }
    ));

    let wrong_kind_id = conflict
        .conflict_id
        .replacen("merge:content:", "merge:delete_modify:", 1);
    let wrong_kind = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/theirs".to_owned(),
            binding: preview.binding.clone(),
            resolutions: vec![BranchMergeConflictResolution {
                conflict_id: wrong_kind_id,
                choice: BranchMergeConflictChoice::KeepOurs,
            }],
            message: None,
        })
        .unwrap();
    assert!(matches!(
        wrong_kind,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeConflict,
            ..
        }
    ));

    let duplicate = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/theirs".to_owned(),
            binding: preview.binding.clone(),
            resolutions: vec![
                BranchMergeConflictResolution {
                    conflict_id: conflict.conflict_id.clone(),
                    choice: BranchMergeConflictChoice::KeepOurs,
                },
                BranchMergeConflictResolution {
                    conflict_id: conflict.conflict_id.clone(),
                    choice: BranchMergeConflictChoice::AcceptTheirs,
                },
            ],
            message: None,
        })
        .unwrap();
    assert!(matches!(
        duplicate,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeConflict,
            ..
        }
    ));
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        main_head
    );

    // Resolve with AcceptTheirs -> creates valid 2-parent merge commit.
    let merged_theirs = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/theirs".to_owned(),
            binding: preview.binding,
            resolutions: vec![BranchMergeConflictResolution {
                conflict_id: conflict.conflict_id.clone(),
                choice: BranchMergeConflictChoice::AcceptTheirs,
            }],
            message: None,
        })
        .unwrap();
    let BranchMergeOutcome::Merged {
        revision: theirs_revision,
        fast_forward,
        ..
    } = merged_theirs
    else {
        panic!("expected Merged after AcceptTheirs, got {merged_theirs:?}");
    };
    assert!(!fast_forward);
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .read_commit(&RevisionId::new(theirs_revision.id))
            .unwrap()
            .parents
            .len(),
        2
    );
    let stage_after_theirs = Stage::open(shared_path.to_string_lossy().as_ref()).unwrap();
    assert!(stage_after_theirs.prim("/SceneRoot/TheirsVariant").is_ok());

    // Now preview and merge feature/ours with KeepOurs -> preserves TheirsVariant.
    let preview_keep = service
        .preview_branch_merge(preview_request(project_id, "feature/ours"))
        .unwrap();
    let BranchMergePreviewStatus::Conflicts {
        conflicts: keep_conflicts,
    } = preview_keep.status
    else {
        panic!("expected Conflicts status, got {:?}", preview_keep.status);
    };
    let merged_ours = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/ours".to_owned(),
            binding: preview_keep.binding,
            resolutions: vec![BranchMergeConflictResolution {
                conflict_id: keep_conflicts[0].conflict_id.clone(),
                choice: BranchMergeConflictChoice::KeepOurs,
            }],
            message: None,
        })
        .unwrap();
    assert!(matches!(
        merged_ours,
        BranchMergeOutcome::Merged {
            fast_forward: false,
            ..
        }
    ));
    let stage_after_keep = Stage::open(shared_path.to_string_lossy().as_ref()).unwrap();
    assert!(stage_after_keep.prim("/SceneRoot/TheirsVariant").is_ok());
}

#[test]
fn clean_git_merge_with_broken_usd_composition_blocks_preview_and_merge_without_mutation() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Broken Composition");

    let scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Composition Scene",
        )
        .unwrap();
    let scene_path = scene_usda_path(&project_root, scene.scene_id);
    let helper_path = scene_path.parent().unwrap().join("helper_layer.usda");
    fs::write(
        &helper_path,
        "#usda 1.0\n(\n    defaultPrim = \"Helper\"\n)\n\ndef Xform \"Helper\" {}\n",
    )
    .unwrap();
    commit_all(&mut service, project_id, "Add helper layer");

    service.create_branch(project_id, "feature/ref").unwrap();

    // Main deletes the helper layer (valid on main because scene does not reference it).
    fs::remove_file(&helper_path).unwrap();
    commit_all(&mut service, project_id, "Delete unused helper layer");

    let head_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();
    let index_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .index_snapshot()
        .unwrap()
        .fingerprint;
    let scene_bytes_before = fs::read(&scene_path).unwrap();

    // Feature adds a reference to helper_layer.usda (valid on feature where helper exists).
    service.switch_branch(project_id, "feature/ref").unwrap();
    let base_scene_text = fs::read_to_string(&scene_path).unwrap();
    let insert_pos = base_scene_text.rfind('}').expect("closing brace in scene");
    let mut referenced_scene = base_scene_text[..insert_pos].to_owned();
    referenced_scene.push_str(
        "    def Xform \"ExternalPart\" (\n        prepend references = @./helper_layer.usda@\n    )\n    {\n    }\n}\n",
    );
    fs::write(&scene_path, referenced_scene).unwrap();
    // Verify feature branch itself opens without composition errors.
    let feature_stage = Stage::open(scene_path.to_string_lossy().as_ref()).unwrap();
    assert!(feature_stage.composition_errors().is_empty());
    commit_all(&mut service, project_id, "Reference helper layer");

    service.switch_branch(project_id, &main_branch).unwrap();

    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/ref"))
        .expect("preview should return Blocked rather than transport error");
    assert!(matches!(
        preview.status,
        BranchMergePreviewStatus::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            ..
        }
    ));

    let merge_outcome = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/ref".to_owned(),
            binding: preview.binding,
            resolutions: Vec::new(),
            message: None,
        })
        .expect("merge should return Blocked outcome");
    assert!(matches!(
        merge_outcome,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            ..
        }
    ));

    let repo_after = usd_git::Repository::open(&project_root).unwrap();
    assert_eq!(
        repo_after.head().unwrap().unwrap().id().as_str(),
        head_before
    );
    assert_eq!(
        repo_after.index_snapshot().unwrap().fingerprint,
        index_before
    );
    assert!(!repo_after.working_tree_status().unwrap().dirty);
    assert_eq!(fs::read(&scene_path).unwrap(), scene_bytes_before);
}

#[test]
fn clean_git_merge_with_duplicate_semantic_identity_blocks_validation() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Semantic Collision");

    let scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Semantic Scene",
        )
        .unwrap();
    let scene_path = scene_usda_path(&project_root, scene.scene_id);
    let base_scene = fs::read_to_string(&scene_path).unwrap();
    let close = base_scene.rfind('}').expect("closing brace");
    let mut padded = base_scene[..close].to_owned();
    padded.push_str(
        "    def Xform \"NorthZone\"\n    {\n    }\n\n    def Xform \"SeparatorA\" {}\n    def Xform \"SeparatorB\" {}\n    def Xform \"SeparatorC\" {}\n    def Xform \"SeparatorD\" {}\n\n    def Xform \"SouthZone\"\n    {\n    }\n}\n",
    );
    fs::write(&scene_path, &padded).unwrap();
    commit_all(&mut service, project_id, "Base zones for semantic test");

    service.create_branch(project_id, "feature/dup").unwrap();

    // Main authors entity id "beam-dup-1" in NorthZone.
    let main_text = padded.replace(
        "    def Xform \"NorthZone\"\n    {\n    }",
        "    def Xform \"NorthZone\"\n    {\n        def Xform \"NorthBeam\" (\n            customData = {\n                dictionary nemeton = {\n                    string id = \"beam-dup-1\"\n                    string name = \"North Beam\"\n                    string role = \"instance\"\n                    string source = \"revit\"\n                }\n            }\n        )\n        {\n        }\n    }",
    );
    fs::write(&scene_path, main_text).unwrap();
    commit_all(&mut service, project_id, "Author NorthBeam on main");

    // Feature authors the exact same semantic identity in SouthZone (clean 3-way text merge).
    service.switch_branch(project_id, "feature/dup").unwrap();
    let feature_text = padded.replace(
        "    def Xform \"SouthZone\"\n    {\n    }",
        "    def Xform \"SouthZone\"\n    {\n        def Xform \"SouthBeam\" (\n            customData = {\n                dictionary nemeton = {\n                    string id = \"beam-dup-1\"\n                    string name = \"South Beam\"\n                    string role = \"instance\"\n                    string source = \"revit\"\n                }\n            }\n        )\n        {\n        }\n    }",
    );
    fs::write(&scene_path, feature_text).unwrap();
    commit_all(&mut service, project_id, "Author SouthBeam on feature");

    service.switch_branch(project_id, &main_branch).unwrap();
    let head_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/dup"))
        .unwrap();
    assert!(matches!(
        preview.status,
        BranchMergePreviewStatus::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            ..
        }
    ));

    let outcome = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/dup".to_owned(),
            binding: preview.binding,
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(
        outcome,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            ..
        }
    ));
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        head_before
    );
}

#[test]
fn dirty_worktree_stale_binding_unsaved_live_edits_and_conflicted_index_fail_closed() {
    let (dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Fail Closed");
    let scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "Guard Scene",
        )
        .unwrap();
    commit_all(&mut service, project_id, "Add guard scene");

    service.create_branch(project_id, "feature/side").unwrap();
    service.switch_branch(project_id, "feature/side").unwrap();
    fs::write(project_root.join("side.txt"), b"side\n").unwrap();
    commit_all(&mut service, project_id, "Add side file");
    service.switch_branch(project_id, &main_branch).unwrap();

    // Unsupported protocol version and invalid/missing/current branch names.
    assert!(matches!(
        service.preview_branch_merge(BranchMergePreviewRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION + 1,
            project_id,
            source_branch: "feature/side".to_owned(),
        }),
        Err(ProjectWriteError::UnsupportedProtocolVersion { .. })
    ));
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, "../unsafe")),
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidBranchName
        })
    ));
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, &main_branch)),
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidBranchName
        })
    ));
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, "does-not-exist")),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::BranchNotFound
        })
    ));

    // Preview while clean, then test unsaved live edits block merge_branch.
    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/side"))
        .unwrap();
    assert_eq!(preview.status, BranchMergePreviewStatus::FastForward);

    let registry_path = dir.path().join("workspace.json");
    let coordinator =
        ProjectPublicationCoordinator::with_runtime_authority(Arc::new(UnsavedLiveAuthority {
            scene_id: scene.scene_id,
            has_unsaved_edits: true,
        }));
    let mut live_service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();
    let live_blocked = live_service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/side".to_owned(),
            binding: preview.binding.clone(),
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(
        live_blocked,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            ..
        }
    ));

    // Dirty working tree fails closed on preview and merge.
    fs::write(project_root.join("untracked.txt"), b"dirty\n").unwrap();
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, "feature/side")),
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::DirtyWorkingTree
        })
    ));
    assert!(matches!(
        service.merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/side".to_owned(),
            binding: preview.binding.clone(),
            resolutions: Vec::new(),
            message: None,
        }),
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::DirtyWorkingTree
        })
    ));
    fs::remove_file(project_root.join("untracked.txt")).unwrap();

    // Concurrent commit invalidates the preview binding cleanly.
    fs::write(project_root.join("concurrent.txt"), b"concurrent\n").unwrap();
    commit_all(&mut service, project_id, "Concurrent commit on main");
    let head_after_concurrent = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap()
        .id()
        .to_string();

    let stale = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/side".to_owned(),
            binding: preview.binding,
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(
        stale,
        BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::ConcurrentChange,
            ..
        }
    ));
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        head_after_concurrent
    );

    // Unrelated history fails with MergeUnrelatedHistories.
    run_git(&project_root, &["checkout", "--orphan", "orphan-branch"]);
    run_git(&project_root, &["rm", "-rf", "."]);
    fs::write(project_root.join("orphan.txt"), b"orphan\n").unwrap();
    run_git(&project_root, &["add", "orphan.txt"]);
    run_git(&project_root, &["commit", "-m", "Orphan root"]);
    run_git(&project_root, &["checkout", main_branch.as_str()]);
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, "orphan-branch")),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::MergeUnrelatedHistories
        })
    ));

    // Conflicted index fails with ConflictedIndex.
    fs::write(project_root.join("conflict.txt"), b"base\n").unwrap();
    commit_all(&mut service, project_id, "Add conflict base");
    service.create_branch(project_id, "feature/idx").unwrap();
    fs::write(project_root.join("conflict.txt"), b"main\n").unwrap();
    commit_all(&mut service, project_id, "Edit conflict on main");
    service.switch_branch(project_id, "feature/idx").unwrap();
    fs::write(project_root.join("conflict.txt"), b"idx\n").unwrap();
    commit_all(&mut service, project_id, "Edit conflict on idx");
    let raw_merge = std::process::Command::new("git")
        .current_dir(&project_root)
        .args(["merge", main_branch.as_str()])
        .output()
        .unwrap();
    assert!(!raw_merge.status.success(), "git merge should conflict");
    assert!(matches!(
        service.preview_branch_merge(preview_request(project_id, &main_branch)),
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ConflictedIndex
        })
    ));
}

#[test]
fn merge_retains_distinct_source_baselines_and_warns_when_baseline_ref_is_missing() {
    let (_dir, project_root, mut service, project_id, main_branch) =
        setup_git_project("Source Baselines");
    let layout = ProjectStorageLayout::new(&project_root);

    let add_model_with_baseline =
        |model_id: ModelId, key: &str, display_name: &str, baseline: SourceBaselineAssociation| {
            let model_dir = layout.canonical_models_dir().join(key);
            fs::create_dir_all(&model_dir).unwrap();
            fs::write(
                model_dir.join("model.usda"),
                "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\n\ndef Xform \"ModelRoot\" {}\n",
            )
            .unwrap();
            let mut manifest = ManifestStore::read_validated(&project_root)
                .unwrap()
                .raw()
                .clone();
            manifest.models.push(ModelManifestEntry {
                id: model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: StorageKey::new(key).unwrap(),
                display_name: display_name.to_owned(),
                engineering_profile: None,
                source_baseline: Some(baseline),
            });
            ManifestStore::write_manifest_atomic(&project_root, &manifest).unwrap();
        };

    // Create Model A with a real protected source snapshot on main.
    let model_a_id = ModelId::new_v4();
    let snap_a_src = tempdir().unwrap();
    fs::write(
        snap_a_src.path().join("source.usda"),
        "#usda 1.0\ndef Xform \"SourceA\" {}\n",
    )
    .unwrap();
    let mut git_repo = usd_git::Repository::open(&project_root).unwrap();
    let snap_a = git_repo
        .create_source_snapshot(&model_a_id.to_string(), snap_a_src.path(), "Snapshot A")
        .unwrap();
    drop(git_repo);
    add_model_with_baseline(
        model_a_id,
        "model-a",
        "Model A",
        SourceBaselineAssociation {
            snapshot_id: snap_a.snapshot_id.as_str().to_owned(),
            ref_name: snap_a.ref_name.clone(),
            source_fingerprint: "a".repeat(64),
            profile_hash: None,
            normalization_recipe_hash: None,
            source_document_scope: format!("model:{model_a_id}"),
        },
    );
    commit_all(&mut service, project_id, "Add Model A with source baseline");

    // Branch feature/model-b adds Model B with its own protected source snapshot.
    service
        .create_branch(project_id, "feature/model-b")
        .unwrap();
    service
        .switch_branch(project_id, "feature/model-b")
        .unwrap();

    let model_b_id = ModelId::new_v4();
    let snap_b_src = tempdir().unwrap();
    fs::write(
        snap_b_src.path().join("source.usda"),
        "#usda 1.0\ndef Xform \"SourceB\" {}\n",
    )
    .unwrap();
    let mut git_repo = usd_git::Repository::open(&project_root).unwrap();
    let snap_b = git_repo
        .create_source_snapshot(&model_b_id.to_string(), snap_b_src.path(), "Snapshot B")
        .unwrap();
    drop(git_repo);
    add_model_with_baseline(
        model_b_id,
        "model-b",
        "Model B",
        SourceBaselineAssociation {
            snapshot_id: snap_b.snapshot_id.as_str().to_owned(),
            ref_name: snap_b.ref_name.clone(),
            source_fingerprint: "b".repeat(64),
            profile_hash: None,
            normalization_recipe_hash: None,
            source_document_scope: format!("model:{model_b_id}"),
        },
    );
    commit_all(&mut service, project_id, "Add Model B with source baseline");

    service.switch_branch(project_id, &main_branch).unwrap();
    let preview = service
        .preview_branch_merge(preview_request(project_id, "feature/model-b"))
        .unwrap();
    assert_eq!(preview.status, BranchMergePreviewStatus::FastForward);
    assert!(
        preview.validation_notes.is_empty(),
        "both source snapshots are present and verifiable: {:?}",
        preview.validation_notes
    );

    let outcome = service
        .merge_branch(BranchMergeConfirmRequest {
            protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            project_id,
            source_branch: "feature/model-b".to_owned(),
            binding: preview.binding,
            resolutions: Vec::new(),
            message: None,
        })
        .unwrap();
    assert!(matches!(outcome, BranchMergeOutcome::Merged { .. }));

    // Both distinct source snapshots remain intact and verifiable after merge.
    let git_repo = usd_git::Repository::open(&project_root).unwrap();
    git_repo
        .verify_source_snapshot(&snap_a.ref_name, &snap_a.snapshot_id)
        .expect("Model A source baseline remains intact");
    git_repo
        .verify_source_snapshot(&snap_b.ref_name, &snap_b.snapshot_id)
        .expect("Model B source baseline remains intact");
    drop(git_repo);

    // Branch referencing a missing source snapshot ref surfaces explicit validation_notes.
    service
        .create_branch(project_id, "feature/missing-baseline")
        .unwrap();
    service
        .switch_branch(project_id, "feature/missing-baseline")
        .unwrap();
    let model_c_id = ModelId::new_v4();
    let missing_snapshot_id = "c".repeat(40);
    let missing_ref = source_baseline_ref_name(model_c_id, &missing_snapshot_id);
    add_model_with_baseline(
        model_c_id,
        "model-c",
        "Model C",
        SourceBaselineAssociation {
            snapshot_id: missing_snapshot_id,
            ref_name: missing_ref.clone(),
            source_fingerprint: "d".repeat(64),
            profile_hash: None,
            normalization_recipe_hash: None,
            source_document_scope: format!("model:{model_c_id}"),
        },
    );
    commit_all(
        &mut service,
        project_id,
        "Add Model C with missing baseline ref",
    );

    service.switch_branch(project_id, &main_branch).unwrap();
    let missing_preview = service
        .preview_branch_merge(preview_request(project_id, "feature/missing-baseline"))
        .unwrap();
    assert_eq!(
        missing_preview.status,
        BranchMergePreviewStatus::FastForward
    );
    assert_eq!(missing_preview.validation_notes.len(), 1);
    assert!(missing_preview.validation_notes[0].contains(&missing_ref));
    assert!(missing_preview.validation_notes[0].contains("Model C"));
}
