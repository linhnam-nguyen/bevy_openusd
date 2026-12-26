//! Shared additive three-way Model reimport planning and confirmation DTO contracts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use usd_model::comparison::SemanticComparisonResult;
use usd_project::{ModelId, ProjectId, ProjectSummary};

use crate::{LocalSelectionToken, ProjectWriteErrorCode};

/// Protocol version for three-way Model reimport planning and confirmation DTOs.
pub const PROJECT_REIMPORT_PROTOCOL_VERSION: u16 = 1;

/// Classification of a three-way Model reimport conflict requiring user choice.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReimportConflictKind {
    FieldBothModified,
    DeleteModifyLocalDeleted,
    DeleteModifySourceDeleted,
    CreateCollision,
    PathRenameOrReparent,
    TypeOrRelationshipConflict,
    CompositionOrOrderingConflict,
    UncertainGeometry,
    AmbiguousIdentity,
    UnsupportedLayerStructure,
}

/// Resolution choice available for a three-way Model reimport conflict.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReimportConflictChoice {
    KeepOurs,
    AcceptTheirs,
    KeepBase,
}

/// One deterministic conflict item produced during three-way Model reimport planning.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReimportConflictItem {
    pub conflict_id: String,
    pub kind: ReimportConflictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_key: Option<String>,
    pub prim_path: String,
    pub layer_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_name: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ours_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theirs_summary: Option<String>,
    pub allowed_choices: Vec<ReimportConflictChoice>,
}

/// User resolution bound to a specific conflict identifier from a reimport plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReimportConflictResolution {
    pub conflict_id: String,
    pub choice: ReimportConflictChoice,
}

/// Authoritative approval binding tying a reimport plan to exact repository,
/// source-baseline, working-tree, live-stage, and incoming-source fingerprints.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReimportApprovalBinding {
    pub project_id: ProjectId,
    pub model_id: ModelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_commit_id: Option<String>,
    pub index_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot_id: Option<String>,
    pub ours_fingerprint: String,
    #[serde(default)]
    pub ours_live_revisions: BTreeMap<String, u64>,
    pub theirs_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_hash: Option<String>,
    pub manifest_fingerprint: String,
}

/// Request to compute a three-way reimport plan for a registered Model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReimportPlanRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub source: LocalSelectionToken,
    pub operation_id: String,
    pub generation: u64,
}

/// Outcome classification for a computed three-way Model reimport plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReimportPlanStatus {
    Ready {
        auto_accepted_theirs_count: u64,
        preserved_ours_count: u64,
        already_consistent_count: u64,
        accepted_retessellation_count: u64,
    },
    Conflicts {
        conflicts: Vec<ReimportConflictItem>,
        auto_accepted_theirs_count: u64,
        preserved_ours_count: u64,
        already_consistent_count: u64,
        accepted_retessellation_count: u64,
    },
    MissingBase {
        reason: String,
        rebaseline_supported: bool,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}

/// Computed three-way Model reimport plan with approval binding and semantic comparisons.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReimportPlan {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub model_name: String,
    pub status: ReimportPlanStatus,
    pub binding: ReimportApprovalBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_ours: Option<SemanticComparisonResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_theirs: Option<SemanticComparisonResult>,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

/// Request to apply a previously planned three-way Model reimport against its binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReimportConfirmRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub source: LocalSelectionToken,
    pub binding: ReimportApprovalBinding,
    #[serde(default)]
    pub resolutions: Vec<ReimportConflictResolution>,
    #[serde(default)]
    pub allow_initial_rebaseline: bool,
}

/// Authoritative outcome of confirming a three-way Model reimport.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReimportConfirmOutcome {
    Completed {
        project: ProjectSummary,
        model_id: ModelId,
        new_baseline_snapshot_id: String,
        new_baseline_ref: String,
        applied_resolutions: u64,
        changed_paths: Vec<String>,
    },
    NeedsReplan {
        code: ProjectWriteErrorCode,
        reason: String,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}
