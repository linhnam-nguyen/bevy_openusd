//! Shared generic USD selective adoption inspection, preview, and apply DTO contracts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use usd_project::{ModelId, ProjectId, ProjectSummary};

use crate::ProjectWriteErrorCode;

/// Protocol version for generic USD selective adoption DTOs.
pub const PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION: u16 = 1;

/// Bounded user-approved selector targeting existing authored prims under a subtree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionPatternSelector {
    pub subtree_root: String,
    pub prim_pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prim_type_filter: Option<String>,
}

/// Source used to derive a native engineering identifier, display name, or type identifier.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AdoptionPropertySource {
    Attribute { name: String },
    PrimName,
}

/// Target engineering role written into `customData.nemeton.role`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionTargetRole {
    Instance,
    Type,
}

/// Confidence level assigned to an automatic bottom-up boundary proposal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionProposalConfidence {
    High,
    Medium,
    Uncertain,
}

/// Summary of an inspectable subtree within a generic USD model closure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionSubtreeSummary {
    pub prim_path: String,
    pub type_name: Option<String>,
    pub writable_descendant_count: u64,
    pub already_adopted_count: u64,
    pub read_only_descendant_count: u64,
}

/// Deterministic boundary proposal surfaced during read-only hierarchy inspection.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionBoundaryProposal {
    pub proposal_id: String,
    pub label: String,
    pub suggested_selector: AdoptionPatternSelector,
    pub matched_prim_count: u64,
    pub sample_prim_paths: Vec<String>,
    pub structural_summary: String,
    pub evidence: Vec<String>,
    pub uncertainty_notes: Vec<String>,
    pub confidence: AdoptionProposalConfidence,
    pub recommended_id_properties: Vec<AdoptionPropertySource>,
}

/// Metadata describing an authored property (or prim name) available for adoption mapping.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionPropertyDescriptor {
    pub source: AdoptionPropertySource,
    pub label: String,
    pub usd_type_names: Vec<String>,
    pub present_count: u64,
    pub non_empty_count: u64,
    pub unique_in_current_file: bool,
    pub eligible_for_identity: bool,
    pub eligible_for_display_name: bool,
    pub ineligibility_reason: Option<String>,
    pub stability_caution: Option<String>,
}

/// Severity of a non-blocking inspection or preview diagnostic.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionDiagnosticSeverity {
    Info,
    Warning,
}

/// Structured diagnostic emitted during generic USD adoption inspection or preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionDiagnostic {
    pub code: String,
    pub severity: AdoptionDiagnosticSeverity,
    pub layer: Option<String>,
    pub prim_path: Option<String>,
    pub message: String,
}

/// Authoritative generation fingerprint capturing repository, manifest, closure, and live-edit state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionSourceGeneration {
    pub branch: Option<String>,
    pub head_commit_id: Option<String>,
    pub index_fingerprint: String,
    pub manifest_fingerprint: String,
    pub closure_fingerprint: String,
    pub live_revisions: BTreeMap<String, u64>,
}

/// Request to run read-only hierarchy and property inspection on a registered Model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionInspectRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
}

/// Read-only inspection report describing subtrees, proposals, and candidate properties.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionInspection {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub model_name: String,
    pub source_generation: GenericAdoptionSourceGeneration,
    pub writable_permission: bool,
    pub read_only_reason: Option<String>,
    pub total_inspected_prims: u64,
    pub writable_prim_count: u64,
    pub already_adopted_prim_count: u64,
    pub read_only_or_proxy_prim_count: u64,
    pub subtrees: Vec<AdoptionSubtreeSummary>,
    pub proposals: Vec<AdoptionBoundaryProposal>,
    pub available_properties: Vec<AdoptionPropertyDescriptor>,
    pub diagnostics: Vec<AdoptionDiagnostic>,
}

/// Planned write outcome for one matched prim during selective adoption preview.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionPrimWriteStatus {
    WillEnrich,
    AlreadyAdopted,
    Blocked,
}

