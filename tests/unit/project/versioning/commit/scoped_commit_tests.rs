use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use openusd::usd::Stage;
use project_protocol::{
    CommitScopeExpansionReason, CommitScopeFileKind, CommitScopeNodeSelection,
    CommitScopePreviewRequest, PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, ProjectCommitRequest,
    ProjectCommitTarget, ProjectWriteError, ProjectWriteErrorCode, ProjectWriteTarget,
    ScopedCommitOutcome, ScopedCommitRequest,
};
use project_support::run_git;
use tempfile::tempdir;
use usd_bevy::LiveRevision;
use usd_git::GitRepository;
use usd_project::{
    ModelId, ModelManifestEntry, ModelSourceKind, ProjectId, ProjectRoot, SceneId, SceneMember,
    SceneMemberId, SceneMemberTarget, ScenePlacementTransform, StorageKey,
};

use super::super::ProjectApplicationService;
use super::super::ProjectPublicationCoordinator;
use super::super::ProjectRuntimeAuthority;
use super::super::ProjectRuntimeSnapshot;
use super::add_scene_marker;
use crate::document::runtime::authority::ProjectRuntimeLiveSummary;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;

#[derive(Clone)]
struct ConfigurableRuntimeAuthority {
    state: Arc<Mutex<Option<LiveSessionState>>>,
    fail_finish: Arc<AtomicBool>,
    begin_calls: Arc<AtomicUsize>,
    finish_calls: Arc<AtomicUsize>,
    abort_calls: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct LiveSessionState {
    scene_id: SceneId,
    live_revision: LiveRevision,
    has_unsaved_edits: bool,
    opened_root_digest: Option<[u8; 32]>,
    root_layer: Vec<u8>,
}

impl ConfigurableRuntimeAuthority {
    fn new(session: Option<LiveSessionState>) -> Self {
        Self {
            state: Arc::new(Mutex::new(session)),
            fail_finish: Arc::new(AtomicBool::new(false)),
            begin_calls: Arc::new(AtomicUsize::new(0)),
            finish_calls: Arc::new(AtomicUsize::new(0)),
            abort_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn bump_revision(&self, next_revision: u64) {
        if let Some(session) = self.state.lock().unwrap().as_mut() {
            session.live_revision = LiveRevision(next_revision);
        }
    }

    fn set_fail_finish(&self, fail: bool) {
        self.fail_finish.store(fail, Ordering::SeqCst);
    }
}

impl ProjectRuntimeAuthority for ConfigurableRuntimeAuthority {
    fn inspect_live_state(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
    ) -> Result<Option<ProjectRuntimeLiveSummary>, ProjectWriteError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .as_ref()
            .map(|session| ProjectRuntimeLiveSummary {
                scene_id: session.scene_id,
                live_revision: session.live_revision,
                has_unsaved_edits: session.has_unsaved_edits,
                root_layer_digest: *blake3::hash(&session.root_layer).as_bytes(),
                root_layer: session
                    .has_unsaved_edits
                    .then(|| session.root_layer.clone()),
            }))
    }

    fn begin_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        target: &ProjectCommitTarget,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        self.begin_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.state.lock().unwrap();
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let allowed = match target {
            ProjectCommitTarget::Project => true,
            ProjectCommitTarget::Scene(scene_id) => *scene_id == session.scene_id,
        };
        if !allowed {
            return Ok(None);
        }
        Ok(Some(ProjectRuntimeSnapshot {
            lease_id: "scoped-live-lease".to_owned(),
            session_id: 7,
            scene_id: session.scene_id,
            live_revision: session.live_revision,
            opened_root_digest: session.opened_root_digest,
            root_layer: session.root_layer.clone(),
        }))
    }

    fn finish_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _revision: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        self.finish_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_finish.load(Ordering::SeqCst) {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            });
        }
        Ok(())
    }

    fn validate_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        let guard = self.state.lock().unwrap();
        let matches = guard
            .as_ref()
            .is_some_and(|session| session.live_revision == live_revision);
        if matches {
            Ok(())
        } else {
            Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ConcurrentChange,
            })
        }
    }

    fn abort_commit(&self, _project_root: &Path, _project_id: ProjectId, _lease_id: &str) {
        self.abort_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn snapshot_for_export(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _scene_id: SceneId,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }
}

fn setup_two_scene_project(
    name: &str,
) -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    ProjectApplicationService,
    ProjectId,
    SceneId,
    SceneId,
    SceneId,
) {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let registry_path = directory.path().join("workspace.json");
    let mut service = ProjectApplicationService::open(&registry_path).unwrap();
    let project = service.create_project(&parent, name).unwrap();
    let scene_a = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "SceneAlpha",
        )
        .unwrap();
    let scene_b = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "SceneBeta",
        )
        .unwrap();
    let project_root = parent.join(name);
    service
        .commit(ProjectCommitRequest {
            project_id: project.id,
            target: ProjectCommitTarget::Project,
            message: "Initial baseline".to_owned(),
        })
        .unwrap();
    let manifest = ManifestStore::read_validated(&project_root).unwrap();
    let ProjectRoot::Scene(root_scene_id) = manifest.raw().root else {
        panic!("project must have a protected root scene");
    };
    (
        directory,
        registry_path,
        project_root,
        service,
        project.id,
        root_scene_id,
        scene_a.scene_id,
        scene_b.scene_id,
    )
}

