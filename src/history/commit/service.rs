//! Git-authoritative Project and Scene commit transactions.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use project_protocol::{
    ProjectCommitRequest, ProjectCommitResponse, ProjectCommitTarget, ProjectReadError,
    ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::{CommitRequest, GitRepository, Repository, ScopedCommitRequest};
use usd_project::{ProjectManifestV1, ProjectRoot, SceneId};

use super::runtime::{RuntimeLeaseGuard, overlay_runtime_snapshot, persist_semantic_snapshot};
use super::scope_paths::{
    MANIFEST_RELATIVE_PATH, is_excluded, project_manifest_for_scope, to_slash_path,
};
use super::worktree::LiveWorktreePublication;
use crate::cache::ProjectCacheTarget;
use crate::project::service::{
    ProjectApplicationService, inspection, project_tree, repository_summary,
};

pub(crate) fn commit(
    service: &mut ProjectApplicationService,
    request: ProjectCommitRequest,
) -> Result<ProjectCommitResponse, ProjectWriteError> {
    let project_id = request.project_id;
    let (entry, manifest) = service
        .validated_project(project_id)
        .map_err(project_error)?;
    let project_root = entry.repository_locator().to_owned();
    validate_target(&manifest, &request.target)?;
    if request.message.trim().is_empty() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::CommitMessageInvalid,
        });
    }

    let publisher = service.publication_coordinator.publisher(project_id);
    let _guard = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;
    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let runtime_snapshot =
        runtime_authority.begin_commit(&project_root, project_id, &request.target)?;
    let mut runtime_lease = RuntimeLeaseGuard::new(
        runtime_authority.clone(),
        project_root.clone(),
        project_id,
        runtime_snapshot.as_ref(),
    );
    let mut repository = Repository::open(&project_root).map_err(|_| repository_error())?;
    let index_snapshot = repository
        .index_snapshot()
        .map_err(|_| repository_error())?;
    if index_snapshot.has_conflicts() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ConflictedIndex,
        });
    }
    if !repository
        .working_tree_status()
        .map_err(|_| repository_error())?
        .dirty
        && runtime_snapshot.is_none()
    {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::NothingToCommit,
        });
    }

    let current_branch = repository
        .current_branch()
        .map_err(|_| repository_error())?;
    let previous_revision = repository.head().map_err(|_| repository_error())?;
    let staging = tempfile::tempdir().map_err(|_| commit_error())?;
    if let Some(head) = previous_revision.as_ref() {
        repository
            .materialize_revision(head.id(), staging.path())
            .map_err(|_| commit_error())?;
    }
    let live_publication = runtime_snapshot
        .as_ref()
        .map(|snapshot| {
            LiveWorktreePublication::prepare(
                &project_root,
                staging.path(),
                &manifest,
                snapshot.scene_id,
                &snapshot.root_layer,
                snapshot.opened_root_digest,
            )
        })
        .transpose()?;
    if previous_revision.is_none() {
        // A newly created Project has no Git baseline yet. Seed the first
        // scoped commit from the complete canonical tree so its manifest and
        // protected root are available before applying the closure overlay.
        synchronize_tree(&project_root, staging.path(), Path::new(""))?;
    }
    let mut scoped_committed_paths = BTreeSet::new();
    match request.target {
        ProjectCommitTarget::Project => {
            synchronize_tree(&project_root, staging.path(), Path::new(""))?;
        }
        ProjectCommitTarget::Scene(scene_id) => {
            synchronize_scene_scope(
                &project_root,
                staging.path(),
                &manifest,
                scene_id,
                &mut scoped_committed_paths,
            )?;
            if previous_revision.is_none() {
                collect_staged_files(staging.path(), Path::new(""), &mut scoped_committed_paths)?;
            }
        }
    }
    if let Some(snapshot) = runtime_snapshot.as_ref() {
        runtime_authority.validate_commit(
            &project_root,
            project_id,
            &snapshot.lease_id,
            snapshot.live_revision,
        )?;
        overlay_runtime_snapshot(
            &project_root,
            staging.path(),
            &manifest,
            &request.target,
            snapshot,
        )?;
        if let Some(scene) = manifest.scene(snapshot.scene_id) {
            let scene_path = crate::project::scene::authoring::scene_path_for_entry(
                &project_root,
                scene,
                manifest.raw().root == ProjectRoot::Scene(snapshot.scene_id),
            );
            if let Ok(rel) = scene_path.strip_prefix(&project_root) {
                scoped_committed_paths.insert(PathBuf::from(to_slash_path(rel)));
            }
        }
    }
    if let Some(publication) = &live_publication {
        publication.verify_original()?;
    }
    let revision = match request.target {
        ProjectCommitTarget::Project => repository
            .create_commit(CommitRequest::new(request.message.trim(), staging.path()))
            .map_err(|error| map_git_commit_error(service, &project_root, error))?,
        ProjectCommitTarget::Scene(_) => repository
            .create_scoped_commit(ScopedCommitRequest {
                message: request.message.trim().to_owned(),
                source_directory: staging.path().to_path_buf(),
                committed_paths: scoped_committed_paths,
                expected_head: previous_revision.as_ref().map(|head| head.id().clone()),
                expected_branch: current_branch,
                expected_index_fingerprint: index_snapshot.fingerprint,
            })
            .map(|result| result.revision)
            .map_err(|error| map_git_commit_error(service, &project_root, error))?,
    };
    let changed_paths = match previous_revision
        .as_ref()
        .map(|previous| repository.changed_paths_between(previous.id(), &revision))
        .transpose()
    {
        Ok(changed_paths) => changed_paths,
        Err(error) => {
            if crate::cache::warming::enqueue_project_targets_fail_closed(
                &service.cache_warm,
                &project_root,
            ) {
                log::warn!(
                    "Project commit changed-path classification failed after commit publication; conservatively established all Scene cache generation boundaries: {error}"
                );
            } else {
                log::error!(
                    "Project commit changed-path classification failed after commit publication and conservative Scene cache invalidation could not be established: {error}"
                );
            }
            return Err(if runtime_snapshot.is_some() {
                live_commit_incomplete(&revision)
            } else {
                repository_error()
            });
        }
    };
    let mut live_completion_error = None;
    let mut persisted_live_edits = false;
    if let Some((snapshot, publication)) = runtime_snapshot.as_ref().zip(live_publication.as_ref())
    {
        if let Err(error) = persist_semantic_snapshot(
            &project_root,
            staging.path(),
            snapshot.scene_id,
            &revision.to_string(),
        ) {
            log::warn!("committed LiveStage semantic persistence was deferred: {error:#}");
        }
        let completion = (|| {
            if repository
                .head()
                .map_err(|_| repository_error())?
                .as_ref()
                .map(|head| head.id())
                != Some(&revision)
            {
                return Err(repository_error());
            }
            runtime_authority.validate_commit(
                &project_root,
                project_id,
                &snapshot.lease_id,
                snapshot.live_revision,
            )?;
            let wrote = publication.publish(&snapshot.root_layer)?;
            if wrote {
                persisted_live_edits = true;
            }
            runtime_authority.finish_commit(
                &project_root,
                project_id,
                &snapshot.lease_id,
                &revision.to_string(),
                snapshot.live_revision,
            )
        })();
        match completion {
            Ok(()) => runtime_lease.clear(),
            Err(error) => {
                log::warn!(
                    "LiveStage commit {revision} was published but live completion failed: {error}"
                );
                live_completion_error = Some(live_commit_incomplete(&revision));
            }
        }
    }
    if let Some(error) = live_completion_error {
        if !crate::cache::warming::enqueue_project_targets_fail_closed(
            &service.cache_warm,
            &project_root,
        ) {
            log::error!(
                "Failed to establish a safe Scene cache boundary for live commit {revision}"
            );
        }
        return Err(error);
    }
    let committed_manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(&project_root)
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            })?;
    let (_nodes, counts) =
        project_tree(&project_root, &committed_manifest).map_err(|_| commit_error())?;
    let repository_summary =
        repository_summary(project_id, &project_root).map_err(|_| repository_error())?;
    let mut project = inspection::project_summary(committed_manifest.raw(), &project_root)
        .map_err(|_| commit_error())?;
    project.counts = counts;
    project.repository = repository_summary.clone();
    let cache_invalidation = match (&request.target, changed_paths.as_deref()) {
        (ProjectCommitTarget::Project, None) => service
            .cache_warm
            .enqueue_project_targets_for_mutation(&project_root),
        _ => {
            let initial_targets = match &request.target {
                ProjectCommitTarget::Project => {
                    let paths = changed_paths.as_deref().unwrap_or(&[]);
                    let mut targets = vec![ProjectCacheTarget::ProjectRoot];
                    targets.extend(crate::cache::warming::cache_targets_for_changed_paths(
                        &project_root,
                        &committed_manifest,
                        paths,
                    ));
                    targets
                }
                ProjectCommitTarget::Scene(scene_id) => vec![
                    ProjectCacheTarget::Scene {
                        id: scene_id.to_string(),
                    },
                    ProjectCacheTarget::ProjectRoot,
                ],
            };
            let targets =
                crate::cache::warming::expand_affected_targets(&project_root, initial_targets);
            if !persisted_live_edits && changed_paths.is_some() {
                service
                    .cache_warm
                    .enqueue_targets_for_mutation_if_uncovered(&project_root, targets)
            } else {
                service
                    .cache_warm
                    .enqueue_targets_for_mutation(&project_root, targets)
            }
        }
    };
    if let Err(error) = cache_invalidation {
        log::error!(
            "Project commit cache invalidation could not establish a safe Scene boundary: {error:#}"
        );
        return Err(repository_error());
    }
    Ok(ProjectCommitResponse {
        project,
        repository: repository_summary,
        revision: usd_project::RevisionSummary {
            id: revision.to_string(),
        },
    })
}

