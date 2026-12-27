//! Node-scoped commit preview and transaction execution.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use project_protocol::{
    CommitScopePreview, CommitScopePreviewRequest, PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
    ProjectCommitTarget, ProjectReadError, ProjectWriteError, ProjectWriteErrorCode,
    ScopedCommitOutcome, ScopedCommitRequest,
};
use usd_git::{GitRepository, Repository, RevisionId};
use usd_project::{
    ProjectId, ProjectSummary, RepositorySummary, RevisionSummary, ValidatedProjectManifest,
};

use super::runtime::{RuntimeLeaseGuard, persist_semantic_snapshot};
use super::scope::resolve_commit_scope;
use super::scope_paths::{normalize_repo_relative_path, relative_slash_path, to_slash_path};
use super::staging::{
    StagingRequest, auto_save_live_scene_with_timelines, stage_approved_paths,
    validate_staged_candidate,
};
use super::worktree::{ScopedDiskPreimageError, verify_scoped_scene_disk_preimage};
use crate::cache::ProjectCacheTarget;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::service::{
    ProjectApplicationService, inspection, project_tree, repository_summary,
};
use crate::project::storage::ProjectStorageLayout;

pub(crate) fn preview_commit_scope(
    service: &ProjectApplicationService,
    request: CommitScopePreviewRequest,
) -> Result<CommitScopePreview, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    if request.selected_nodes.is_empty() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }

    let (entry, manifest) = service
        .validated_project(request.project_id)
        .map_err(project_error)?;
    let project_root = entry.repository_locator().to_owned();
    let repository = Repository::open(&project_root).map_err(|_| repository_error())?;
    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let live_summary = runtime_authority.inspect_live_state(&project_root, request.project_id)?;

    let resolved = resolve_commit_scope(
        &project_root,
        &manifest,
        &repository,
        &request.selected_nodes,
        live_summary,
    )?;
    Ok(resolved.preview)
}