fn rel_scene_path(project_root: &Path, scene_id: SceneId) -> String {
    let abs = crate::project::scene::authoring::scene_path(project_root, scene_id);
    abs.strip_prefix(project_root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

fn preview_request(
    project_id: ProjectId,
    selected_nodes: Vec<CommitScopeNodeSelection>,
) -> CommitScopePreviewRequest {
    CommitScopePreviewRequest {
        protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
        project_id,
        selected_nodes,
        query_generation: 1,
    }
}

fn build_live_scene_bytes(
    project_root: &Path,
    scene_id: SceneId,
    prim_name: &str,
) -> (Vec<u8>, [u8; 32]) {
    let path = crate::project::scene::authoring::scene_path(project_root, scene_id);
    let original = fs::read(&path).unwrap();
    let digest = *blake3::hash(&original).as_bytes();
    let stage = Stage::open(path.to_string_lossy().as_ref()).unwrap();
    usd_bevy::authoring::define_prim(&stage, &format!("/SceneRoot/{prim_name}"), "Xform").unwrap();
    let modified = stage.root_layer().export_to_string().unwrap().into_bytes();
    (modified, digest)
}

#[test]
fn scoped_commit_auto_saves_live_scene_and_preserves_unrelated_staged_unstaged_and_untracked() {
    let (_dir, registry_path, project_root, _service, project_id, _root_id, scene_a, scene_b) =
        setup_two_scene_project("Scoped Live Preserve");

    let path_a_rel = rel_scene_path(&project_root, scene_a);
    let path_b_rel = rel_scene_path(&project_root, scene_b);
    let path_b_abs = project_root.join(&path_b_rel);

    // Prepare B with a staged index entry, a distinct unstaged worktree edit,
    // and an unrelated untracked file.
    add_scene_marker(&project_root, scene_b, "StagedB");
    run_git(&project_root, &["add", &path_b_rel]);
    let repo_before = usd_git::Repository::open(&project_root).unwrap();
    let staged_b_oid = repo_before
        .index_snapshot()
        .unwrap()
        .entries
        .get(Path::new(&path_b_rel))
        .expect("scene B should be staged in index")
        .object_id
        .clone();

    add_scene_marker(&project_root, scene_b, "UnstagedB");
    let unstaged_b_bytes = fs::read(&path_b_abs).unwrap();
    let untracked_path = project_root.join("notes/untracked_b.txt");
    fs::create_dir_all(untracked_path.parent().unwrap()).unwrap();
    fs::write(&untracked_path, b"keep untracked").unwrap();

    // Prepare A with unsaved live edits (disk copy matches HEAD).
    let (live_a_bytes, opened_digest) =
        build_live_scene_bytes(&project_root, scene_a, "LiveAutoSavedA");
    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(3),
        has_unsaved_edits: true,
        opened_root_digest: Some(opened_digest),
        root_layer: live_a_bytes,
    })));
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority.clone());
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    assert_eq!(preview.files.len(), 1);
    assert_eq!(preview.files[0].relative_path, path_a_rel);
    assert!(preview.files[0].requires_auto_save);
    assert_eq!(preview.unsaved_live_scopes, vec![scene_a.to_string()]);
    assert!(
        preview
            .expansion_reasons
            .contains(&CommitScopeExpansionReason::UnsavedLiveEdits)
    );
    assert_eq!(
        preview
            .approval_binding
            .live_revisions
            .get(&scene_a.to_string()),
        Some(&3)
    );
    assert!(preview.unselected_preserved_count >= 2);
    assert_eq!(
        authority.begin_calls.load(Ordering::SeqCst),
        0,
        "preview must not acquire a commit lease"
    );

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Commit Scene Alpha with live edits".to_owned(),
        })
        .unwrap();

    let ScopedCommitOutcome::Completed {
        revision,
        changed_paths,
        auto_saved_paths,
        remaining_dirty,
        ..
    } = outcome
    else {
        panic!("expected Completed outcome, got {outcome:?}");
    };
    assert_eq!(changed_paths, vec![path_a_rel.clone()]);
    assert_eq!(auto_saved_paths, vec![path_a_rel.clone()]);
    assert!(remaining_dirty);
    assert_eq!(authority.finish_calls.load(Ordering::SeqCst), 1);

    // Verify Scene A was auto-saved to disk and committed into HEAD.
    let disk_a = fs::read_to_string(project_root.join(&path_a_rel)).unwrap();
    assert!(disk_a.contains("LiveAutoSavedA"));
    let repo_after = usd_git::Repository::open(&project_root).unwrap();
    let materialized = tempdir().unwrap();
    repo_after
        .materialize_revision(&usd_git::RevisionId::new(revision.id), materialized.path())
        .unwrap();
    let committed_a = fs::read_to_string(materialized.path().join(&path_a_rel)).unwrap();
    assert!(committed_a.contains("LiveAutoSavedA"));
    assert!(!materialized.path().join("notes/untracked_b.txt").exists());

    // Verify Scene B's staged index OID, unstaged bytes, and untracked file were preserved.
    let staged_b_after = repo_after
        .index_snapshot()
        .unwrap()
        .entries
        .get(Path::new(&path_b_rel))
        .expect("scene B must remain staged")
        .object_id
        .clone();
    assert_eq!(staged_b_after, staged_b_oid);
    assert_eq!(fs::read(&path_b_abs).unwrap(), unstaged_b_bytes);
    assert_eq!(fs::read(&untracked_path).unwrap(), b"keep untracked");
}

