//! Git history, branch, index inspection, and commit primitives for USDHub.
//!
//! The crate intentionally exposes a small Git-neutral API. `gix` remains an
//! implementation detail so the rest of USDHub does not need to depend on its
//! repository, object, or tree types.

mod branch;
mod commit;
mod error;
mod history;
mod index;
mod materialize;
mod merge;
mod repository;
mod revision;
mod source_snapshot;

pub use branch::BranchName;
pub use branch::BranchSwitchOutcome;
pub use branch::WorkingTreeStatus;
pub use commit::CommitRequest;
pub use commit::ScopedCommitRequest;
pub use commit::ScopedCommitResult;
pub use error::Error;
pub use error::Result;
pub use history::BranchInfo;
pub use history::CommitInfo;
pub use history::CommitSignature;
pub use history::DagPage;
pub use history::TagInfo;
pub use index::IndexEntrySnapshot;
pub use index::IndexSnapshot;
pub use index::TreeEntrySnapshot;
pub use index::WorktreePathState;
pub use materialize::MaterializedRevision;
pub use merge::BranchMergeCandidate;
pub use merge::BranchMergeConflict;
pub use merge::BranchMergePlan;
pub use merge::MergeConflictChoice;
pub use merge::MergeConflictKind;
pub use merge::PublishBranchMergeRequest;
pub use merge::PublishBranchMergeResult;
pub use repository::GitRepository;
pub use repository::Repository;
pub use revision::Revision;
pub use revision::RevisionId;
pub use revision::RevisionSpec;
pub use source_snapshot::SOURCE_SNAPSHOT_REF_PREFIX;
pub use source_snapshot::SOURCE_SNAPSHOT_REFSPEC;
pub use source_snapshot::SourceSnapshotRef;
pub use source_snapshot::SourceSnapshotVerification;
