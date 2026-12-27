//! Shared DTO contracts for previewing and applying latest-profile migrations
//! over canonical Project Models.

use serde::{Deserialize, Serialize};
use usd_model::comparison::ProfileMigrationSummary;
use usd_project::{ModelId, ProjectId, ProjectSummary};

use crate::ProjectWriteErrorCode;

/// Protocol version for engineering profile migration preview and apply commands.
pub const PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION: u32 = 1;

/// Compact provenance badge describing an active or historical engineering profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileProvenanceBadge {
    pub profile_id: String,
    pub profile_version: String,
    pub profile_hash: String,
    pub source_system: String,
}

/// Readiness status computed for a Model's engineering profile migration preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileMigrationStatus {
    UpToDate,
    MigrationAvailable,
    GenericOrNoMatchingProfile {
        reason: String,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}

/// Immutable approval binding tying a profile migration apply request to the
/// exact previewed repository state, manifest, target profile, and migration plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileMigrationBinding {
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub branch: Option<String>,
    pub head_commit_id: Option<String>,
    pub ours_fingerprint: String,
    pub manifest_fingerprint: String,
    pub prior_profile_hash: Option<String>,
    pub target_profile_id: Option<String>,
    pub target_profile_version: Option<String>,
    pub target_profile_hash: Option<String>,
    pub migration_plan_hash: String,
}

/// Request to compute a read-only profile migration preview for one registered Model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileMigrationPreviewRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub model_id: ModelId,
}

/// Deterministic preview describing how upgrading a Model to the latest installed
/// engineering profile affects canonical `.usda` layers and manifest provenance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileMigrationPreview {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub model_name: String,
    pub status: ProfileMigrationStatus,
    pub prior_profile: Option<ProfileProvenanceBadge>,
    pub target_profile: Option<ProfileProvenanceBadge>,
    pub summary: ProfileMigrationSummary,
    pub affected_paths: Vec<String>,
    pub untouched_generic_adoption_count: u64,
    pub requires_canonical_usda_write: bool,
    pub binding: ProfileMigrationBinding,
    pub diagnostics: Vec<String>,
}

/// Request to apply a previously previewed profile migration to a Model's working tree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileMigrationApplyRequest {
    pub protocol_version: u32,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub binding: ProfileMigrationBinding,
    pub user_confirmed_canonical_write: bool,
}

/// Authoritative outcome of applying an engineering profile migration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileMigrationApplyOutcome {
    Completed {
        project: Box<ProjectSummary>,
        model_id: ModelId,
        summary: ProfileMigrationSummary,
        changed_paths: Vec<String>,
        prior_profile_hash: Option<String>,
        applied_profile_hash: String,
    },
    StalePreview {
        code: ProjectWriteErrorCode,
        reason: String,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
        unresolved_count: u64,
        diagnostics: Vec<String>,
    },
}