#[test]
fn legacy_scene_commit_preserves_unrelated_pre_staged_index_entry() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, scene_b) =
        setup_two_scene_project("Legacy Selective Scene Commit");

    let path_b_rel = rel_scene_path(&project_root, scene_b);
    add_scene_marker(&project_root, scene_b, "StagedBeforeLegacySceneCommit");
    run_git(&project_root, &["add", &path_b_rel]);
    let staged_b_oid = usd_git::Repository::open(&project_root)
        .unwrap()
        .index_snapshot()
        .unwrap()
        .entries
        .get(Path::new(&path_b_rel))
        .unwrap()
        .object_id
        .clone();

    add_scene_marker(&project_root, scene_a, "LegacySceneEdit");
    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(scene_a),
            message: "Legacy scoped scene commit".to_owned(),
        })
        .unwrap();
    assert!(response.repository.dirty);

    let staged_b_after = usd_git::Repository::open(&project_root)
        .unwrap()
        .index_snapshot()
        .unwrap()
        .entries
        .get(Path::new(&path_b_rel))
        .unwrap()
        .object_id
        .clone();
    assert_eq!(
        staged_b_after, staged_b_oid,
        "legacy scene commit must preserve unrelated staged index OID"
    );
}

#[test]
fn shared_model_referenced_by_unselected_scene_requires_explicit_expansion_approval() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, scene_b) =
        setup_two_scene_project("Shared Model Commit");

    // Register a canonical model wrapper and place it in both Scene A and Scene B.
    let model_id = ModelId::new_v4();
    let mut manifest = ManifestStore::read_validated(&project_root)
        .unwrap()
        .raw()
        .clone();
    let model_entry = ModelManifestEntry {
        id: model_id,
        source_kind: ModelSourceKind::Usd,
        storage_key: StorageKey::new("shared_beam").unwrap(),
        display_name: "Shared Beam".to_owned(),
        engineering_profile: None,
        source_baseline: None,
    };
    manifest.models.push(model_entry.clone());
    ManifestStore::write_manifest_atomic(&project_root, &manifest).unwrap();

    let layout = ProjectStorageLayout::new(&project_root);
    let wrapper_path = layout.canonical_model_wrapper_path(&model_entry);
    fs::create_dir_all(wrapper_path.parent().unwrap()).unwrap();
    fs::write(
        &wrapper_path,
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\n\ndef Xform \"ModelRoot\" (\n    customData = {{\n        string \"usdhub:modelId\" = \"{model_id}\"\n        int \"usdhub:schemaVersion\" = 1\n    }}\n)\n{{\n    def Xform \"Source\" {{}}\n}}\n"
        ),
    )
    .unwrap();

    for target_scene in [scene_a, scene_b] {
        crate::project::scene::authoring::author_scene_atomic_with_members(
            &project_root,
            target_scene,
            &[SceneMember {
                id: SceneMemberId::new_v4(),
                target: SceneMemberTarget::Model(model_id),
                name: Some("Shared Beam".to_owned()),
                transform: ScenePlacementTransform::IDENTITY,
            }],
        )
        .unwrap();
    }

    service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: "Commit shared model baseline".to_owned(),
        })
        .unwrap();

    // Modify the shared model wrapper on disk.
    let stage = Stage::open(wrapper_path.to_string_lossy().as_ref()).unwrap();
    usd_bevy::authoring::define_prim(&stage, "/ModelRoot/SharedUpdate", "Xform").unwrap();
    stage
        .root_layer()
        .export(wrapper_path.to_string_lossy().as_ref())
        .unwrap();

    let wrapper_rel = wrapper_path
        .strip_prefix(&project_root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    let shared_entry = preview
        .files
        .iter()
        .find(|entry| entry.relative_path == wrapper_rel)
        .expect("shared model wrapper should be in resolved scope");
    assert_eq!(shared_entry.kind, CommitScopeFileKind::SharedDependency);
    assert!(shared_entry.expanded_from_selection);
    assert_eq!(
        shared_entry.expansion_reason,
        Some(CommitScopeExpansionReason::SharedModelDependency)
    );
    assert!(preview.conflicts.iter().any(|conflict| {
        conflict.relative_path == wrapper_rel && conflict.requires_explicit_expansion
    }));

    let head_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap();

    // Without accepting SharedModelDependency, commit must be blocked.
    let blocked_outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: vec![wrapper_rel.clone()],
            accepted_expansion_reasons: Vec::new(),
            approval_binding: preview.approval_binding.clone(),
            message: "Attempt without shared approval".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        blocked_outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::UnapprovedScopeExpansion,
            ..
        }
    ));
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap(),
        head_before
    );

    // With explicit approval, commit succeeds.
    let completed = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Approved shared model update".to_owned(),
        })
        .unwrap();
    assert!(matches!(completed, ScopedCommitOutcome::Completed { .. }));
}

