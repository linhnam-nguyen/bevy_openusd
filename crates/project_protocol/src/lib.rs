//! Shared, adapter-neutral Project read protocol.
//!
//! This crate is intentionally limited to serde data transfer objects. It
//! does not know about Tauri, Git implementations, filesystems, OpenUSD, or
//! renderer state.

mod activation;
mod cad_converter;
mod command;
mod error;
mod location;
mod model_preparation;
mod placement;
mod progress;
mod read;
mod scene_inspection;
mod write;

pub use activation::{
    PROJECT_ACTIVATION_PROTOCOL_VERSION, ProjectActivationCommand, ProjectActivationError,
    ProjectActivationReply, ProjectActivationResult, ProjectStageTarget,
};
pub use cad_converter::{
    CadConverterInstallPhase, CadConverterInstallRequest, CadConverterInstallState,
    CadConverterLicenseDocuments, CadConverterStatus, CadEulaReceipt,
};
pub use command::{PROJECT_READ_PROTOCOL_VERSION, ProjectReadCommand, ProjectReadReply};
pub use error::{ProjectReadError, ProjectReadErrorCode};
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
pub use progress::{
    PROJECT_IMPORT_PROGRESS_PROTOCOL_VERSION, ProjectImportPhase, ProjectImportProgress,
    ProjectImportProgressCommand, ProjectImportProgressReply, ProjectImportProgressRequest,
};
pub use read::{ProjectListItem, ProjectReadRequest, ProjectReadResponse};
pub use scene_inspection::{
    PROJECT_SCENE_INSPECTION_PROTOCOL_VERSION, ProjectSceneInspectionCommand,
    ProjectSceneInspectionReply, ProjectSceneInspectionRequest, ProjectSceneInspectionResult,
};
pub use write::{
    PROJECT_WRITE_PROTOCOL_VERSION, ProjectAdoptSceneRequest, ProjectBranchSwitchRequest,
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