fn live_commit_incomplete(revision: &usd_git::RevisionId) -> ProjectWriteError {
    ProjectWriteError::LiveCommitIncomplete {
        revision: usd_project::RevisionSummary {
            id: revision.to_string(),
        },
    }
}

fn validate_target(
    manifest: &usd_project::ValidatedProjectManifest,
    target: &ProjectCommitTarget,
) -> Result<(), ProjectWriteError> {
    match target {
        ProjectCommitTarget::Project => Ok(()),
        ProjectCommitTarget::Scene(scene_id) => manifest
            .scene(*scene_id)
            .is_some()
            .then_some(())
            .ok_or(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::SceneNotFound,
            }),
    }
}

fn map_git_commit_error(
    service: &ProjectApplicationService,
    project_root: &Path,
    error: usd_git::Error,
) -> ProjectWriteError {
    match error {
        usd_git::Error::NothingToCommit => ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::NothingToCommit,
        },
        usd_git::Error::ConflictedIndex(_) => ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ConflictedIndex,
        },
        usd_git::Error::ConcurrentChange(_) => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ConcurrentChange,
        },
        usd_git::Error::PostCommitIndexReconcileFailed { revision, detail } => {
            log::warn!(
                "Project commit {revision} was published, but Git index reconciliation failed: {detail}"
            );
            let _ = crate::cache::warming::enqueue_project_targets_fail_closed(
                &service.cache_warm,
                project_root,
            );
            live_commit_incomplete(&revision)
        }
        _ => commit_error(),
    }
}