#[test]
fn scene_member_selection_on_modified_parent_scene_requires_full_scene_expansion_approval() {
    let (_dir, _registry_path, project_root, mut service, project_id, root_scene_id, scene_a, _) =
        setup_two_scene_project("Scene Member Scope");

    let root_path = crate::project::scene::authoring::scene_path(&project_root, root_scene_id);
    let members =
        crate::project::scene::authoring::read_scene_members(&root_path, root_scene_id).unwrap();
    let member_a = members
        .iter()
        .find(|member| member.target == usd_project::SceneMemberTarget::Scene(scene_a))
        .expect("root scene must contain scene A placement");

    add_scene_marker(&project_root, root_scene_id, "RootLevelSceneEdit");
    let root_rel = rel_scene_path(&project_root, root_scene_id);

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::SceneMember {
                scene_id: root_scene_id,
                placement_id: member_a.id,
            }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    let root_entry = preview
        .files
        .iter()
        .find(|file| file.relative_path == root_rel)
        .expect("owning root scene file should be in scope");
    assert!(root_entry.expanded_from_selection);
    assert_eq!(
        root_entry.expansion_reason,
        Some(CommitScopeExpansionReason::AncestorSceneClosure)
    );
    assert!(preview.conflicts.iter().any(|conflict| {
        conflict.relative_path == root_rel && conflict.requires_explicit_expansion
    }));

    let blocked = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: vec![root_rel.clone()],
            accepted_expansion_reasons: Vec::new(),
            approval_binding: preview.approval_binding.clone(),
            message: "Missing full-scene expansion approval".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        blocked,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::UnapprovedScopeExpansion,
            ..
        }
    ));

    let completed = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Approved full-scene commit".to_owned(),
        })
        .unwrap();
    assert!(matches!(completed, ScopedCommitOutcome::Completed { .. }));
}

#[test]
fn unborn_head_subset_selection_requires_unborn_initial_tree_expansion_and_preserves_untracked() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let mut service =
        ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let project = service.create_project(&parent, "Unborn Scoped").unwrap();
    let scene_a = service
        .create_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            "SceneAlpha",
        )
        .unwrap();
    let project_root = parent.join("Unborn Scoped");
    let scratch_path = project_root.join("scratch_untracked.txt");
    fs::write(&scratch_path, b"do not auto commit").unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project.id,
            vec![CommitScopeNodeSelection::Scene {
                scene_id: scene_a.scene_id,
            }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    assert!(
        preview
            .expansion_reasons
            .contains(&CommitScopeExpansionReason::UnbornInitialTree)
    );
    assert!(
        preview
            .files
            .iter()
            .any(|file| file.relative_path == "project.json"
                && file.expansion_reason == Some(CommitScopeExpansionReason::UnbornInitialTree))
    );
    assert!(
        !preview
            .files
            .iter()
            .any(|file| file.relative_path == "scratch_untracked.txt"),
        "unborn initial tree must not silently pull unrelated untracked files"
    );
    assert!(preview.unselected_preserved_count >= 1);

    let blocked = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id: project.id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: Vec::new(),
            approval_binding: preview.approval_binding.clone(),
            message: "Unapproved unborn commit".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        blocked,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::UnapprovedScopeExpansion,
            ..
        }
    ));
    assert!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .is_none()
    );

    let completed = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id: project.id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Initial approved unborn commit".to_owned(),
        })
        .unwrap();
    let ScopedCommitOutcome::Completed {
        revision,
        remaining_dirty,
        ..
    } = completed
    else {
        panic!("expected Completed outcome, got {completed:?}");
    };
    assert!(remaining_dirty);
    let materialized = tempdir().unwrap();
    usd_git::Repository::open(&project_root)
        .unwrap()
        .materialize_revision(&usd_git::RevisionId::new(revision.id), materialized.path())
        .unwrap();
    assert!(!materialized.path().join("scratch_untracked.txt").exists());
    assert_eq!(fs::read(&scratch_path).unwrap(), b"do not auto commit");
}