/// Exact prim matched by user-approved selectors during selective adoption preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionMatchedPrim {
    pub layer: Option<String>,
    pub prim_path: String,
    pub type_name: Option<String>,
    pub native_id: Option<String>,
    pub scoped_entity_key: Option<String>,
    pub display_name: Option<String>,
    pub type_id: Option<String>,
    pub status: AdoptionPrimWriteStatus,
    pub status_detail: Option<String>,
}

/// Fail-closed conflict classification blocking selective adoption apply.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionConflictKind {
    InvalidSelector,
    MissingIdentityProperty,
    InvalidIdentityValueType,
    EmptyOrInvalidIdentityValue,
    DuplicateIdentity,
    NamespaceConflict,
    ReadOnlyOrNonOwnedLayer,
    PrototypeOrProxyPrim,
    NonDefPrimSpec,
    PermissionDenied,
    UnsavedLiveEdits,
    ConflictedIndex,
    NoMatchingPrims,
}

/// One deterministic conflict blocking selective adoption.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AdoptionConflictItem {
    pub conflict_id: String,
    pub kind: AdoptionConflictKind,
    pub layer: Option<String>,
    pub prim_path: Option<String>,
    pub property: Option<String>,
    pub summary: String,
    pub detail: String,
}

/// Immutable approval binding tying an apply request to the exact previewed model state and match set.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionPreviewBinding {
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub source_generation: GenericAdoptionSourceGeneration,
    pub matched_prim_set_hash: String,
    pub preview_hash: String,
}

/// Request to preview selective adoption without writing any files.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionPreviewRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub selectors: Vec<AdoptionPatternSelector>,
    pub identity_property: AdoptionPropertySource,
    pub display_name_property: Option<AdoptionPropertySource>,
    pub role: AdoptionTargetRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_id_property: Option<AdoptionPropertySource>,
}

/// Readiness status of a computed selective adoption preview.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GenericAdoptionPreviewStatus {
    Ready {
        to_enrich_count: u64,
        already_adopted_count: u64,
        untouched_generic_count: u64,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}

/// Deterministic preview result detailing matched prims, conflicts, warnings, and approval binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionPreview {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub model_name: String,
    pub status: GenericAdoptionPreviewStatus,
    pub binding: GenericAdoptionPreviewBinding,
    pub selectors: Vec<AdoptionPatternSelector>,
    pub identity_property: AdoptionPropertySource,
    pub display_name_property: Option<AdoptionPropertySource>,
    pub role: AdoptionTargetRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_id_property: Option<AdoptionPropertySource>,
    pub matched_prims: Vec<AdoptionMatchedPrim>,
    pub conflicts: Vec<AdoptionConflictItem>,
    pub stability_warnings: Vec<String>,
    pub diagnostics: Vec<AdoptionDiagnostic>,
    pub capability_note: String,
}

/// Request to apply a previously previewed selective adoption against its immutable binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GenericAdoptionApplyRequest {
    pub protocol_version: u16,
    pub project_id: ProjectId,
    pub model_id: ModelId,
    pub binding: GenericAdoptionPreviewBinding,
    pub selectors: Vec<AdoptionPatternSelector>,
    pub identity_property: AdoptionPropertySource,
    pub display_name_property: Option<AdoptionPropertySource>,
    pub role: AdoptionTargetRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_id_property: Option<AdoptionPropertySource>,
    pub user_acknowledged_stability_warning: bool,
}

/// Authoritative outcome of applying generic USD selective adoption.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GenericAdoptionApplyOutcome {
    Completed {
        project: Box<ProjectSummary>,
        model_id: ModelId,
        enriched_count: u64,
        already_adopted_count: u64,
        untouched_generic_count: u64,
        changed_paths: Vec<String>,
    },
    StalePreview {
        code: ProjectWriteErrorCode,
        reason: String,
    },
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
        conflicts: Vec<AdoptionConflictItem>,
    },
}
