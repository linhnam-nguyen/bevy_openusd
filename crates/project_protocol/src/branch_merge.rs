//! Shared local three-way branch merge preview and execution DTO contracts.

use serde::{Deserialize, Serialize};
use usd_project::{
    ProjectContentCounts, ProjectContentNode, ProjectId, ProjectSummary, RepositorySummary,
    RevisionSummary,
};

use crate::ProjectWriteErrorCode;

/// Protocol version for local three-way branch merge preview and confirmation DTOs.
pub const PROJECT_BRANCH_MERGE_PROTOCOL_VERSION: u16 = 1;

/// Classification of a conflict detected during a local three-way branch merge.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchMergeConflictKind {
    ContentConflict,
    DeleteModifyConflict,
    AddAddConflict,
    ModeOrTypeConflict,
    ManifestConflict,
    UsdCompositionInvalid,
}

/// Resolution choice available for a local branch merge conflict.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchMergeConflictChoice {
    KeepOurs,
    AcceptTheirs,
}

/// One deterministic conflict item surfaced in a local branch merge preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergeConflictItem {
    pub conflict_id: String,
    pub path: String,
    pub kind: BranchMergeConflictKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ours_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theirs_preview: Option<String>,
    pub allowed_choices: Vec<BranchMergeConflictChoice>,
}

/// User resolution bound to a specific conflict identifier from a branch merge preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergeConflictResolution {
    pub conflict_id: String,
    pub choice: BranchMergeConflictChoice,
}

/// Authoritative binding token tying a branch merge preview to exact branch heads,
/// merge base, and repository index state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergeBinding {
    pub project_id: ProjectId,
    pub target_branch: String,
    pub source_branch: String,
    pub target_head: String,
    pub source_head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    pub index_fingerprint: String,
}

/// Request to preview merging a local source branch into the active target branch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergePreviewRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub source_branch: String,
}

/// Outcome classification for a computed local three-way branch merge preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BranchMergePreviewStatus {
    UpToDate,
    FastForward,
    CleanMerge,
    Conflicts {
        conflicts: Vec<BranchMergeConflictItem>,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}

/// Computed local three-way branch merge preview with binding and validation notes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergePreview {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub target_branch: String,
    pub source_branch: String,
    pub status: BranchMergePreviewStatus,
    pub binding: BranchMergeBinding,
    #[serde(default)]
    pub changed_paths: Vec<String>,
    #[serde(default)]
    pub validation_notes: Vec<String>,
}

/// Request to execute an approved local three-way branch merge against its binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BranchMergeConfirmRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub source_branch: String,
    pub binding: BranchMergeBinding,
    #[serde(default)]
    pub resolutions: Vec<BranchMergeConflictResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Authoritative outcome of executing a local three-way branch merge.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BranchMergeOutcome {
    Merged {
        project: ProjectSummary,
        repository: RepositorySummary,
        nodes: Vec<ProjectContentNode>,
        counts: ProjectContentCounts,
        revision: RevisionSummary,
        fast_forward: bool,
        changed_paths: Vec<String>,
    },
    UpToDate {
        repository: RepositorySummary,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
        #[serde(default)]
        conflicts: Vec<BranchMergeConflictItem>,
    },
}
