//! Shared commit-scope preview and execution DTO contracts for scoped commit workflows.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use usd_project::{
    ModelId, ProjectId, ProjectSummary, RepositorySummary, RevisionSummary, SceneId, SceneMemberId,
};

use crate::ProjectWriteErrorCode;

/// Protocol version for commit-scope preview requests and responses.
pub const PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION: u32 = 1;

/// Project content node selected by the user as part of a scoped commit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommitScopeNodeSelection {
    Project {
        project_id: ProjectId,
    },
    Scene {
        scene_id: SceneId,
    },
    Model {
        model_id: ModelId,
    },
    SceneMember {
        scene_id: SceneId,
        placement_id: SceneMemberId,
    },
}

/// Classification of a file included in a resolved commit-scope preview.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitScopeFileKind {
    CanonicalScene,
    CanonicalModel,
    ProjectManifest,
    OwnedTimeline,
    OwnedAsset,
    SharedDependency,
}

/// File-level change status reported in a commit-scope preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommitScopeChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed { from_path: String },
}

/// Reason why a file or closure dependency was expanded into a commit scope.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitScopeExpansionReason {
    SharedModelDependency,
    AncestorSceneClosure,
    ManifestSynchronization,
    UnbornInitialTree,
    UnsavedLiveEdits,
}

/// One repository-relative file included in a resolved commit scope.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitScopeFileEntry {
    pub relative_path: String,
    pub kind: CommitScopeFileKind,
    pub status: CommitScopeChangeStatus,
    pub requires_auto_save: bool,
    pub expanded_from_selection: bool,
    pub expansion_reason: Option<CommitScopeExpansionReason>,
}

/// Conflict preventing or requiring explicit scope expansion before publication.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitScopeConflict {
    pub relative_path: String,
    pub reason: String,
    pub requires_explicit_expansion: bool,
}

/// Authoritative binding token tying a previewed scope to the exact repository state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitScopeApprovalBinding {
    pub project_id: ProjectId,
    pub branch: Option<String>,
    pub head_commit_id: Option<String>,
    pub index_fingerprint: String,
    pub scope_fingerprint: String,
    pub manifest_generation: u64,
    #[serde(default)]
    pub live_revisions: BTreeMap<String, u64>,
    #[serde(default)]
    pub file_hashes: BTreeMap<String, String>,
}

/// Request to resolve the exact file set and conflicts for a node-scoped commit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitScopePreviewRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub selected_nodes: Vec<CommitScopeNodeSelection>,
    pub query_generation: u64,
}

/// Resolved commit-scope preview with closure reasons, conflicts, and approval binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommitScopePreview {
    pub protocol_version: u32,
    pub selected_nodes: Vec<CommitScopeNodeSelection>,
    pub files: Vec<CommitScopeFileEntry>,
    pub unsaved_live_scopes: Vec<String>,
    pub expansion_reasons: Vec<CommitScopeExpansionReason>,
    pub conflicts: Vec<CommitScopeConflict>,
    pub unselected_preserved_count: u64,
    pub approval_binding: CommitScopeApprovalBinding,
    pub can_publish: bool,
    pub blocked_reason: Option<String>,
}

/// Request to execute an approved node-scoped commit against a verified repository binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScopedCommitRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub selected_nodes: Vec<CommitScopeNodeSelection>,
    pub approved_paths: Vec<String>,
    pub accepted_expansion_reasons: Vec<CommitScopeExpansionReason>,
    pub approval_binding: CommitScopeApprovalBinding,
    pub message: String,
}

/// Result of executing a node-scoped commit workflow.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScopedCommitOutcome {
    Completed {
        project: ProjectSummary,
        repository: RepositorySummary,
        revision: RevisionSummary,
        changed_paths: Vec<String>,
        auto_saved_paths: Vec<String>,
        remaining_dirty: bool,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
        saved_paths: Vec<String>,
    },
    CommittedIncomplete {
        revision: RevisionSummary,
        changed_paths: Vec<String>,
        auto_saved_paths: Vec<String>,
        recovery_reason: String,
        project: Option<ProjectSummary>,
        repository: Option<RepositorySummary>,
    },
}
