use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use project_protocol::{
    LocalSelectionToken, ModelPreparationBinding, ProjectWriteError, ProjectWriteErrorCode,
    ProjectWriteTarget,
};

use super::{
    cad::{CadArtifact, CadProvenance, Cancellation},
    import::PreparedModel,
};

const LEASE_LIFETIME: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparationContext {
    pub parent_scene: usd_project::SceneId,
    pub branch: Option<String>,
    pub head: Option<String>,
}

pub(crate) struct PreparedImport {
    pub model: PreparedModel,
    original: PathBuf,
    cad: Option<CadArtifact>,
    binding: Option<ModelPreparationBinding>,
    context: Option<PreparationContext>,
    usd_fingerprint: Option<String>,
    cancelled: Cancellation,
    prepared_at: Instant,
}

impl PreparedImport {
    pub(super) fn usd(model: PreparedModel) -> Self {
        let original = model.source.clone();
        Self::new(model, original, None)
    }

    pub(super) fn converted(
        model: PreparedModel,
        original: PathBuf,
        artifact: CadArtifact,
    ) -> Self {
        Self::new(model, original, Some(artifact))
    }

    fn new(model: PreparedModel, original: PathBuf, cad: Option<CadArtifact>) -> Self {
        Self {
            model,
            original,
            cad,
            binding: None,
            context: None,
            usd_fingerprint: None,
            cancelled: Cancellation::fresh(),
            prepared_at: Instant::now(),
        }
    }

    pub(super) fn bind(
        &mut self,
        binding: Option<ModelPreparationBinding>,
        context: Option<PreparationContext>,
        cancelled: Cancellation,
    ) {
        self.binding = binding;
        self.context = context;
        self.cancelled = cancelled;
    }

    pub(super) fn set_usd_fingerprint(&mut self, fingerprint: String) {
        self.usd_fingerprint = Some(fingerprint);
    }

    pub(super) fn matches(
        &self,
        binding: Option<&ModelPreparationBinding>,
        original: &Path,
        context: Option<&PreparationContext>,
    ) -> bool {
        self.usable()
            && self.original == original
            && self.binding.as_ref() == binding
            && self.context.as_ref() == context
    }

    pub(super) fn matches_binding(&self, binding: &ModelPreparationBinding) -> bool {
        self.usable() && self.binding.as_ref() == Some(binding)
    }

    pub(super) fn usable(&self) -> bool {
        !self.cancelled.stopped() && self.prepared_at.elapsed() < LEASE_LIFETIME
    }

    pub(super) fn is_unbound(&self) -> bool {
        self.binding.is_none() && self.usable()
    }

    pub(super) fn belongs_to(&self, token: &LocalSelectionToken) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| &binding.source == token)
    }

    /// Called under the existing Project publication lock, before any wrapper
    /// writes. For converted sources compare the original, not the USD path.
    pub(crate) fn revalidate(
        &self,
        original: &Path,
        project_id: usd_project::ProjectId,
        target: &ProjectWriteTarget,
    ) -> Result<(), ProjectWriteError> {
        if !self.usable()
            || self.original != original
            || self.binding.as_ref().is_some_and(|binding| {
                binding.project_id != project_id || &binding.target != target
            })
            || (self.cad.is_some() && self.binding.is_none())
        {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            });
        }
        if let Some(artifact) = &self.cad {
            artifact
                .revalidate(original, &self.cancelled)
                .map_err(|_| ProjectWriteError::ConcurrentChange)?;
        } else if let Some(expected) = &self.usd_fingerprint {
            let actual = crate::project::assets::closure::source_closure_fingerprint(original)
                .map_err(|_| ProjectWriteError::ConcurrentChange)?;
            if &actual != expected {
                return Err(ProjectWriteError::ConcurrentChange);
            }
        }
        if !self.usable() {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            });
        }
        Ok(())
    }

    pub(crate) fn provenance(&self) -> Option<CadProvenance> {
        self.cad.as_ref().map(CadArtifact::provenance)
    }
}