#[test]
fn conflicted_index_blocks_preview_and_commit_without_mutating_repository() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Conflicted Scoped");

    // Create a genuine unmerged Git index conflict on a tracked file.
    let initial_branch = usd_git::Repository::open(&project_root)
        .unwrap()
        .current_branch()
        .unwrap()
        .expect("committed project has active branch");
    let conflict_file = project_root.join("conflict.txt");
    fs::write(&conflict_file, b"base\n").unwrap();
    run_git(&project_root, &["add", "conflict.txt"]);
    run_git(&project_root, &["commit", "-m", "add conflict base"]);
    run_git(&project_root, &["branch", "side"]);
    fs::write(&conflict_file, b"main version\n").unwrap();
    run_git(&project_root, &["add", "conflict.txt"]);
    run_git(&project_root, &["commit", "-m", "main edit"]);
    run_git(&project_root, &["checkout", "side"]);
    fs::write(&conflict_file, b"side version\n").unwrap();
    run_git(&project_root, &["add", "conflict.txt"]);
    run_git(&project_root, &["commit", "-m", "side edit"]);
    let merge_output = std::process::Command::new("git")
        .current_dir(&project_root)
        .args(["merge", &initial_branch])
        .output()
        .unwrap();
    assert!(
        !merge_output.status.success(),
        "merge should produce conflict"
    );

    let repo = usd_git::Repository::open(&project_root).unwrap();
    let head_before = repo.head().unwrap().unwrap();
    let index_before = repo.index_snapshot().unwrap();
    assert!(index_before.has_conflicts());

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(!preview.can_publish);
    assert!(preview.blocked_reason.is_some());
    assert!(preview.conflicts.iter().any(|conflict| {
        conflict.relative_path == "conflict.txt" && !conflict.requires_explicit_expansion
    }));

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: Vec::new(),
            accepted_expansion_reasons: Vec::new(),
            approval_binding: preview.approval_binding.clone(),
            message: "Blocked by conflict".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::ConflictedIndex,
            ..
        }
    ));
    assert_eq!(repo.head().unwrap().unwrap(), head_before);
    assert_eq!(
        repo.index_snapshot().unwrap().fingerprint,
        index_before.fingerprint
    );

    // Legacy commit must also reject conflicted indices.
    let legacy = service.commit(ProjectCommitRequest {
        project_id,
        target: ProjectCommitTarget::Scene(scene_a),
        message: "Legacy blocked by conflict".to_owned(),
    });
    assert!(matches!(
        legacy,
        Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ConflictedIndex
        })
    ));
}

#[test]
fn invalid_usd_composition_in_staging_blocks_commit_and_leaves_head_and_index_untouched() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Invalid USD Scoped");

    let path_a_abs = crate::project::scene::authoring::scene_path(&project_root, scene_a);
    fs::write(
        &path_a_abs,
        b"#usda 1.0\ndef Xform \"Broken\" { invalid syntax !!!\n",
    )
    .unwrap();

    let repo = usd_git::Repository::open(&project_root).unwrap();
    let head_before = repo.head().unwrap().unwrap();
    let index_before = repo.index_snapshot().unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Attempt invalid USD commit".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
            ..
        }
    ));
    assert_eq!(repo.head().unwrap().unwrap(), head_before);
    assert_eq!(
        repo.index_snapshot().unwrap().fingerprint,
        index_before.fingerprint
    );
}

#[test]
fn blank_message_and_nothing_to_commit_return_blocked_without_mutating_repository() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Empty And Blank Scoped");

    let repo = usd_git::Repository::open(&project_root).unwrap();
    let head_before = repo.head().unwrap().unwrap();
    let index_before = repo.index_snapshot().unwrap();

    let clean_preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(!clean_preview.can_publish);

    let blank_outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: clean_preview.selected_nodes.clone(),
            approved_paths: Vec::new(),
            accepted_expansion_reasons: Vec::new(),
            approval_binding: clean_preview.approval_binding.clone(),
            message: "   ".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        blank_outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::CommitMessageInvalid,
            ..
        }
    ));

    let empty_outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: clean_preview.selected_nodes.clone(),
            approved_paths: Vec::new(),
            accepted_expansion_reasons: Vec::new(),
            approval_binding: clean_preview.approval_binding.clone(),
            message: "Nothing changed".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        empty_outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::NothingToCommit,
            ..
        }
    ));
    assert_eq!(repo.head().unwrap().unwrap(), head_before);
    assert_eq!(
        repo.index_snapshot().unwrap().fingerprint,
        index_before.fingerprint
    );
}

#[test]
fn concurrent_file_index_head_and_live_revision_changes_trigger_stale_approval() {
    let (_dir, registry_path, project_root, _service, project_id, _root_id, scene_a, scene_b) =
        setup_two_scene_project("Stale Approval Scoped");

    let (live_a_bytes, opened_digest) =
        build_live_scene_bytes(&project_root, scene_a, "StaleLiveA");
    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(1),
        has_unsaved_edits: true,
        opened_root_digest: Some(opened_digest),
        root_layer: live_a_bytes,
    })));
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority.clone());
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    // 1. Live revision change after preview.
    let preview_live = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    authority.bump_revision(2);
    let stale_live = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview_live.selected_nodes.clone(),
            approved_paths: preview_live
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview_live.expansion_reasons.clone(),
            approval_binding: preview_live.approval_binding.clone(),
            message: "Stale live revision".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        stale_live,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));

    // 2. File content change after preview.
    add_scene_marker(&project_root, scene_b, "InitialEditB");
    let preview_file = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_b }],
        ))
        .unwrap();
    add_scene_marker(&project_root, scene_b, "SecondEditB");
    let stale_file = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview_file.selected_nodes.clone(),
            approved_paths: preview_file
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview_file.expansion_reasons.clone(),
            approval_binding: preview_file.approval_binding.clone(),
            message: "Stale file hash".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        stale_file,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));

    // 3. Index fingerprint change after preview.
    let preview_index = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_b }],
        ))
        .unwrap();
    fs::write(project_root.join("extra_staged.txt"), b"staged").unwrap();
    run_git(&project_root, &["add", "extra_staged.txt"]);
    let stale_index = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview_index.selected_nodes.clone(),
            approved_paths: preview_index
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview_index.expansion_reasons.clone(),
            approval_binding: preview_index.approval_binding.clone(),
            message: "Stale index fingerprint".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        stale_index,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));

    // 4. HEAD moved after preview.
    let preview_head = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_b }],
        ))
        .unwrap();
    run_git(
        &project_root,
        &["commit", "-m", "External commit moves HEAD"],
    );
    let stale_head = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview_head.selected_nodes.clone(),
            approved_paths: preview_head
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview_head.expansion_reasons.clone(),
            approval_binding: preview_head.approval_binding.clone(),
            message: "Stale HEAD".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        stale_head,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
}

