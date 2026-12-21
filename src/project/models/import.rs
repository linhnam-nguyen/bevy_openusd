//! Backend-only Model importer ports and the USD capability implementation.
//!
//! Importers own source paths and OpenUSD work. Only the owned, source-neutral
//! inspection value is suitable for crossing into a later application route.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use usd_project::{CompositionClassification, CompositionInspection, ModelId, ModelSourceKind};

use crate::project::scene::inspection::inspect_composition;

/// Source-neutral result of inspecting a possible Product Model source.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelImportInspection {
    pub composition: CompositionInspection,
}

/// Backend-owned input to importer preparation.
pub(crate) struct ModelImportRequest {
    pub source: PathBuf,
    pub inspection: ModelImportInspection,
}

/// A prepared opaque Model identity, before a storage wrapper is published.
#[derive(Clone, Debug)]
pub(crate) struct PreparedModel {
    pub id: ModelId,
    pub name: String,
    pub source_kind: ModelSourceKind,
    pub source: PathBuf,
    pub inspection: ModelImportInspection,
}

/// Port implemented by one source-specific Model importer.
pub(crate) trait ModelImporter {
    fn kind(&self) -> ModelSourceKind;
    fn inspect(&self, source: &Path) -> Result<ModelImportInspection>;
    fn prepare(&self, request: ModelImportRequest) -> Result<PreparedModel>;
}

/// USD importer for opaque Model adoption.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UsdModelImporter;

impl ModelImporter for UsdModelImporter {
    fn kind(&self) -> ModelSourceKind {
        ModelSourceKind::Usd
    }

    fn inspect(&self, source: &Path) -> Result<ModelImportInspection> {
        let composition = inspect_composition(source).context("inspect USD Model source")?;
        ensure_model_importable(&composition)?;
        Ok(ModelImportInspection { composition })
    }

    fn prepare(&self, request: ModelImportRequest) -> Result<PreparedModel> {
        ensure!(
            request.source.is_file(),
            "USD Model source disappeared or is not a file"
        );
        ensure_model_importable(&request.inspection.composition)?;
        let revalidated = self.inspect(&request.source)?;
        ensure!(
            revalidated == request.inspection,
            "USD Model source changed after inspection"
        );
        let name = request
            .source
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty())
            .unwrap_or("Imported Model")
            .to_owned();
        Ok(PreparedModel {
            id: ModelId::new_v4(),
            name,
            source_kind: self.kind(),
            source: request.source,
            inspection: revalidated,
        })
    }
}

/// Select the native USD importer or the optional installation-qualified CAD adapter per job.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ModelImporterRegistry {
    usd: UsdModelImporter,
}

impl ModelImporterRegistry {
    pub(super) fn capabilities(&self) -> project_protocol::ModelImporterCapabilities {
        super::cad::capabilities()
    }

    pub(super) fn prepare_source(
        &self,
        source: PathBuf,
        native_binding: bool,
        cancelled: &super::cad::Cancellation,
        preparing: impl FnOnce(),
        validating: impl FnOnce(),
    ) -> Result<super::prepared::PreparedImport, project_protocol::ProjectWriteError> {
        let extension = super::cad::extension(&source).unwrap_or_default();
        if super::cad::is_usd_extension(&extension) {
            let fingerprint = crate::project::assets::closure::source_closure_fingerprint(&source)
                .map_err(|_| filesystem_error())?;
            let inspection = self.usd.inspect(&source).map_err(|_| filesystem_error())?;
            preparing();
            let model = self
                .usd
                .prepare(ModelImportRequest { source, inspection })
                .map_err(|_| filesystem_error())?;
            if crate::project::assets::closure::source_closure_fingerprint(&model.source)
                .map_err(|_| filesystem_error())?
                != fingerprint
            {
                return Err(project_protocol::ProjectWriteError::ConcurrentChange);
            }
            let mut prepared = super::prepared::PreparedImport::usd(model);
            prepared.set_usd_fingerprint(fingerprint);
            Ok(prepared)
        } else if native_binding {
            preparing();
            super::cad::prepare(&source, cancelled, validating)
        } else {
            Err(project_protocol::ProjectWriteError::Invalid {
                code: project_protocol::ProjectWriteErrorCode::CadUnsupportedFormat,
            })
        }
    }

    pub(crate) const fn native_usd_extensions(&self) -> &'static [&'static str] {
        project_protocol::NATIVE_USD_MODEL_EXTENSIONS
    }

    pub(crate) fn importer_for(&self, kind: &ModelSourceKind) -> Option<&dyn ModelImporter> {
        match kind {
            ModelSourceKind::Usd => Some(&self.usd),
            ModelSourceKind::External(_) => None,
        }
    }
}

fn filesystem_error() -> project_protocol::ProjectWriteError {
    project_protocol::ProjectWriteError::Failed {
        code: project_protocol::ProjectWriteErrorCode::FilesystemFailure,
    }
}

fn ensure_model_importable(inspection: &CompositionInspection) -> Result<()> {
    ensure!(
        !matches!(
            inspection.classification,
            CompositionClassification::Unsupported
        ),
        "USD source is not a supported opaque Model candidate"
    );
    ensure!(
        inspection.dependencies.iter().all(|dependency| {
            !matches!(
                dependency.classification,
                usd_project::DependencyClassification::Missing
                    | usd_project::DependencyClassification::Unsupported
            )
        }),
        "USD Model source has unresolved or unsupported dependencies"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/project/models/import_tests.rs"]
mod tests;
