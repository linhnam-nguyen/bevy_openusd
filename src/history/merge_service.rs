//! Authoritative local three-way branch merge preview and execution service.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use project_protocol::{
    BranchMergeBinding, BranchMergeConfirmRequest, BranchMergeConflictChoice,
    BranchMergeConflictItem, BranchMergeConflictKind, BranchMergeConflictResolution,
    BranchMergeOutcome, BranchMergePreview, BranchMergePreviewRequest, BranchMergePreviewStatus,
    PROJECT_BRANCH_MERGE_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::{
    BranchMergeCandidate, BranchMergeConflict, BranchMergePlan, BranchName, GitRepository,
    MergeConflictChoice, MergeConflictKind, PublishBranchMergeRequest, Repository, RevisionId,
};
use usd_project::{ProjectId, RevisionSummary};

use crate::history::branch_service::{post_switch_projection, validated_branch_manifest};
use crate::history::merge_validation::{
    MANIFEST_RELATIVE_PATH, format_text_preview, sorted_slash_paths, to_slash_path,
    validate_merge_candidate,
};
use crate::project::service::{ProjectApplicationService, repository_summary};

impl ProjectApplicationService {
    /// Preview merging a local source branch into the Project's currently
    /// checked out branch without mutating `HEAD`, `.git/index`, or the
    /// working tree.
    pub fn preview_branch_merge(
        &self,
        request: BranchMergePreviewRequest,
    ) -> Result<BranchMergePreview, ProjectWriteError> {
        preview_branch_merge(self, request)
    }

    /// Execute a previously previewed local branch merge against its exact
    /// repository binding, validating the merged candidate before publishing
    /// and updating caches and projections afterward.
    pub fn merge_branch(
        &mut self,
        request: BranchMergeConfirmRequest,
    ) -> Result<BranchMergeOutcome, ProjectWriteError> {
        merge_branch(self, request)
    }
}

fn preview_branch_merge(
    service: &ProjectApplicationService,
    request: BranchMergePreviewRequest,
) -> Result<BranchMergePreview, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let source_branch =
        BranchName::new(request.source_branch).map_err(|_| ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidBranchName,
        })?;
    let entry = service
        .registry
        .get(request.project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectNotFound,
        })?;
    let project_root = entry.repository_locator().to_owned();
    let publisher = service
        .publication_coordinator
        .publisher(request.project_id);
    let _guard = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;

    let repository = Repository::open(&project_root).map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::RepositoryUnavailable,
    })?;
    let staging = tempfile::tempdir().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::FilesystemFailure,
    })?;
    let candidate = repository
        .prepare_branch_merge_candidate(&source_branch, None, staging.path())
        .map_err(map_merge_git_error)?;

    let (plan, status, validation_notes) = match candidate {
        BranchMergeCandidate::UpToDate(plan) => {
            (plan, BranchMergePreviewStatus::UpToDate, Vec::new())
        }
        BranchMergeCandidate::UnresolvedConflicts(plan) => {
            let conflicts = build_conflict_items(&plan.conflicts);
            (
                plan,
                BranchMergePreviewStatus::Conflicts { conflicts },
                Vec::new(),
            )
        }
        BranchMergeCandidate::Materialized(plan) => {
            let changed_paths_set: BTreeSet<String> = sorted_slash_paths(&plan.changed_paths)
                .into_iter()
                .collect();
            let (status, notes) = match validate_merge_candidate(
                &repository,
                request.project_id,
                staging.path(),
                &changed_paths_set,
            ) {
                Ok(notes) => {
                    let status = if plan.fast_forward {
                        BranchMergePreviewStatus::FastForward
                    } else {
                        BranchMergePreviewStatus::CleanMerge
                    };
                    (status, notes)
                }
                Err(reason) => (
                    BranchMergePreviewStatus::Blocked {
                        code: ProjectWriteErrorCode::MergeValidationFailed,
                        reason,
                    },
                    Vec::new(),
                ),
            };
            (plan, status, notes)
        }
    };

    let binding = build_binding(request.project_id, &plan);
    let changed_paths = sorted_slash_paths(&plan.changed_paths);
    Ok(BranchMergePreview {
        protocol_version: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
        project_id: request.project_id,
        target_branch: plan.target_branch,
        source_branch: plan.source_branch,
        status,
        binding,
        changed_paths,
        validation_notes,
    })
}