#[test]
fn auto_save_propagating_to_unapproved_ancestor_timeline_blocks_without_rolling_back() {
    let (_dir, registry_path, project_root, _service, project_id, root_scene_id, scene_a, _) =
        setup_two_scene_project("Timeline AutoSave Expansion");

    let path_a_abs = crate::project::scene::authoring::scene_path(&project_root, scene_a);
    let path_a_rel = rel_scene_path(&project_root, scene_a);
    let root_rel = rel_scene_path(&project_root, root_scene_id);
    let original_a = fs::read(&path_a_abs).unwrap();
    let opened_digest = *blake3::hash(&original_a).as_bytes();

    // Author a new playback time range on Scene A in memory so saving Scene A
    // propagates a generated timeline update to the clean Root ancestor scene.
    let stage = Stage::open(path_a_abs.to_string_lossy().as_ref()).unwrap();
    stage.set_start_time_code(0.0).unwrap();
    stage.set_end_time_code(240.0).unwrap();
    stage.set_time_codes_per_second(24.0).unwrap();
    let live_a_bytes = stage.root_layer().export_to_string().unwrap().into_bytes();

    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(5),
        has_unsaved_edits: true,
        opened_root_digest: Some(opened_digest),
        root_layer: live_a_bytes,
    })));
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority.clone());
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    let head_before = usd_git::Repository::open(&project_root)
        .unwrap()
        .head()
        .unwrap()
        .unwrap();
    let cache = crate::cache::SceneCacheStore::new(&project_root);
    let scene_a_gen_before = cache
        .load_descriptor(scene_a)
        .unwrap()
        .map_or(0, |descriptor| descriptor.generation);
    let root_gen_before = cache
        .load_descriptor(root_scene_id)
        .unwrap()
        .map_or(0, |descriptor| descriptor.generation);

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert_eq!(preview.files.len(), 1);
    assert_eq!(preview.files[0].relative_path, path_a_rel);

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: vec![path_a_rel.clone()],
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Attempt commit when auto-save expands to ancestor".to_owned(),
        })
        .unwrap();

    let ScopedCommitOutcome::Blocked {
        code, saved_paths, ..
    } = outcome
    else {
        panic!("expected Blocked outcome, got {outcome:?}");
    };
    assert_eq!(code, ProjectWriteErrorCode::UnapprovedScopeExpansion);
    assert!(saved_paths.contains(&path_a_rel));
    assert!(saved_paths.contains(&root_rel));
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap(),
        head_before,
        "HEAD must not advance when auto-save touches unapproved ancestor"
    );
    assert!(
        fs::read_to_string(&path_a_abs)
            .unwrap()
            .contains("endTimeCode = 240"),
        "saved edits on disk must not be rolled back"
    );
    assert_eq!(
        authority.abort_calls.load(Ordering::SeqCst),
        1,
        "runtime lease must be aborted on blocked return"
    );
    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache invalidation enqueued after partial auto-save should settle"
    );
    let scene_a_gen_after_block = cache
        .load_descriptor(scene_a)
        .unwrap()
        .expect("scene A cache descriptor should exist after auto-save invalidation")
        .generation;
    let root_gen_after_block = cache
        .load_descriptor(root_scene_id)
        .unwrap()
        .expect("root cache descriptor should exist after auto-save invalidation")
        .generation;
    assert!(
        scene_a_gen_after_block > scene_a_gen_before,
        "auto-saved scene A cache generation must advance even when commit returns Blocked"
    );
    assert!(
        root_gen_after_block > root_gen_before,
        "auto-saved ancestor root cache generation must advance even when commit returns Blocked"
    );

    // Refresh preview, approve the expanded ancestor scope, and retry commit.
    let refreshed_preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(refreshed_preview.can_publish);
    assert!(
        refreshed_preview
            .files
            .iter()
            .any(|file| file.relative_path == path_a_rel)
    );
    assert!(
        refreshed_preview
            .files
            .iter()
            .any(|file| file.relative_path == root_rel)
    );
    let retry_outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: refreshed_preview.selected_nodes.clone(),
            approved_paths: refreshed_preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: refreshed_preview.expansion_reasons.clone(),
            approval_binding: refreshed_preview.approval_binding.clone(),
            message: "Approved retry after ancestor timeline expansion".to_owned(),
        })
        .unwrap();
    let ScopedCommitOutcome::Completed {
        changed_paths,
        revision,
        ..
    } = retry_outcome
    else {
        panic!("expected Completed outcome on approved retry, got {retry_outcome:?}");
    };
    assert!(changed_paths.contains(&path_a_rel));
    assert!(changed_paths.contains(&root_rel));
    assert_ne!(revision.id, head_before.id().as_str());
}