fn synchronize_scene_scope(
    project_root: &Path,
    staging: &Path,
    manifest: &usd_project::ValidatedProjectManifest,
    root_scene: SceneId,
    committed_paths: &mut BTreeSet<PathBuf>,
) -> Result<(), ProjectWriteError> {
    let (scenes, models) = crate::project::assets::closure::scene_service::scene_commit_closure(
        project_root,
        manifest.raw(),
        root_scene,
    )
    .map_err(|_| commit_error())?;

    if synchronize_manifest_scope(staging, manifest, &scenes, &models)? {
        committed_paths.insert(PathBuf::from(MANIFEST_RELATIVE_PATH));
    }
    for scene_id in scenes {
        let scene_path = crate::project::scene::authoring::scene_path(project_root, scene_id);
        synchronize_absolute_path(project_root, staging, &scene_path, Some(committed_paths))?;
        let imports = crate::project::storage::ProjectStorageLayout::new(project_root)
            .readable_scene_import_dir(scene_id);
        synchronize_absolute_path(project_root, staging, &imports, Some(committed_paths))?;
    }
    for model_id in models {
        let wrapper = crate::project::models::wrapper::model_wrapper_path(project_root, model_id);
        let model_directory = wrapper.parent().ok_or_else(commit_error)?;
        synchronize_absolute_path(
            project_root,
            staging,
            model_directory,
            Some(committed_paths),
        )?;
        let imports = crate::project::storage::ProjectStorageLayout::new(project_root)
            .readable_model_import_dir(model_id);
        synchronize_absolute_path(project_root, staging, &imports, Some(committed_paths))?;
    }
    Ok(())
}

fn synchronize_absolute_path(
    source_root: &Path,
    destination_root: &Path,
    absolute: &Path,
    tracked_paths: Option<&mut BTreeSet<PathBuf>>,
) -> Result<(), ProjectWriteError> {
    let relative = absolute
        .strip_prefix(source_root)
        .map_err(|_| commit_error())?;
    synchronize_path(source_root, destination_root, relative, tracked_paths)
}

