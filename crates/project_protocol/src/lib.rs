//! Shared, adapter-neutral Project read protocol.
//!
//! This crate is intentionally limited to serde data transfer objects. It
//! does not know about Tauri, Git implementations, filesystems, OpenUSD, or
//! renderer state.

mod activation;
mod branch_merge;
mod cad_converter;
mod command;
mod commit_graph;
mod commit_scope;
mod error;
mod generic_adoption;
mod location;
mod model_preparation;
mod placement;
mod profile_migration;
mod progress;
mod read;
mod reimport;
mod scene_inspection;
mod write;

pub use activation::{
    PROJECT_ACTIVATION_PROTOCOL_VERSION, ProjectActivationCommand, ProjectActivationError,
    ProjectActivationReply, ProjectActivationResult, ProjectStageTarget,
};
pub use branch_merge::{
    BranchMergeBinding, BranchMergeConfirmRequest, BranchMergeConflictChoice,
    BranchMergeConflictItem, BranchMergeConflictKind, BranchMergeConflictResolution,
    BranchMergeOutcome, BranchMergePreview, BranchMergePreviewRequest, BranchMergePreviewStatus,
    PROJECT_BRANCH_MERGE_PROTOCOL_VERSION,
};
pub use cad_converter::{
    CadConverterInstallPhase, CadConverterInstallRequest, CadConverterInstallState,
    CadConverterLicenseDocuments, CadConverterStatus, CadEulaReceipt,
};
pub use command::{PROJECT_READ_PROTOCOL_VERSION, ProjectReadCommand, ProjectReadReply};
pub use commit_graph::{
    CommitGraphEntry, CommitGraphPagination, CommitGraphParentRef, CommitGraphRef,
    CommitGraphRefKind, CommitGraphRequest, CommitGraphResponse, ComparisonAvailability,
    DEFAULT_COMMIT_GRAPH_PAGE_SIZE, MAX_COMMIT_GRAPH_PAGE_SIZE,
    PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION, RevisionComparisonRequest, RevisionComparisonResponse,
    RevisionComparisonTarget, WorkingTreePersistenceStatus, WorkingTreeRowSummary,
    WorkingTreeState,
};
pub use commit_scope::{
    CommitScopeApprovalBinding, CommitScopeChangeStatus, CommitScopeConflict,
    CommitScopeExpansionReason, CommitScopeFileEntry, CommitScopeFileKind,
    CommitScopeNodeSelection, CommitScopePreview, CommitScopePreviewRequest,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, ScopedCommitOutcome, ScopedCommitRequest,
};
pub use error::{ProjectReadError, ProjectReadErrorCode};
pub use generic_adoption::{
    AdoptionBoundaryProposal, AdoptionConflictItem, AdoptionConflictKind, AdoptionDiagnostic,
    AdoptionDiagnosticSeverity, AdoptionMatchedPrim, AdoptionPatternSelector,
    AdoptionPrimWriteStatus, AdoptionPropertyDescriptor, AdoptionPropertySource,
    AdoptionProposalConfidence, AdoptionSubtreeSummary, AdoptionTargetRole,
    GenericAdoptionApplyOutcome, GenericAdoptionApplyRequest, GenericAdoptionInspectRequest,
    GenericAdoptionInspection, GenericAdoptionPreview, GenericAdoptionPreviewBinding,
    GenericAdoptionPreviewRequest, GenericAdoptionPreviewStatus, GenericAdoptionSourceGeneration,
    PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
};
pub use location::{
    LocalSelectionToken, LocalSelectionView, ProjectDirectoryKind, ProjectDirectoryReconciliation,
    ProjectDirectoryRequest, ProjectDirectorySelection, ProjectLocationKind, ProjectLocationResult,
    ProjectNameError, validate_project_name,
};
pub use model_preparation::{
    ModelImporterCapabilities, ModelPreparationBinding, ModelPreparationCancellation,
    ModelPublicationReconciliation, NATIVE_USD_MODEL_EXTENSIONS,
    PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION, ProjectModelPreparationCommand,
    ProjectModelPreparationReply, ProjectModelPreparationRequest, ProjectModelPreparationResult,
};
pub use placement::{PlacementSpec, PlacementValidationError};
pub use profile_migration::{
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, ProfileMigrationApplyOutcome,
    ProfileMigrationApplyRequest, ProfileMigrationBinding, ProfileMigrationPreview,
    ProfileMigrationPreviewRequest, ProfileMigrationStatus, ProfileProvenanceBadge,
};
pub use progress::{
    PROJECT_IMPORT_PROGRESS_PROTOCOL_VERSION, ProjectImportPhase, ProjectImportProgress,
    ProjectImportProgressCommand, ProjectImportProgressReply, ProjectImportProgressRequest,
};
pub use read::{ProjectListItem, ProjectReadRequest, ProjectReadResponse};
pub use reimport::{
    PROJECT_REIMPORT_PROTOCOL_VERSION, ReimportApprovalBinding, ReimportConfirmOutcome,
    ReimportConfirmRequest, ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind,
    ReimportConflictResolution, ReimportPlan, ReimportPlanRequest, ReimportPlanStatus,
};
pub use scene_inspection::{
    PROJECT_SCENE_INSPECTION_PROTOCOL_VERSION, ProjectSceneInspectionCommand,
    ProjectSceneInspectionReply, ProjectSceneInspectionRequest, ProjectSceneInspectionResult,
};
pub use usd_model::PhysicalOccurrenceKey;
pub use usd_model::comparison::{
    ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonDiagnostic, ComparisonIdentity,
    ComparisonSummary, EngineeringEntityChange, GenericTechnicalChange, GeometryEquivalenceOutcome,
    GeometryEquivalenceRecord, ImpactCause, ImpactCauseKind, ImpactedOccurrence, PresenceCounts,
    ProfileMigrationEntry, ProfileMigrationMappingStatus, ProfileMigrationSummary,
    SemanticComparisonResult, SharedMaterialChange, StageLayerChange, TechnicalChangeRecord,
    TemporalQualifier, UncertainImpactReason, UncertainImpactRecord,
};
pub use write::{
    PROJECT_WRITE_PROTOCOL_VERSION, ProjectAdoptSceneRequest, ProjectBranchCreateRequest,
    ProjectBranchDeleteRequest, ProjectBranchMutationResponse, ProjectBranchSwitchRequest,
    ProjectBranchSwitchResponse, ProjectCommitRequest, ProjectCommitResponse, ProjectCommitTarget,
    ProjectCreateRequest, ProjectCreateSceneRequest, ProjectDeleteModelRequest,
    ProjectDeleteSceneRequest, ProjectExportSceneRequest, ProjectImportModelRequest,
    ProjectImportRequest, ProjectInspection, ProjectInspectionClassification,
    ProjectInspectionWarning, ProjectLifecycleRequest, ProjectLifecycleResponse,
    ProjectLinkSceneRequest, ProjectModelLifecycleResponse, ProjectModelWriteResponse,
    ProjectRenameRequest, ProjectRenameResponse, ProjectSceneAdoptionResponse,
    ProjectSceneExportResponse, ProjectSceneLifecycleResponse, ProjectSceneWriteResponse,
    ProjectSyncLinkedSceneRequest, ProjectWriteCommand, ProjectWriteError, ProjectWriteErrorCode,
    ProjectWriteReply, ProjectWriteRequest, ProjectWriteResponse, ProjectWriteTarget,
};