#[test]
fn post_commit_index_lock_failure_returns_truthful_committed_incomplete() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Index Lock Recovery");

    add_scene_marker(&project_root, scene_a, "IndexLockEdit");
    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);

    // Hold .git/index.lock so ref publication succeeds while selective index
    // reconciliation fails post-commit.
    let index_lock = project_root.join(".git/index.lock");
    fs::write(&index_lock, b"locked").unwrap();

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Commit with locked index".to_owned(),
        })
        .unwrap();

    let _ = fs::remove_file(&index_lock);
    let ScopedCommitOutcome::CommittedIncomplete {
        revision,
        recovery_reason,
        ..
    } = outcome
    else {
        panic!("expected CommittedIncomplete, got {outcome:?}");
    };
    assert!(!recovery_reason.is_empty());
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        revision.id
    );
}

#[test]
fn post_commit_live_finish_failure_returns_truthful_committed_incomplete() {
    let (_dir, registry_path, project_root, _service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Live Finish Recovery");

    let (live_a_bytes, opened_digest) =
        build_live_scene_bytes(&project_root, scene_a, "LiveFinishFail");
    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(9),
        has_unsaved_edits: true,
        opened_root_digest: Some(opened_digest),
        root_layer: live_a_bytes,
    })));
    authority.set_fail_finish(true);
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority.clone());
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Commit when finish_commit fails".to_owned(),
        })
        .unwrap();

    let ScopedCommitOutcome::CommittedIncomplete {
        revision,
        auto_saved_paths,
        recovery_reason,
        ..
    } = outcome
    else {
        panic!("expected CommittedIncomplete, got {outcome:?}");
    };
    assert!(!recovery_reason.is_empty());
    assert_eq!(
        auto_saved_paths,
        vec![rel_scene_path(&project_root, scene_a)]
    );
    assert_eq!(
        usd_git::Repository::open(&project_root)
            .unwrap()
            .head()
            .unwrap()
            .unwrap()
            .id()
            .as_str(),
        revision.id
    );
}

#[test]
fn edit_save_then_live_edit_scoped_commit_succeeds_with_latest_live_bytes() {
    let (_dir, registry_path, project_root, _service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Edit Save Live Edit");

    let path_a_rel = rel_scene_path(&project_root, scene_a);
    let path_a_abs = project_root.join(&path_a_rel);

    // First save an edit to disk so disk != HEAD.
    add_scene_marker(&project_root, scene_a, "SavedDiskEditV1");
    let (live_v2_bytes, saved_v1_digest) =
        build_live_scene_bytes(&project_root, scene_a, "UnsavedLiveEditV2");

    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(4),
        has_unsaved_edits: true,
        opened_root_digest: Some(saved_v1_digest),
        root_layer: live_v2_bytes,
    })));
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority.clone());
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    assert_eq!(preview.files.len(), 1);
    assert!(preview.files[0].requires_auto_save);

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Auto-save live edit after prior save".to_owned(),
        })
        .unwrap();

    let ScopedCommitOutcome::Completed {
        revision,
        changed_paths,
        auto_saved_paths,
        ..
    } = outcome
    else {
        panic!("expected Completed outcome after prior disk save, got {outcome:?}");
    };
    assert_eq!(changed_paths, vec![path_a_rel.clone()]);
    assert_eq!(auto_saved_paths, vec![path_a_rel.clone()]);

    let disk_text = fs::read_to_string(&path_a_abs).unwrap();
    assert!(disk_text.contains("SavedDiskEditV1"));
    assert!(disk_text.contains("UnsavedLiveEditV2"));

    let materialized = tempdir().unwrap();
    usd_git::Repository::open(&project_root)
        .unwrap()
        .materialize_revision(&usd_git::RevisionId::new(revision.id), materialized.path())
        .unwrap();
    let head_text = fs::read_to_string(materialized.path().join(&path_a_rel)).unwrap();
    assert!(head_text.contains("SavedDiskEditV1"));
    assert!(head_text.contains("UnsavedLiveEditV2"));
}