fn merge_branch(
    service: &mut ProjectApplicationService,
    request: BranchMergeConfirmRequest,
) -> Result<BranchMergeOutcome, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let source_branch =
        BranchName::new(request.source_branch).map_err(|_| ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidBranchName,
        })?;
    let entry = service
        .registry
        .get(request.project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectNotFound,
        })?;
    let project_root = entry.repository_locator().to_owned();
    let publisher = service
        .publication_coordinator
        .publisher(request.project_id);
    let _guard = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;

    let mut repository =
        Repository::open(&project_root).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;
    let previous_manifest = validated_branch_manifest(request.project_id, &project_root).ok();
    let previous_revision = repository.head().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::RepositoryUnavailable,
    })?;

    let parsed_resolutions = parse_requested_resolutions(&request.resolutions);
    let staging = tempfile::tempdir().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::FilesystemFailure,
    })?;
    let candidate = repository
        .prepare_branch_merge_candidate(&source_branch, parsed_resolutions.as_ref(), staging.path())
        .map_err(map_merge_git_error)?;

    let plan_ref = candidate_plan(&candidate);
    if !binding_matches_plan(request.project_id, &request.binding, plan_ref) {
        return Ok(BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::ConcurrentChange,
            reason: "Repository state changed since merge preview; refresh preview before merging."
                .to_owned(),
            conflicts: Vec::new(),
        });
    }

    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    if let Some(live_summary) =
        runtime_authority.inspect_live_state(&project_root, request.project_id)?
        && live_summary.has_unsaved_edits
    {
        return Ok(BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            reason: "Save or discard unsaved viewport edits before merging branches.".to_owned(),
            conflicts: Vec::new(),
        });
    }

    let plan = match candidate {
        BranchMergeCandidate::UpToDate(_) => {
            let repository =
                repository_summary(request.project_id, &project_root).map_err(|_| {
                    ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::RepositoryUnavailable,
                    }
                })?;
            return Ok(BranchMergeOutcome::UpToDate { repository });
        }
        BranchMergeCandidate::UnresolvedConflicts(plan) => {
            let (reason, conflicts) =
                match validate_resolutions_against_conflicts(&plan.conflicts, &request.resolutions)
                {
                    Err(failure) => failure,
                    Ok(()) => (
                        format!(
                            "{} unresolved merge conflict(s) require an explicit resolution.",
                            plan.conflicts.len()
                        ),
                        build_conflict_items(&plan.conflicts),
                    ),
                };
            return Ok(BranchMergeOutcome::Blocked {
                code: ProjectWriteErrorCode::MergeConflict,
                reason,
                conflicts,
            });
        }
        BranchMergeCandidate::Materialized(plan) => {
            if let Err((reason, conflicts)) =
                validate_resolutions_against_conflicts(&plan.conflicts, &request.resolutions)
            {
                return Ok(BranchMergeOutcome::Blocked {
                    code: ProjectWriteErrorCode::MergeConflict,
                    reason,
                    conflicts,
                });
            }
            plan
        }
    };

    let mut validation_paths: BTreeSet<String> = sorted_slash_paths(&plan.changed_paths)
        .into_iter()
        .collect();
    for conflict in &plan.conflicts {
        let slash = to_slash_path(&conflict.path);
        if !slash.is_empty() {
            validation_paths.insert(slash);
        }
    }

    if let Err(reason) = validate_merge_candidate(
        &repository,
        request.project_id,
        staging.path(),
        &validation_paths,
    ) {
        return Ok(BranchMergeOutcome::Blocked {
            code: ProjectWriteErrorCode::MergeValidationFailed,
            reason,
            conflicts: Vec::new(),
        });
    }

    let message = request
        .message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "Merge branch '{}' into '{}'",
                plan.source_branch, plan.target_branch
            )
        });

    let published = match repository.publish_branch_merge(PublishBranchMergeRequest {
        source_branch,
        expected_target_branch: plan.target_branch,
        expected_target_head: plan.target_head,
        expected_source_head: plan.source_head,
        expected_index_fingerprint: plan.index_fingerprint,
        validated_source_directory: if plan.fast_forward && plan.conflicts.is_empty() {
            None
        } else {
            Some(staging.path().to_path_buf())
        },
        message,
    }) {
        Ok(published) => published,
        Err(usd_git::Error::ConcurrentChange(_)) => {
            return Ok(BranchMergeOutcome::Blocked {
                code: ProjectWriteErrorCode::ConcurrentChange,
                reason:
                    "Repository state changed since merge preview; refresh preview before merging."
                        .to_owned(),
                conflicts: Vec::new(),
            });
        }
        Err(error) => return Err(map_merge_git_error(error)),
    };

    if published.up_to_date {
        let repository = repository_summary(request.project_id, &project_root).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::RepositoryUnavailable,
            }
        })?;
        return Ok(BranchMergeOutcome::UpToDate { repository });
    }

    let projection = post_switch_projection(
        service,
        request.project_id,
        &project_root,
        &repository,
        previous_manifest.as_ref(),
        previous_revision.as_ref().map(usd_git::Revision::id),
    )?;

    Ok(BranchMergeOutcome::Merged {
        project: projection.project,
        repository: projection.repository,
        nodes: projection.nodes,
        counts: projection.counts,
        revision: RevisionSummary {
            id: published.revision.as_str().to_owned(),
        },
        fast_forward: published.fast_forward,
        changed_paths: sorted_slash_paths(&published.changed_paths),
    })
}

