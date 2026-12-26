//! Versioned commit-graph and revision-comparison protocol contracts.
//!
//! These wire types reuse the canonical semantic comparison domain contracts
//! from `usd_model::comparison` directly without duplicating enums or summaries.

use serde::{Deserialize, Serialize};
use usd_model::comparison::{ComparisonSummary, SemanticComparisonResult};
use usd_project::ProjectId;

/// Protocol version for commit-graph and revision-comparison requests and replies.
pub const PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION: u32 = 1;

/// Default page size for paginated commit-graph queries.
pub const DEFAULT_COMMIT_GRAPH_PAGE_SIZE: u32 = 50;

/// Maximum page size accepted for a single commit-graph page request.
pub const MAX_COMMIT_GRAPH_PAGE_SIZE: u32 = 200;

/// Kind of Git reference badge attached to a commit-graph entry.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitGraphRefKind {
    Head,
    Branch,
    Tag,
}

/// Named reference badge pointing at a commit-graph entry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitGraphRef {
    pub kind: CommitGraphRefKind,
    pub name: String,
}

/// Aggregate state of the local working tree relative to `HEAD` and unsaved edits.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingTreeState {
    Clean,
    DirtySaved,
    UnsavedLiveEdits,
    DirtyAndUnsaved,
    Conflicted,
}

/// Availability status of a semantic comparison summary for a commit or working tree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComparisonAvailability {
    Ready,
    Loading,
    Unavailable { reason: String },
    Failed { reason: String },
}

/// Synthetic working-tree row displayed above committed history in the commit graph.
///
/// Keyed by `project_id`, `branch`, and `head_commit_id` rather than a synthetic
/// commit OID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkingTreeRowSummary {
    pub project_id: ProjectId,
    pub branch: Option<String>,
    pub head_commit_id: Option<String>,
    pub state: WorkingTreeState,
    pub has_unsaved_edits: bool,
    pub staged_path_count: u64,
    pub unstaged_path_count: u64,
    pub untracked_path_count: u64,
    pub comparison_summary: Option<ComparisonSummary>,
    pub comparison_availability: ComparisonAvailability,
}

/// Parent commit reference indicating whether the parent is present in the loaded page.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitGraphParentRef {
    pub commit_id: String,
    pub loaded_in_page: bool,
}

/// One committed revision entry in a paginated commit-graph response.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitGraphEntry {
    pub commit_id: String,
    pub short_hash: String,
    pub message: String,
    pub author: String,
    pub timestamp_label: String,
    pub chronology_epoch_secs: i64,
    pub refs: Vec<CommitGraphRef>,
    pub parents: Vec<CommitGraphParentRef>,
    pub default_baseline_commit_id: Option<String>,
    pub comparison_summary: Option<ComparisonSummary>,
    pub comparison_availability: ComparisonAvailability,
}

/// Pagination metadata and cross-page parent pointers for commit-graph responses.
#[derive(Clone, Debug, Deserialize, Default, Eq, PartialEq, Serialize)]
pub struct CommitGraphPagination {
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total_loaded: u64,
    pub unloaded_parent_ids: Vec<String>,
}

/// Paginated request for a project's commit graph and working-tree summary.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitGraphRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub branch: Option<String>,
    pub cursor: Option<String>,
    pub page_size: u32,
    pub query_generation: u64,
}

/// Paginated commit-graph response carrying commit entries and working-tree state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitGraphResponse {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub branch: Option<String>,
    pub query_generation: u64,
    pub head_commit_id: Option<String>,
    pub working_tree: Option<WorkingTreeRowSummary>,
    pub entries: Vec<CommitGraphEntry>,
    pub pagination: CommitGraphPagination,
}

/// Persistence and staging summary attached to a working-tree revision comparison.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkingTreePersistenceStatus {
    pub state: WorkingTreeState,
    pub has_unsaved_edits: bool,
    pub staged_path_count: u64,
    pub unstaged_path_count: u64,
    pub untracked_path_count: u64,
}

/// Revision endpoint addressed by a semantic revision comparison request.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RevisionComparisonTarget {
    Empty,
    Commit {
        commit_id: String,
    },
    WorkingTree {
        project_id: ProjectId,
        head_commit_id: Option<String>,
    },
}

/// Request to compare two revisions or a revision against the current working tree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RevisionComparisonRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub baseline: RevisionComparisonTarget,
    pub target: RevisionComparisonTarget,
    pub query_generation: u64,
}

/// Semantic comparison response embedding the canonical [`SemanticComparisonResult`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RevisionComparisonResponse {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub query_generation: u64,
    #[serde(default)]
    pub comparison_id: String,
    pub baseline: RevisionComparisonTarget,
    pub target: RevisionComparisonTarget,
    pub available_baselines: Vec<RevisionComparisonTarget>,
    #[serde(default)]
    pub working_tree_persistence: Option<WorkingTreePersistenceStatus>,
    pub result: SemanticComparisonResult,
}
