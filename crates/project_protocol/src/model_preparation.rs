use serde::{Deserialize, Serialize};
use usd_project::CompositionInspection;

use crate::{LocalSelectionToken, ProjectImportProgress, ProjectWriteError};

// The legacy preparation wire shape is unchanged. Bound native operations
// use separate typed commands; the old native unbound endpoint is retired.
pub const PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION: u16 = 2;

pub const NATIVE_USD_MODEL_EXTENSIONS: &[&str] = &["usd", "usda", "usdc", "usdz"];

/// Read-only outcome of an exact submitted Model operation. No automatic replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ModelPublicationReconciliation {
    NotStarted,
    RejectedBeforeMutation,
    RolledBack {
        model_id: usd_project::ModelId,
    },
    RollbackIncomplete {
        model_id: usd_project::ModelId,
    },
    Published {
        model_id: usd_project::ModelId,
        project: Option<usd_project::ProjectSummary>,
        stage_handoff_submitted: bool,
    },
    PublishedCleanupPending {
        model_id: usd_project::ModelId,
    },
    Indeterminate {
        model_id: usd_project::ModelId,
    },
}

/// Native host only: no path or converter arguments travel in the request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelPreparationBinding {
    pub source: LocalSelectionToken,
    pub operation_id: String,
    pub generation: u64,
    pub project_id: usd_project::ProjectId,
    pub target: crate::ProjectWriteTarget,
}

/// Path-free capability report from the backend installation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelImporterCapabilities {
    pub usd_extensions: Vec<String>,
    pub cad_extensions: Vec<String>,
    pub cad_version: Option<String>,
    pub cad_unavailable_reason: Option<String>,
}

/// Cancel or discard a native file selection and its prepared artifact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelPreparationCancellation {
    pub source: LocalSelectionToken,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectModelPreparationRequest {
    pub source: LocalSelectionToken,
    pub operation_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectModelPreparationCommand {
    pub protocol_version: u16,
    pub request: ProjectModelPreparationRequest,
}

impl ProjectModelPreparationCommand {
    pub fn new(request: ProjectModelPreparationRequest) -> Self {
        Self {
            protocol_version: PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION,
            request,
        }
    }

    pub fn validate(&self) -> Result<(), ProjectWriteError> {
        if self.protocol_version != PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION {
            return Err(ProjectWriteError::UnsupportedProtocolVersion {
                expected: PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION,
                actual: self.protocol_version,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProjectModelPreparationResult {
    pub operation_id: String,
    pub generation: u64,
    pub progress: ProjectImportProgress,
    pub inspection: Result<CompositionInspection, ProjectWriteError>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProjectModelPreparationReply {
    pub protocol_version: u16,
    pub result: Result<ProjectModelPreparationResult, ProjectWriteError>,
}

impl ProjectModelPreparationReply {
    pub fn success(result: ProjectModelPreparationResult) -> Self {
        Self {
            protocol_version: PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION,
            result: Ok(result),
        }
    }

    pub fn failure(error: ProjectWriteError) -> Self {
        Self {
            protocol_version: PROJECT_MODEL_PREPARATION_PROTOCOL_VERSION,
            result: Err(error),
        }
    }
}