pub(crate) fn commit_scoped(
    service: &mut ProjectApplicationService,
    request: ScopedCommitRequest,
) -> Result<ScopedCommitOutcome, ProjectWriteError> {
    // Phase 1: Validate protocol version, message, selection, and approved paths.
    validate_protocol_version(request.protocol_version)?;
    let trimmed_message = request.message.trim();
    if trimmed_message.is_empty() {
        return Ok(blocked(
            ProjectWriteErrorCode::CommitMessageInvalid,
            "Commit message must not be empty.",
            Vec::new(),
        ));
    }
    if request.selected_nodes.is_empty() {
        return Ok(blocked(
            ProjectWriteErrorCode::InvalidSelection,
            "At least one project node must be selected.",
            Vec::new(),
        ));
    }

    let mut approved_set = BTreeSet::new();
    for raw_path in &request.approved_paths {
        let Ok(normalized) = normalize_repo_relative_path(Path::new(raw_path)) else {
            return Ok(blocked(
                ProjectWriteErrorCode::ScopeBlocked,
                format!("Approved path is invalid or excluded: {raw_path}"),
                Vec::new(),
            ));
        };
        approved_set.insert(normalized);
    }

    let project_id = request.project_id;
    let (entry, manifest) = service
        .validated_project(project_id)
        .map_err(project_error)?;
    let project_root = entry.repository_locator().to_owned();

    // Phase 2: Acquire locks in verified order (publisher -> runtime lease).
    let publisher = service.publication_coordinator.publisher(project_id);
    let _guard = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;
    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let mut repository = Repository::open(&project_root).map_err(|_| repository_error())?;

    // Phase 3: Revalidate live preview snapshot under lock.
    let live_summary = runtime_authority.inspect_live_state(&project_root, project_id)?;
    let resolved = resolve_commit_scope(
        &project_root,
        &manifest,
        &repository,
        &request.selected_nodes,
        live_summary,
    )?;

    if resolved.has_conflicted_index {
        return Ok(blocked(
            ProjectWriteErrorCode::ConflictedIndex,
            resolved.preview.blocked_reason.unwrap_or_else(|| {
                "Repository index contains unresolved merge conflicts.".to_owned()
            }),
            Vec::new(),
        ));
    }
    if resolved.preview.approval_binding != request.approval_binding {
        return Ok(blocked(
            ProjectWriteErrorCode::StaleApproval,
            "Repository or live scene state changed after preview; refresh preview before committing.",
            Vec::new(),
        ));
    }
    if resolved.preview.files.is_empty() && resolved.preview.unsaved_live_scopes.is_empty() {
        return Ok(blocked(
            ProjectWriteErrorCode::NothingToCommit,
            "No uncommitted changes in the selected scope.",
            Vec::new(),
        ));
    }
    if !resolved.preview.can_publish
        || resolved
            .preview
            .conflicts
            .iter()
            .any(|conflict| !conflict.requires_explicit_expansion)
    {
        return Ok(blocked(
            ProjectWriteErrorCode::ScopeBlocked,
            resolved
                .preview
                .blocked_reason
                .unwrap_or_else(|| "Selected scope is blocked from publication.".to_owned()),
            Vec::new(),
        ));
    }
    let missing_reason = resolved
        .preview
        .expansion_reasons
        .iter()
        .any(|reason| !request.accepted_expansion_reasons.contains(reason));
    let missing_file = resolved
        .preview
        .files
        .iter()
        .any(|file| !approved_set.contains(&file.relative_path));
    if missing_reason || missing_file {
        return Ok(blocked(
            ProjectWriteErrorCode::UnapprovedScopeExpansion,
            "Required scope expansion or expanded files were not explicitly approved.",
            Vec::new(),
        ));
    }

    let runtime_snapshot = if let Some(live_summary) = resolved.active_live_scene.as_ref() {
        match runtime_authority.begin_commit(
            &project_root,
            project_id,
            &ProjectCommitTarget::Scene(live_summary.scene_id),
        ) {
            Ok(snapshot) => snapshot,
            Err(ProjectWriteError::Failed { code }) | Err(ProjectWriteError::Invalid { code }) => {
                return Ok(blocked(
                    code,
                    format!("Failed to acquire live authoring lease ({code:?})."),
                    Vec::new(),
                ));
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let mut runtime_lease = RuntimeLeaseGuard::new(
        runtime_authority.clone(),
        project_root.clone(),
        project_id,
        runtime_snapshot.as_ref(),
    );

    if let Some(live_summary) = resolved.active_live_scene.as_ref() {
        let Some(snapshot) = runtime_snapshot.as_ref() else {
            return Ok(blocked(
                ProjectWriteErrorCode::StaleApproval,
                "Live authoring session closed after preview; refresh preview before committing.",
                Vec::new(),
            ));
        };
        let snapshot_digest = *blake3::hash(&snapshot.root_layer).as_bytes();
        if snapshot.scene_id != live_summary.scene_id
            || snapshot.live_revision != live_summary.live_revision
            || snapshot_digest != live_summary.root_layer_digest
        {
            return Ok(blocked(
                ProjectWriteErrorCode::StaleApproval,
                "Live authoring session changed while acquiring commit lease; refresh preview.",
                Vec::new(),
            ));
        }
    }

    // Materialize HEAD once into a private temporary directory for both
    // pre-save verification and isolated candidate staging.
    let staging = tempfile::tempdir().map_err(|_| commit_error())?;
    if let Some(head) = resolved.head_revision.as_ref() {
        repository
            .materialize_revision(head, staging.path())
            .map_err(|_| commit_error())?;
    }

    // Phase 4: Auto-save approved live scope before staging and commit.
    let mut auto_saved_paths = Vec::new();
    if let (Some(snapshot), Some(live_summary)) = (
        runtime_snapshot.as_ref(),
        resolved.active_live_scene.as_ref(),
    ) && live_summary.has_unsaved_edits
    {
        let expected_disk_hash = manifest
            .scene(snapshot.scene_id)
            .and_then(|scene| {
                let abs = ProjectStorageLayout::new(&project_root)
                    .readable_scene_path(manifest.raw(), scene);
                relative_slash_path(&project_root, &abs).ok()
            })
            .and_then(|rel| resolved.preview.approval_binding.file_hashes.get(&rel))
            .map(String::as_str);
        let expected_preimage_digest = match verify_scoped_scene_disk_preimage(
            &project_root,
            &manifest,
            snapshot.scene_id,
            expected_disk_hash,
            snapshot.opened_root_digest,
            &snapshot.root_layer,
        ) {
            Ok(digest) => digest,
            Err(ScopedDiskPreimageError::StaleApproval) => {
                return Ok(blocked(
                    ProjectWriteErrorCode::StaleApproval,
                    "Scene file on disk changed concurrently after preview; refresh preview before committing.",
                    auto_saved_paths,
                ));
            }
            Err(ScopedDiskPreimageError::ConcurrentChange) => {
                return Ok(blocked(
                    ProjectWriteErrorCode::ConcurrentChange,
                    "Scene file on disk was modified externally since the live session opened or last saved; reload the latest file before committing.",
                    auto_saved_paths,
                ));
            }
        };

        match auto_save_live_scene_with_timelines(
            &project_root,
            &manifest,
            snapshot,
            expected_preimage_digest,
        ) {
            Ok(saved) => {
                auto_saved_paths = saved;
            }
            Err(error)
                if error
                    .downcast_ref::<crate::project::scene::timeline::CanonicalPreimageConflict>()
                    .is_some() =>
            {
                return Ok(blocked(
                    ProjectWriteErrorCode::ConcurrentChange,
                    format!("Auto-save rejected due to concurrent canonical layer change: {error}"),
                    auto_saved_paths,
                ));
            }
            Err(error) => {
                return Ok(blocked(
                    ProjectWriteErrorCode::CommitFailed,
                    format!("Auto-save of approved live scene failed: {error}"),
                    auto_saved_paths,
                ));
            }
        }

        if !auto_saved_paths.is_empty() {
            let saved_pathbufs: Vec<PathBuf> = auto_saved_paths.iter().map(PathBuf::from).collect();
            if let Err(error) = enqueue_cache_invalidation_for_paths(
                service,
                &project_root,
                &manifest,
                &saved_pathbufs,
                true,
            ) {
                let _ = crate::cache::warming::enqueue_project_targets_fail_closed(
                    &service.cache_warm,
                    &project_root,
                );
                return Ok(blocked(
                    ProjectWriteErrorCode::CommitFailed,
                    format!("Auto-save persisted files, but cache invalidation failed: {error}"),
                    auto_saved_paths,
                ));
            }
        }

        if auto_saved_paths
            .iter()
            .any(|path| !approved_set.contains(path))
        {
            return Ok(blocked(
                ProjectWriteErrorCode::UnapprovedScopeExpansion,
                "Auto-save updated additional dependent layers outside the approved scope; refresh preview and approve the updated scope.",
                auto_saved_paths,
            ));
        }
    }

    // Phase 5: Isolated candidate staging and OpenUSD composition validation.
    let scoped_paths: BTreeSet<String> = resolved
        .preview
        .files
        .iter()
        .map(|entry| entry.relative_path.clone())
        .collect();
    if let Err(outcome) = stage_approved_paths(&StagingRequest {
        project_root: &project_root,
        staging_root: staging.path(),
        manifest: &manifest,
        scoped_paths: &scoped_paths,
        resolved_scenes: &resolved.resolved_scenes,
        resolved_models: &resolved.resolved_models,
        is_full_project_selection: resolved.is_full_project_selection,
        is_unborn_head: resolved.head_revision.is_none(),
        auto_saved_paths: &auto_saved_paths,
    }) {
        return Ok(outcome);
    }

    if let Err(error) = validate_staged_candidate(staging.path(), &scoped_paths) {
        return Ok(blocked(
            ProjectWriteErrorCode::CompositionValidationFailed,
            format!("Staged OpenUSD composition validation failed: {error}"),
            auto_saved_paths,
        ));
    }

    // Phase 6: Pure-gix CAS ref publish and selective index reconciliation.
    if let Some(snapshot) = runtime_snapshot.as_ref()
        && let Err(error) = runtime_authority.validate_commit(
            &project_root,
            project_id,
            &snapshot.lease_id,
            snapshot.live_revision,
        )
    {
        let code = match error {
            ProjectWriteError::Failed { code } | ProjectWriteError::Invalid { code } => code,
            ProjectWriteError::ConcurrentChange => ProjectWriteErrorCode::ConcurrentChange,
            _ => ProjectWriteErrorCode::CommitFailed,
        };
        return Ok(blocked(
            code,
            "Live authoring lease became invalid before commit publication.",
            auto_saved_paths,
        ));
    }

    let git_request = usd_git::ScopedCommitRequest {
        message: trimmed_message.to_owned(),
        source_directory: staging.path().to_path_buf(),
        committed_paths: scoped_paths.iter().map(PathBuf::from).collect(),
        expected_head: resolved.head_revision.clone(),
        expected_branch: resolved.current_branch.clone(),
        expected_index_fingerprint: resolved.index_fingerprint.clone(),
    };
    let git_result = match repository.create_scoped_commit(git_request) {
        Ok(result) => result,
        Err(usd_git::Error::NothingToCommit) => {
            return Ok(blocked(
                ProjectWriteErrorCode::NothingToCommit,
                "No uncommitted changes in the selected scope.",
                auto_saved_paths,
            ));
        }
        Err(usd_git::Error::ConflictedIndex(_)) => {
            return Ok(blocked(
                ProjectWriteErrorCode::ConflictedIndex,
                "Repository index contains unresolved merge conflicts.",
                auto_saved_paths,
            ));
        }
        Err(usd_git::Error::ConcurrentChange(detail)) => {
            return Ok(blocked(
                ProjectWriteErrorCode::StaleApproval,
                format!("Repository changed concurrently before commit publish: {detail}"),
                auto_saved_paths,
            ));
        }
        Err(usd_git::Error::ScopeViolation(paths)) => {
            return Ok(blocked(
                ProjectWriteErrorCode::ScopeBlocked,
                format!("Staged commit modified paths outside approved scope: {paths:?}"),
                auto_saved_paths,
            ));
        }
        Err(usd_git::Error::PostCommitIndexReconcileFailed { revision, detail }) => {
            let changed_paths = compute_post_commit_changed_paths(
                &repository,
                resolved.head_revision.as_ref(),
                &revision,
                &scoped_paths,
            );
            return Ok(fail_closed_committed_incomplete(
                service,
                project_id,
                &project_root,
                &revision,
                changed_paths,
                auto_saved_paths,
                format!("Commit published, but Git index reconciliation failed: {detail}"),
            ));
        }
        Err(error) => {
            return Ok(blocked(
                ProjectWriteErrorCode::CommitFailed,
                format!("Commit publication failed: {error}"),
                auto_saved_paths,
            ));
        }
    };

    // Phase 7: Post-commit live session and cache reconciliation.
    let revision = git_result.revision;
    let changed_paths: Vec<String> = git_result
        .changed_paths
        .iter()
        .map(|path| to_slash_path(path))
        .collect();

    if let Some(snapshot) = runtime_snapshot.as_ref() {
        if let Err(error) = persist_semantic_snapshot(
            &project_root,
            staging.path(),
            snapshot.scene_id,
            &revision.to_string(),
        ) {
            log::warn!("committed LiveStage semantic persistence was deferred: {error:#}");
        }
        let completion = (|| -> Result<(), String> {
            let current_head = repository
                .head()
                .map_err(|error| error.to_string())?
                .map(|head| head.id().clone());
            if current_head.as_ref() != Some(&revision) {
                return Err("HEAD no longer matches published revision".to_owned());
            }
            runtime_authority
                .validate_commit(
                    &project_root,
                    project_id,
                    &snapshot.lease_id,
                    snapshot.live_revision,
                )
                .map_err(|error| error.to_string())?;
            runtime_authority
                .finish_commit(
                    &project_root,
                    project_id,
                    &snapshot.lease_id,
                    &revision.to_string(),
                    snapshot.live_revision,
                )
                .map_err(|error| error.to_string())
        })();
        match completion {
            Ok(()) => runtime_lease.clear(),
            Err(detail) => {
                return Ok(fail_closed_committed_incomplete(
                    service,
                    project_id,
                    &project_root,
                    &revision,
                    changed_paths,
                    auto_saved_paths,
                    format!("Commit published, but live session completion failed: {detail}"),
                ));
            }
        }
    }

    let committed_manifest = match ManifestStore::read_validated(&project_root) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Ok(fail_closed_committed_incomplete(
                service,
                project_id,
                &project_root,
                &revision,
                changed_paths,
                auto_saved_paths,
                format!("Commit published, but manifest reload failed: {error}"),
            ));
        }
    };

    let auto_saved_set: BTreeSet<&str> = auto_saved_paths.iter().map(String::as_str).collect();
    let remaining_invalidation_paths: Vec<PathBuf> = git_result
        .changed_paths
        .into_iter()
        .filter(|path| !auto_saved_set.contains(to_slash_path(path).as_str()))
        .collect();
    let cache_invalidation =
        if !remaining_invalidation_paths.is_empty() || auto_saved_paths.is_empty() {
            enqueue_cache_invalidation_for_paths(
                service,
                &project_root,
                &committed_manifest,
                &remaining_invalidation_paths,
                resolved.head_revision.is_none(),
            )
        } else {
            Ok(true)
        };
    if let Err(error) = cache_invalidation {
        return Ok(fail_closed_committed_incomplete(
            service,
            project_id,
            &project_root,
            &revision,
            changed_paths,
            auto_saved_paths,
            format!("Commit published, but cache invalidation failed: {error}"),
        ));
    }

    let (project, repository_summary) =
        match build_post_commit_summaries(project_id, &project_root, &committed_manifest) {
            Ok(summaries) => summaries,
            Err(error) => {
                return Ok(fail_closed_committed_incomplete(
                    service,
                    project_id,
                    &project_root,
                    &revision,
                    changed_paths,
                    auto_saved_paths,
                    format!("Commit published, but post-commit summary projection failed: {error}"),
                ));
            }
        };
    let remaining_dirty = match repository.working_tree_status() {
        Ok(status) => status.dirty,
        Err(error) => {
            return Ok(fail_closed_committed_incomplete(
                service,
                project_id,
                &project_root,
                &revision,
                changed_paths,
                auto_saved_paths,
                format!("Commit published, but working tree status check failed: {error}"),
            ));
        }
    };

    Ok(ScopedCommitOutcome::Completed {
        project,
        repository: repository_summary,
        revision: RevisionSummary {
            id: revision.to_string(),
        },
        changed_paths,
        auto_saved_paths,
        remaining_dirty,
    })
}

fn enqueue_cache_invalidation_for_paths(
    service: &ProjectApplicationService,
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
    paths: &[PathBuf],
    force_mutation: bool,
) -> Result<bool> {
    let mut initial_targets = vec![ProjectCacheTarget::ProjectRoot];
    initial_targets.extend(crate::cache::warming::cache_targets_for_changed_paths(
        project_root,
        manifest,
        paths,
    ));
    let targets = crate::cache::warming::expand_affected_targets(project_root, initial_targets);
    if force_mutation {
        service
            .cache_warm
            .enqueue_targets_for_mutation(project_root, targets)
    } else {
        service
            .cache_warm
            .enqueue_targets_for_mutation_if_uncovered(project_root, targets)
    }
}

fn compute_post_commit_changed_paths(
    repository: &Repository,
    previous_revision: Option<&RevisionId>,
    revision: &RevisionId,
    scoped_paths: &BTreeSet<String>,
) -> Vec<String> {
    if let Some(previous) = previous_revision
        && let Ok(paths) = repository.changed_paths_between(previous, revision)
    {
        return paths.iter().map(|path| to_slash_path(path)).collect();
    }
    scoped_paths.iter().cloned().collect()
}

fn build_post_commit_summaries(
    project_id: ProjectId,
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
) -> Result<(ProjectSummary, RepositorySummary)> {
    let (_nodes, counts) =
        project_tree(project_root, manifest).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let repo_summary = repository_summary(project_id, project_root)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let mut project = inspection::project_summary(manifest.raw(), project_root)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    project.counts = counts;
    project.repository = repo_summary.clone();
    Ok((project, repo_summary))
}

fn fail_closed_committed_incomplete(
    service: &ProjectApplicationService,
    project_id: ProjectId,
    project_root: &Path,
    revision: &RevisionId,
    changed_paths: Vec<String>,
    auto_saved_paths: Vec<String>,
    recovery_reason: String,
) -> ScopedCommitOutcome {
    if !crate::cache::warming::enqueue_project_targets_fail_closed(
        &service.cache_warm,
        project_root,
    ) {
        log::error!(
            "Failed to establish fail-closed Scene cache boundary for scoped commit {revision}"
        );
    }
    let best_effort_repository = repository_summary(project_id, project_root).ok();
    let best_effort_project = ManifestStore::read_validated(project_root)
        .ok()
        .and_then(|manifest| build_post_commit_summaries(project_id, project_root, &manifest).ok())
        .map(|(project, _)| project);
    ScopedCommitOutcome::CommittedIncomplete {
        revision: RevisionSummary {
            id: revision.to_string(),
        },
        changed_paths,
        auto_saved_paths,
        recovery_reason,
        project: best_effort_project,
        repository: best_effort_repository,
    }
}

fn blocked(
    code: ProjectWriteErrorCode,
    reason: impl Into<String>,
    saved_paths: Vec<String>,
) -> ScopedCommitOutcome {
    ScopedCommitOutcome::Blocked {
        code,
        reason: reason.into(),
        saved_paths,
    }
}

fn validate_protocol_version(actual: u32) -> Result<(), ProjectWriteError> {
    if actual != PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION {
        return Err(ProjectWriteError::UnsupportedProtocolVersion {
            expected: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION as u16,
            actual: u16::try_from(actual).unwrap_or(u16::MAX),
        });
    }
    Ok(())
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