fn synchronize_manifest_scope(
    staging: &Path,
    manifest: &usd_project::ValidatedProjectManifest,
    scenes: &HashSet<SceneId>,
    models: &HashSet<usd_project::ModelId>,
) -> Result<bool, ProjectWriteError> {
    let manifest_path = staging.join(MANIFEST_RELATIVE_PATH);
    let bytes = fs::read(&manifest_path).map_err(|_| commit_error())?;
    let staged: ProjectManifestV1 = serde_json::from_slice(&bytes).map_err(|_| commit_error())?;
    let encoded = project_manifest_for_scope(&staged, manifest.raw(), scenes, models)?;
    if encoded == bytes {
        return Ok(false);
    }
    fs::write(&manifest_path, encoded).map_err(|_| commit_error())?;
    Ok(true)
}

fn synchronize_tree(
    source_root: &Path,
    destination_root: &Path,
    relative: &Path,
) -> Result<(), ProjectWriteError> {
    synchronize_path(source_root, destination_root, relative, None)
}

fn synchronize_path(
    source_root: &Path,
    destination_root: &Path,
    relative: &Path,
    mut tracked_paths: Option<&mut BTreeSet<PathBuf>>,
) -> Result<(), ProjectWriteError> {
    if is_excluded(relative) {
        return Ok(());
    }
    let source = source_root.join(relative);
    let destination = destination_root.join(relative);
    if !source.exists() {
        if destination.exists() {
            if let Some(tracked) = tracked_paths.as_deref_mut() {
                collect_staged_files(destination_root, relative, tracked)?;
            }
            remove_path(&destination)?;
        }
        return Ok(());
    }
    let metadata = fs::symlink_metadata(&source).map_err(|_| commit_error())?;
    if metadata.is_dir() {
        if destination.exists() && !destination.is_dir() {
            if let Some(tracked) = tracked_paths.as_deref_mut() {
                tracked.insert(PathBuf::from(to_slash_path(relative)));
            }
            remove_path(&destination)?;
        }
        fs::create_dir_all(&destination).map_err(|_| commit_error())?;
        for entry in fs::read_dir(&source).map_err(|_| commit_error())? {
            let entry = entry.map_err(|_| commit_error())?;
            let child = relative.join(entry.file_name());
            synchronize_path(
                source_root,
                destination_root,
                &child,
                tracked_paths.as_deref_mut(),
            )?;
        }
        for entry in fs::read_dir(&destination).map_err(|_| commit_error())? {
            let entry = entry.map_err(|_| commit_error())?;
            let child = relative.join(entry.file_name());
            if is_excluded(&child) || source_root.join(&child).exists() {
                continue;
            }
            if let Some(tracked) = tracked_paths.as_deref_mut() {
                collect_staged_files(destination_root, &child, tracked)?;
            }
            remove_path(&entry.path())?;
        }
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|_| commit_error())?;
        }
        if destination.exists() {
            remove_path(&destination)?;
        }
        fs::copy(source, destination).map_err(|_| commit_error())?;
        if let Some(tracked) = tracked_paths.as_deref_mut() {
            tracked.insert(PathBuf::from(to_slash_path(relative)));
        }
    } else {
        return Err(commit_error());
    }
    Ok(())
}

fn collect_staged_files(
    root: &Path,
    relative: &Path,
    out: &mut BTreeSet<PathBuf>,
) -> Result<(), ProjectWriteError> {
    if !relative.as_os_str().is_empty() && is_excluded(relative) {
        return Ok(());
    }
    let full = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let metadata = match fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(commit_error()),
    };
    if metadata.is_dir() {
        for entry in fs::read_dir(&full).map_err(|_| commit_error())? {
            let entry = entry.map_err(|_| commit_error())?;
            collect_staged_files(root, &relative.join(entry.file_name()), out)?;
        }
    } else if metadata.is_file() && !relative.as_os_str().is_empty() {
        out.insert(PathBuf::from(to_slash_path(relative)));
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<(), ProjectWriteError> {
    if path.is_dir() {
        fs::remove_dir_all(path).map_err(|_| commit_error())
    } else {
        fs::remove_file(path).map_err(|_| commit_error())
    }
}

fn project_error(error: ProjectReadError) -> ProjectWriteError {
    match error {
        ProjectReadError::NotFound { .. } => ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectNotFound,
        },
        _ => repository_error(),
    }
}

fn repository_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::RepositoryUnavailable,
    }
}

fn commit_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CommitFailed,
    }
}
