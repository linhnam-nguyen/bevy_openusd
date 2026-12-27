//! Generic USD selective adoption: read-only bottom-up hierarchy inspection,
//! bounded selector compilation, immutable conflict-checked preview, and
//! fail-closed selective `customData.nemeton` enrichment.

mod apply;
mod inspect;
mod preview;
mod proposals;
mod selector;

pub use apply::{
    AdoptionApplyError, PreparedSelectiveAdoption, SelectiveAdoptionApplyReport,
    prepare_selective_adoption,
};
pub use inspect::inspect_generic_adoption_closure;
pub use preview::{
    AdoptionConflict, AdoptionConflictKind, MatchedAdoptionPrim, PrimWriteStatus,
    SelectiveAdoptionPreview, SelectiveAdoptionSpec, adoption_stability_warnings,
    preview_selective_adoption,
};
pub use selector::AdoptionSelectorInput;

/// Canonical `customData.nemeton.source` identifier authored by generic USD selective adoption.
pub(crate) const GENERIC_ADOPTION_SOURCE_SYSTEM: &str = "generic_adoption";

/// Maximum number of composed/authored prims traversed during inspection or preview.
pub(super) const MAX_INSPECTED_PRIMS: usize = 50_000;

/// Maximum prim hierarchy depth traversed during inspection or preview.
pub(super) const MAX_HIERARCHY_DEPTH: usize = 64;

/// Source used to derive a native engineering identifier, display name, or type identifier.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum AdoptionPropertySource {
    Attribute { name: String },
    PrimName,
}

/// Confidence level assigned to a deterministic bottom-up boundary proposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProposalConfidence {
    High,
    Medium,
    Uncertain,
}

/// Severity of a non-blocking diagnostic emitted during inspection or preview.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdoptionDiagnosticSeverity {
    Info,
    Warning,
}

/// Structured non-blocking diagnostic emitted during inspection or preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdoptionDiagnostic {
    pub code: String,
    pub severity: AdoptionDiagnosticSeverity,
    pub layer: Option<String>,
    pub prim_path: Option<String>,
    pub message: String,
}

/// Summary of an inspectable subtree within a generic USD closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubtreeSummary {
    pub prim_path: String,
    pub type_name: Option<String>,
    pub writable_descendant_count: u64,
    pub already_adopted_count: u64,
    pub read_only_descendant_count: u64,
}

/// Deterministic boundary proposal surfaced during read-only inspection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundaryProposal {
    pub proposal_id: String,
    pub label: String,
    pub suggested_selector: AdoptionSelectorInput,
    pub matched_prim_count: u64,
    pub sample_prim_paths: Vec<String>,
    pub structural_summary: String,
    pub evidence: Vec<String>,
    pub uncertainty_notes: Vec<String>,
    pub confidence: ProposalConfidence,
    pub recommended_id_properties: Vec<AdoptionPropertySource>,
}

/// Metadata describing an authored attribute (or prim name) available for adoption mapping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PropertyDescriptor {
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

/// Complete read-only inspection report over an owned `.usda` closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenericAdoptionInspectionReport {
    pub total_inspected_prims: u64,
    pub writable_prim_count: u64,
    pub already_adopted_prim_count: u64,
    pub read_only_or_proxy_prim_count: u64,
    pub subtrees: Vec<SubtreeSummary>,
    pub proposals: Vec<BoundaryProposal>,
    pub available_properties: Vec<PropertyDescriptor>,
    pub diagnostics: Vec<AdoptionDiagnostic>,
}