#[test]
fn staged_then_reverted_in_scope_file_is_not_classified_modified_and_remains_preserved() {
    let (_dir, _registry_path, project_root, service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Staged Then Reverted");

    let path_a_rel = rel_scene_path(&project_root, scene_a);
    let path_a_abs = project_root.join(&path_a_rel);
    let head_bytes = fs::read(&path_a_abs).unwrap();

    // Stage V2 in index, then restore worktree bytes back to HEAD (V1).
    add_scene_marker(&project_root, scene_a, "StagedOnlyMarker");
    run_git(&project_root, &["add", &path_a_rel]);
    fs::write(&path_a_abs, &head_bytes).unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(
        preview.files.is_empty(),
        "staged-then-reverted file matching HEAD must not be classified Modified: {:?}",
        preview.files
    );
    assert!(!preview.can_publish);
    assert!(
        preview.unselected_preserved_count >= 1,
        "staged-then-reverted index entry must remain counted as preserved"
    );
}

#[test]
fn syntactically_valid_usda_with_missing_sublayer_blocks_with_composition_validation_failed() {
    let (_dir, _registry_path, project_root, mut service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("Missing Sublayer Composition");

    let path_a_abs = crate::project::scene::authoring::scene_path(&project_root, scene_a);
    fs::write(
        &path_a_abs,
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    subLayers = [\n        @./missing_unapproved_layer.usda@\n    ]\n)\n\ndef Xform \"SceneRoot\" (\n    customData = {{\n        string \"usdhub:sceneId\" = \"{scene_a}\"\n        int \"usdhub:schemaVersion\" = 2\n    }}\n)\n{{\n}}\n"
        ),
    )
    .unwrap();

    let repo = usd_git::Repository::open(&project_root).unwrap();
    let head_before = repo.head().unwrap().unwrap();
    let index_before = repo.index_snapshot().unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);

    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Attempt commit with missing sublayer".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        outcome,
        ScopedCommitOutcome::Blocked {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
            ..
        }
    ));
    assert_eq!(repo.head().unwrap().unwrap(), head_before);
    assert_eq!(
        repo.index_snapshot().unwrap().fingerprint,
        index_before.fingerprint
    );
}

#[test]
fn unborn_head_full_project_selection_includes_unborn_initial_tree_expansion_reason() {
    let directory = tempdir().unwrap();
    let parent = directory.path().join("projects");
    fs::create_dir(&parent).unwrap();
    let service = ProjectApplicationService::open(directory.path().join("workspace.json")).unwrap();
    let mut service = service;
    let project = service
        .create_project(&parent, "Unborn Full Project")
        .unwrap();

    let preview = service
        .preview_commit_scope(preview_request(
            project.id,
            vec![CommitScopeNodeSelection::Project {
                project_id: project.id,
            }],
        ))
        .unwrap();
    assert!(preview.can_publish);
    assert!(
        preview
            .expansion_reasons
            .contains(&CommitScopeExpansionReason::UnbornInitialTree),
        "unborn HEAD full-Project preview must require explicit UnbornInitialTree approval"
    );
}

#[test]
fn external_modification_between_activation_and_preview_blocks_scoped_commit_as_concurrent_change()
{
    let (_dir, registry_path, project_root, _service, project_id, _root_id, scene_a, _) =
        setup_two_scene_project("External Edit Before Preview");

    let path_a_rel = rel_scene_path(&project_root, scene_a);
    let path_a_abs = project_root.join(&path_a_rel);

    // Live session opens scene_a and authors an unsaved edit, capturing the
    // activation canonical digest BEFORE any external edit occurs.
    let (live_a_bytes, activation_digest) =
        build_live_scene_bytes(&project_root, scene_a, "UnsavedViewportEdit");

    // An external tool modifies scene_a on disk BEFORE commit preview runs.
    add_scene_marker(&project_root, scene_a, "ExternalDiskEditBeforePreview");
    let external_disk_bytes = fs::read(&path_a_abs).unwrap();
    assert_ne!(
        *blake3::hash(&external_disk_bytes).as_bytes(),
        activation_digest
    );

    let authority = Arc::new(ConfigurableRuntimeAuthority::new(Some(LiveSessionState {
        scene_id: scene_a,
        live_revision: LiveRevision(3),
        has_unsaved_edits: true,
        opened_root_digest: Some(activation_digest),
        root_layer: live_a_bytes,
    })));
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority);
    let mut service =
        ProjectApplicationService::open_with_publication_coordinator(&registry_path, coordinator)
            .unwrap();
    let repo = usd_git::Repository::open(&project_root).unwrap();
    let head_before = repo.head().unwrap().unwrap();

    // Preview runs AFTER the external disk edit, so approval_binding.file_hashes
    // reflects the externally modified disk bytes.
    let preview = service
        .preview_commit_scope(preview_request(
            project_id,
            vec![CommitScopeNodeSelection::Scene { scene_id: scene_a }],
        ))
        .unwrap();
    assert!(preview.can_publish);

    // Commit execution must still detect that disk drifted from the live
    // session's canonical baseline (`opened_root_digest`) and block with
    // ConcurrentChange without overwriting external bytes or publishing a commit.
    let outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: preview.selected_nodes.clone(),
            approved_paths: preview
                .files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect(),
            accepted_expansion_reasons: preview.expansion_reasons.clone(),
            approval_binding: preview.approval_binding.clone(),
            message: "Attempt commit over externally modified scene".to_owned(),
        })
        .unwrap();

    let ScopedCommitOutcome::Blocked {
        code, saved_paths, ..
    } = outcome
    else {
        panic!("expected Blocked(ConcurrentChange), got {outcome:?}");
    };
    assert_eq!(code, ProjectWriteErrorCode::ConcurrentChange);
    assert!(
        saved_paths.is_empty(),
        "blocked commit must not auto-save over externally modified canonical file"
    );
    assert_eq!(
        fs::read(&path_a_abs).unwrap(),
        external_disk_bytes,
        "external disk bytes must remain intact"
    );
    assert_eq!(
        repo.head().unwrap().unwrap(),
        head_before,
        "blocked commit must not advance Git HEAD"
    );
}
