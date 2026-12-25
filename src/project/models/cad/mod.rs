//! Optional administrator-qualified external CAD conversion. The native USD
//! importer remains independent of this adapter.
mod artifact;
mod budget;
mod config;
mod process;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use project_protocol::{ModelImporterCapabilities, ProjectWriteError, ProjectWriteErrorCode};
use usd_project::ModelSourceKind;

use super::import::{ModelImportRequest, ModelImporter, UsdModelImporter};
use super::prepared::PreparedImport;
pub(super) use artifact::{CadArtifact, CadProvenance};
use config::CadConfig;
pub(crate) use process::Cancellation;

use project_protocol::NATIVE_USD_MODEL_EXTENSIONS as USD_EXTENSIONS;

pub(super) fn is_usd_extension(extension: &str) -> bool {
    USD_EXTENSIONS.contains(&extension)
}
pub(super) fn extension(source: &Path) -> Option<String> {
    source.extension()?.to_str().map(str::to_ascii_lowercase)
}

const UNCONFIRMED_PROCESS_REASON: &str = "A previous CAD converter process did not confirm termination. An authorized operator must verify termination and repair retained workspace state before a controlled restart.";
const CAD_BUSY_REASON: &str = "CAD converter verification or conversion is currently in progress. Native USD import remains available.";
const PROBE_MISMATCH_REASON: &str =
    "Installed CAD converter does not match the approved capability record.";

enum ProbeOutcome {
    Qualified(ModelImporterCapabilities),
    Unavailable(&'static str),
    Failed,
    Unconfirmed {
        child: Box<dyn process::ManagedProcess>,
        workspace: Option<tempfile::TempDir>,
    },
}

fn usd_only_report(reason: &str) -> ModelImporterCapabilities {
    ModelImporterCapabilities {
        usd_extensions: USD_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect(),
        cad_extensions: Vec::new(),
        cad_version: None,
        cad_unavailable_reason: Some(reason.to_owned()),
    }
}

pub(super) fn set_managed_config_path(path: Option<PathBuf>) {
    config::set_managed_config_path(path);
}

pub(super) fn capabilities() -> ModelImporterCapabilities {
    static SNAPSHOT: OnceLock<Mutex<Option<(String, ModelImporterCapabilities)>>> = OnceLock::new();
    let cache = SNAPSHOT.get_or_init(|| Mutex::new(None));
    capabilities_with_probe(
        process::CadExecutionAuthority::production(),
        cache,
        CadConfig::snapshot_key(),
        probe_capabilities_with_permit,
    )
}

fn capabilities_with_probe(
    authority: &Arc<process::CadExecutionAuthority>,
    cache: &Mutex<Option<(String, ModelImporterCapabilities)>>,
    snapshot_key: String,
    probe_fn: impl FnOnce(&process::CadExecutionPermit) -> ProbeOutcome,
) -> ModelImporterCapabilities {
    let permit = match authority.try_admit() {
        Ok(permit) => permit,
        Err(process::AdmissionError::Busy) => return usd_only_report(CAD_BUSY_REASON),
        Err(process::AdmissionError::RecoveryBlocked) => {
            if let Ok(mut guard) = cache.lock() {
                *guard = None;
            }
            return usd_only_report(UNCONFIRMED_PROCESS_REASON);
        }
    };
    if let Ok(guard) = cache.lock() {
        if let Some((previous, report)) = guard.as_ref() {
            if previous == &snapshot_key {
                let cached = report.clone();
                drop(guard);
                permit.finish_confirmed();
                return cached;
            }
        }
    }
    // Never hold the snapshot cache mutex across converter verification.
    match probe_fn(&permit) {
        ProbeOutcome::Qualified(report) => {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((snapshot_key, report.clone()));
            }
            permit.finish_confirmed();
            report
        }
        ProbeOutcome::Unavailable(reason) => {
            let report = usd_only_report(reason);
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((snapshot_key, report.clone()));
            }
            permit.finish_confirmed();
            report
        }
        ProbeOutcome::Failed => {
            if let Ok(mut guard) = cache.lock() {
                *guard = None;
            }
            permit.finish_confirmed();
            usd_only_report(PROBE_MISMATCH_REASON)
        }
        ProbeOutcome::Unconfirmed { child, workspace } => {
            if let Ok(mut guard) = cache.lock() {
                *guard = None;
            }
            permit.retain_and_block(child, workspace, None);
            usd_only_report(UNCONFIRMED_PROCESS_REASON)
        }
    }
}

fn probe_capabilities_with_permit(permit: &process::CadExecutionPermit) -> ProbeOutcome {
    let config = match CadConfig::load() {
        Ok(Some(config)) => config,
        Ok(None) => {
            return ProbeOutcome::Unavailable(
                "No administrator-qualified CAD importer is configured.",
            );
        }
        Err(_) => {
            return ProbeOutcome::Unavailable("CAD importer configuration is invalid.");
        }
    };
    let Ok(workspace) = tempfile::tempdir() else {
        return ProbeOutcome::Failed;
    };
    match config.verify(permit, workspace.path(), &Cancellation::fresh()) {
        Ok(()) => ProbeOutcome::Qualified(ModelImporterCapabilities {
            usd_extensions: USD_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect(),
            cad_extensions: config.formats.keys().cloned().collect(),
            cad_version: Some(config.converter_version),
            cad_unavailable_reason: None,
        }),
        Err(process::ProbeError::UnconfirmedTermination { child, .. }) => {
            ProbeOutcome::Unconfirmed {
                child,
                workspace: Some(workspace),
            }
        }
        Err(process::ProbeError::Failed) => ProbeOutcome::Failed,
    }
}

pub(super) fn prepare(
    source: &Path,
    cancelled: &Cancellation,
    validating: impl FnOnce(),
) -> Result<PreparedImport, ProjectWriteError> {
    use ProjectWriteErrorCode::*;
    let permit = process::CadExecutionAuthority::production()
        .try_admit()
        .map_err(|err| match err {
            process::AdmissionError::Busy => failed(Busy),
            process::AdmissionError::RecoveryBlocked => failed(CadImporterUnavailable),
        })?;
    let extension = extension(source).ok_or_else(|| invalid(CadUnsupportedFormat))?;
    let config = CadConfig::load()
        .map_err(|_| invalid(CadInvalidConfiguration))?
        .ok_or_else(|| invalid(CadImporterUnavailable))?;
    let profile = config
        .formats
        .get(&extension)
        .ok_or_else(|| invalid(CadUnsupportedFormat))?;
    let artifact = artifact::convert(
        source, &extension, &config, profile, cancelled, validating, permit,
    )?;
    let importer = UsdModelImporter;
    let inspection = importer
        .inspect(artifact.candidate())
        .map_err(|_| failed(CadInvalidOutput))?;
    let mut model = importer
        .prepare(ModelImportRequest {
            source: artifact.candidate().to_owned(),
            inspection,
        })
        .map_err(|_| failed(CadInvalidOutput))?;
    model.name = source
        .file_stem()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Imported CAD Model")
        .to_owned();
    model.source_kind = ModelSourceKind::External(format!("cad:{extension}"));
    Ok(PreparedImport::converted(
        model,
        source.to_owned(),
        artifact,
    ))
}

fn invalid(code: ProjectWriteErrorCode) -> ProjectWriteError {
    ProjectWriteError::Invalid { code }
}
fn failed(code: ProjectWriteErrorCode) -> ProjectWriteError {
    ProjectWriteError::Failed { code }
}