fn candidate_plan(candidate: &BranchMergeCandidate) -> &BranchMergePlan {
    match candidate {
        BranchMergeCandidate::UpToDate(plan)
        | BranchMergeCandidate::Materialized(plan)
        | BranchMergeCandidate::UnresolvedConflicts(plan) => plan,
    }
}

fn validate_protocol_version(actual: u16) -> Result<(), ProjectWriteError> {
    if actual != PROJECT_BRANCH_MERGE_PROTOCOL_VERSION {
        return Err(ProjectWriteError::UnsupportedProtocolVersion {
            expected: PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
            actual,
        });
    }
    Ok(())
}

fn map_merge_git_error(error: usd_git::Error) -> ProjectWriteError {
    match error {
        usd_git::Error::DirtyWorkingTree => ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
        },
        usd_git::Error::ConflictedIndex(_) => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ConflictedIndex,
        },
        usd_git::Error::BranchNotFound(_) => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::BranchNotFound,
        },
        usd_git::Error::CannotMergeCurrentBranch(_) | usd_git::Error::InvalidBranchName(_) => {
            ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidBranchName,
            }
        }
        usd_git::Error::UnrelatedHistories => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::MergeUnrelatedHistories,
        },
        usd_git::Error::UnbornHead | usd_git::Error::DetachedHead => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        },
        usd_git::Error::ConcurrentChange(_) => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ConcurrentChange,
        },
        _ => ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        },
    }
}

fn build_binding(project_id: ProjectId, plan: &BranchMergePlan) -> BranchMergeBinding {
    BranchMergeBinding {
        project_id,
        target_branch: plan.target_branch.clone(),
        source_branch: plan.source_branch.clone(),
        target_head: plan.target_head.as_str().to_owned(),
        source_head: plan.source_head.as_str().to_owned(),
        merge_base: plan.merge_base.as_ref().map(|id| id.as_str().to_owned()),
        index_fingerprint: plan.index_fingerprint.clone(),
    }
}

fn binding_matches_plan(
    project_id: ProjectId,
    binding: &BranchMergeBinding,
    plan: &BranchMergePlan,
) -> bool {
    binding.project_id == project_id
        && binding.target_branch == plan.target_branch
        && binding.source_branch == plan.source_branch
        && binding.target_head == plan.target_head.as_str()
        && binding.source_head == plan.source_head.as_str()
        && binding.merge_base.as_deref() == plan.merge_base.as_ref().map(RevisionId::as_str)
        && binding.index_fingerprint == plan.index_fingerprint
}

fn parse_requested_resolutions(
    resolutions: &[BranchMergeConflictResolution],
) -> Option<BTreeMap<PathBuf, MergeConflictChoice>> {
    if resolutions.is_empty() {
        return None;
    }
    let mut by_path = BTreeMap::new();
    for resolution in resolutions {
        let rest = resolution.conflict_id.strip_prefix("merge:")?;
        let (kind_tag, raw_path) = rest.split_once(':')?;
        if !is_known_conflict_kind_tag(kind_tag) || !is_clean_relative_slash_path(raw_path) {
            return None;
        }
        let path = PathBuf::from(raw_path);
        if by_path
            .insert(path, to_git_conflict_choice(resolution.choice))
            .is_some()
        {
            return None;
        }
    }
    Some(by_path)
}

fn is_known_conflict_kind_tag(tag: &str) -> bool {
    matches!(
        tag,
        "content" | "delete_modify" | "add_add" | "mode_or_type" | "manifest" | "usd_composition"
    )
}

fn is_clean_relative_slash_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains('\0') {
        return false;
    }
    let mut segment_count = 0usize;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(segment) => {
                if segment.is_empty() {
                    return false;
                }
                segment_count += 1;
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => return false,
        }
    }
    segment_count > 0 && path.split('/').all(|segment| !segment.is_empty())
}

fn build_conflict_items(conflicts: &[BranchMergeConflict]) -> Vec<BranchMergeConflictItem> {
    let mut items: Vec<BranchMergeConflictItem> = conflicts
        .iter()
        .map(|conflict| {
            let path = to_slash_path(&conflict.path);
            let kind = classify_protocol_conflict_kind(&path, conflict.kind);
            let conflict_id = format!("merge:{}:{path}", conflict_kind_tag(kind));
            let summary = conflict_summary(kind, &path);
            let ours_preview = conflict
                .ours_blob
                .as_deref()
                .and_then(|ours| format_text_preview(ours, conflict.theirs_blob.as_deref()));
            let theirs_preview = conflict
                .theirs_blob
                .as_deref()
                .and_then(|theirs| format_text_preview(theirs, conflict.ours_blob.as_deref()));
            BranchMergeConflictItem {
                conflict_id,
                path,
                kind,
                summary,
                ours_preview,
                theirs_preview,
                allowed_choices: vec![
                    BranchMergeConflictChoice::KeepOurs,
                    BranchMergeConflictChoice::AcceptTheirs,
                ],
            }
        })
        .collect();
    items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
    items
}

