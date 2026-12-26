use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::RevisionId;

/// Errors returned by the Git history and commit boundary.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Git(String),
    InvalidRevisionSpec(String),
    InvalidPath(PathBuf),
    DestinationNotEmpty(PathBuf),
    UnsupportedEntry {
        path: PathBuf,
        kind: String,
    },
    InvalidSourceDirectory(PathBuf),
    UnsupportedSourceEntry {
        path: PathBuf,
        kind: String,
    },
    InvalidBranchName(String),
    BranchNotFound(String),
    DirtyWorkingTree,
    MissingWorktree,
    Checkout(String),
    ReadOnly,
    ConflictedIndex(Vec<PathBuf>),
    ConcurrentChange(String),
    NothingToCommit,
    ScopeViolation(Vec<PathBuf>),
    PostCommitIndexReconcileFailed {
        revision: RevisionId,
        detail: String,
    },
    BranchAlreadyExists(String),
    CannotDeleteCurrentBranch(String),
    UnbornHead,
    InvalidSourceSnapshotRef(String),
    SourceSnapshotNotFound(String),
    SourceSnapshotMismatch {
        expected: RevisionId,
        actual: RevisionId,
    },
    DetachedHead,
    CannotMergeCurrentBranch(String),
    UnrelatedHistories,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn git(error: impl fmt::Display) -> Self {
        Self::Git(error.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Git(error) => write!(formatter, "Git error: {error}"),
            Self::InvalidRevisionSpec(spec) => {
                write!(formatter, "invalid revision specification: {spec:?}")
            }
            Self::InvalidPath(path) => {
                write!(formatter, "unsafe materialized path: {}", path.display())
            }
            Self::DestinationNotEmpty(path) => {
                write!(
                    formatter,
                    "materialization destination is not empty: {}",
                    path.display()
                )
            }
            Self::UnsupportedEntry { path, kind } => {
                write!(
                    formatter,
                    "unsupported Git tree entry {kind:?} at {}",
                    path.display()
                )
            }
            Self::InvalidSourceDirectory(path) => {
                write!(
                    formatter,
                    "invalid commit source directory: {}",
                    path.display()
                )
            }
            Self::UnsupportedSourceEntry { path, kind } => {
                write!(
                    formatter,
                    "unsupported commit source entry {kind:?} at {}",
                    path.display()
                )
            }
            Self::InvalidBranchName(name) => {
                write!(formatter, "invalid local branch name: {name:?}")
            }
            Self::BranchNotFound(name) => write!(formatter, "local branch not found: {name:?}"),
            Self::DirtyWorkingTree => {
                formatter.write_str("cannot switch branches with a dirty working tree")
            }
            Self::MissingWorktree => formatter.write_str("Git repository has no working tree"),
            Self::Checkout(error) => write!(formatter, "branch checkout failed: {error}"),
            Self::ReadOnly => formatter.write_str("Git repository backend is read-only"),
            Self::ConflictedIndex(paths) => write!(
                formatter,
                "Git index has unresolved conflicts at {}",
                format_paths(paths)
            ),
            Self::ConcurrentChange(detail) => {
                write!(formatter, "concurrent repository change detected: {detail}")
            }
            Self::NothingToCommit => formatter.write_str("no changes to commit"),
            Self::ScopeViolation(paths) => write!(
                formatter,
                "candidate commit modified paths outside the requested scope: {}",
                format_paths(paths)
            ),
            Self::PostCommitIndexReconcileFailed { revision, detail } => write!(
                formatter,
                "commit {revision} was published, but Git index reconciliation failed: {detail}"
            ),
            Self::BranchAlreadyExists(name) => {
                write!(formatter, "local branch already exists: {name:?}")
            }
            Self::CannotDeleteCurrentBranch(name) => {
                write!(
                    formatter,
                    "cannot delete the currently checked out branch: {name:?}"
                )
            }
            Self::UnbornHead => {
                formatter.write_str("Git repository HEAD is unborn and has no commit")
            }
            Self::InvalidSourceSnapshotRef(reference) => {
                write!(
                    formatter,
                    "invalid source snapshot reference: {reference:?}"
                )
            }
            Self::SourceSnapshotNotFound(reference) => {
                write!(
                    formatter,
                    "source snapshot reference not found: {reference:?}"
                )
            }
            Self::SourceSnapshotMismatch { expected, actual } => write!(
                formatter,
                "source snapshot mismatch: expected {expected}, found {actual}"
            ),
            Self::DetachedHead => formatter.write_str("Git repository HEAD is detached"),
            Self::CannotMergeCurrentBranch(name) => write!(
                formatter,
                "cannot merge the currently checked out branch into itself: {name:?}"
            ),
            Self::UnrelatedHistories => formatter.write_str("branches have no common merge base"),
        }
    }
}

fn format_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
