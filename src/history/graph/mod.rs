//! Authoritative commit-graph pagination, read-only historical materialization,
//! and derived semantic revision comparison.

mod cache_executor;
mod compare;
mod dag;
mod materialize;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use project_protocol::{
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, ProjectReadError, WorkingTreePersistenceStatus,
    WorkingTreeState,
};
use usd_git::{GitRepository, IndexSnapshot, Repository, WorktreePathState};
use usd_project::ProjectId;

use crate::document::runtime::authority::ProjectRuntimeLiveSummary;
use crate::history::commit::scope_paths::is_excluded;
use crate::project::service::ProjectApplicationService;

pub(crate) use cache_executor::TursoCacheExecutor;
pub(crate) use compare::compare_revisions;
pub(crate) use dag::commit_graph;

/// Sanitized error returned by authoritative commit-graph and revision-comparison queries.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CommitHistoryError {
    #[error("unsupported commit history protocol version {actual}; expected {expected}")]
    UnsupportedProtocolVersion { expected: u32, actual: u32 },
    #[error("invalid commit history request: {0}")]
    InvalidRequest(String),
    #[error("project {0} was not found")]
    NotFound(usd_project::ProjectId),
    #[error("commit history unavailable: {0}")]
    Unavailable(String),
    #[error("commit history request was cancelled")]
    Cancelled,
    #[error("commit history operation failed: {0}")]
    Failed(String),
}

pub(super) struct WorkingTreeInspection {
    pub(super) persistence: WorkingTreePersistenceStatus,
    pub(super) live_summary: Option<ProjectRuntimeLiveSummary>,
    pub(super) live_state_unavailable: bool,
}

impl WorkingTreeInspection {
    pub(super) fn has_disk_changes(&self) -> bool {
        self.persistence.staged_path_count > 0
            || self.persistence.unstaged_path_count > 0
            || self.persistence.untracked_path_count > 0
    }
}

pub(super) fn check_cancelled(cancelled: &AtomicBool) -> Result<(), CommitHistoryError> {
    if cancelled.load(Ordering::Acquire) {
        Err(CommitHistoryError::Cancelled)
    } else {
        Ok(())
    }
}

pub(super) fn check_protocol_version(actual: u32) -> Result<(), CommitHistoryError> {
    if actual != PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION {
        Err(CommitHistoryError::UnsupportedProtocolVersion {
            expected: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
            actual,
        })
    } else {
        Ok(())
    }
}

pub(super) fn map_project_read_error(error: ProjectReadError) -> CommitHistoryError {
    match error {
        ProjectReadError::NotFound { project_id } => CommitHistoryError::NotFound(project_id),
        _ => CommitHistoryError::Unavailable(
            "Project manifest or repository is currently unavailable.".to_owned(),
        ),
    }
}

pub(super) fn inspect_working_tree(
    service: &ProjectApplicationService,
    repository: &Repository,
    project_root: &Path,
    project_id: ProjectId,
) -> Result<WorkingTreeInspection, CommitHistoryError> {
    let index_snapshot = repository.index_snapshot().map_err(|error| {
        log::warn!(
            "[commit-graph] failed to read Git index snapshot for project {project_id}: {error}"
        );
        CommitHistoryError::Unavailable("Repository index state is unavailable.".to_owned())
    })?;
    let worktree_state = repository.worktree_path_state().map_err(|error| {
        log::warn!(
            "[commit-graph] failed to read Git worktree path state for project {project_id}: {error}"
        );
        CommitHistoryError::Unavailable("Repository working tree state is unavailable.".to_owned())
    })?;

    let (live_summary, live_state_unavailable) = match service
        .publication_coordinator
        .runtime_authority_arc()
        .inspect_live_state(project_root, project_id)
    {
        Ok(summary) => (summary, false),
        Err(error) => {
            log::warn!(
                "[commit-graph] live authoring state inspection failed for project {project_id}: {error:?}"
            );
            (None, true)
        }
    };

    let persistence =
        build_working_tree_persistence(&index_snapshot, &worktree_state, live_summary.as_ref());

    Ok(WorkingTreeInspection {
        persistence,
        live_summary,
        live_state_unavailable,
    })
}

fn build_working_tree_persistence(
    index_snapshot: &IndexSnapshot,
    worktree_state: &WorktreePathState,
    live_summary: Option<&ProjectRuntimeLiveSummary>,
) -> WorkingTreePersistenceStatus {
    let staged_path_count = worktree_state
        .staged
        .iter()
        .filter(|path| !is_excluded(path))
        .count() as u64;
    let unstaged_path_count = worktree_state
        .unstaged
        .iter()
        .filter(|path| !is_excluded(path))
        .count() as u64;
    let untracked_path_count = worktree_state
        .untracked
        .iter()
        .filter(|path| !is_excluded(path))
        .count() as u64;
    let has_disk_changes =
        staged_path_count > 0 || unstaged_path_count > 0 || untracked_path_count > 0;
    let has_unsaved_edits = live_summary.is_some_and(|summary| summary.has_unsaved_edits);
    let state = if index_snapshot.has_conflicts() || !worktree_state.conflicted.is_empty() {
        WorkingTreeState::Conflicted
    } else {
        match (has_disk_changes, has_unsaved_edits) {
            (true, true) => WorkingTreeState::DirtyAndUnsaved,
            (false, true) => WorkingTreeState::UnsavedLiveEdits,
            (true, false) => WorkingTreeState::DirtySaved,
            (false, false) => WorkingTreeState::Clean,
        }
    };

    WorkingTreePersistenceStatus {
        state,
        has_unsaved_edits,
        staged_path_count,
        unstaged_path_count,
        untracked_path_count,
    }
}