fn validate_resolutions_against_conflicts(
    conflicts: &[BranchMergeConflict],
    resolutions: &[BranchMergeConflictResolution],
) -> Result<(), (String, Vec<BranchMergeConflictItem>)> {
    let all_items = build_conflict_items(conflicts);
    let mut resolved_ids = BTreeSet::new();
    let mut validation_error: Option<String> = None;

    {
        let by_id: BTreeMap<&str, &BranchMergeConflictItem> = all_items
            .iter()
            .map(|item| (item.conflict_id.as_str(), item))
            .collect();

        for resolution in resolutions {
            let Some(item) = by_id.get(resolution.conflict_id.as_str()) else {
                validation_error = Some(format!(
                    "Unknown merge conflict resolution identifier '{}'.",
                    resolution.conflict_id
                ));
                break;
            };
            if !resolved_ids.insert(resolution.conflict_id.clone()) {
                validation_error = Some(format!(
                    "Duplicate merge conflict resolution submitted for '{}'.",
                    resolution.conflict_id
                ));
                break;
            }
            if !item.allowed_choices.contains(&resolution.choice) {
                validation_error = Some(format!(
                    "Resolution choice is not permitted for conflict '{}'.",
                    resolution.conflict_id
                ));
                break;
            }
        }
    }

    if let Some(reason) = validation_error {
        return Err((reason, all_items));
    }

    let remaining: Vec<BranchMergeConflictItem> = all_items
        .into_iter()
        .filter(|item| !resolved_ids.contains(&item.conflict_id))
        .collect();
    if !remaining.is_empty() {
        return Err((
            format!(
                "{} unresolved merge conflict(s) require an explicit resolution.",
                remaining.len()
            ),
            remaining,
        ));
    }

    Ok(())
}

fn classify_protocol_conflict_kind(
    slash_path: &str,
    kind: MergeConflictKind,
) -> BranchMergeConflictKind {
    if slash_path == MANIFEST_RELATIVE_PATH {
        return BranchMergeConflictKind::ManifestConflict;
    }
    match kind {
        MergeConflictKind::Content => BranchMergeConflictKind::ContentConflict,
        MergeConflictKind::DeleteModify => BranchMergeConflictKind::DeleteModifyConflict,
        MergeConflictKind::AddAdd => BranchMergeConflictKind::AddAddConflict,
        MergeConflictKind::ModeOrType => BranchMergeConflictKind::ModeOrTypeConflict,
    }
}

fn conflict_kind_tag(kind: BranchMergeConflictKind) -> &'static str {
    match kind {
        BranchMergeConflictKind::ContentConflict => "content",
        BranchMergeConflictKind::DeleteModifyConflict => "delete_modify",
        BranchMergeConflictKind::AddAddConflict => "add_add",
        BranchMergeConflictKind::ModeOrTypeConflict => "mode_or_type",
        BranchMergeConflictKind::ManifestConflict => "manifest",
        BranchMergeConflictKind::UsdCompositionInvalid => "usd_composition",
    }
}

fn conflict_summary(kind: BranchMergeConflictKind, slash_path: &str) -> String {
    match kind {
        BranchMergeConflictKind::ManifestConflict => {
            format!("Project manifest conflict in {slash_path}")
        }
        BranchMergeConflictKind::ContentConflict => {
            format!("Conflicting edits in {slash_path}")
        }
        BranchMergeConflictKind::DeleteModifyConflict => {
            format!("File modified on one branch and deleted on the other: {slash_path}")
        }
        BranchMergeConflictKind::AddAddConflict => {
            format!("File added with conflicting contents on both branches: {slash_path}")
        }
        BranchMergeConflictKind::ModeOrTypeConflict => {
            format!("Conflicting file mode or entry type at {slash_path}")
        }
        BranchMergeConflictKind::UsdCompositionInvalid => {
            format!("Invalid USD composition at {slash_path}")
        }
    }
}

fn to_git_conflict_choice(choice: BranchMergeConflictChoice) -> MergeConflictChoice {
    match choice {
        BranchMergeConflictChoice::KeepOurs => MergeConflictChoice::KeepOurs,
        BranchMergeConflictChoice::AcceptTheirs => MergeConflictChoice::AcceptTheirs,
    }
}
