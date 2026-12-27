//! The prepared canonical USD closure and original CAD source are distinct.
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use project_protocol::{ProjectWriteError, ProjectWriteErrorCode};
use serde::Serialize;

use super::budget::WorkspaceBudget;
use super::{
    config::{Argument, CadConfig, FormatProfile},
    failed,
    process::{self, Cancellation},
};
use crate::project::assets::closure::{
    ConfinedResolver, collect_owned_usda_layers, discover_with_resolver,
    materialize_canonical_source_closure_checked,
};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CadProvenance {
    source_format: String,
    source_filename: String,
    converter_output_blake3: String,
    published_closure_blake3: Option<String>,
    source_blake3: String,
    converter: &'static str,
    converter_version: String,
    options: Vec<Argument>,
    canonical_closure_blake3: String,
    imported_at_unix_seconds: u64,
    baseline_recoverability: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engineering_profile: Option<usd_project::EngineeringProfileProvenance>,
}

pub(crate) struct CadArtifact {
    // The lease owns intermediate, staged source and prepared closure. It is
    // dropped on cancellation, supersession, expiry, failure or publication.
    _workspace: tempfile::TempDir,
    _budget: WorkspaceBudget,
    candidate: PathBuf,
    max_input_bytes: u64,
    max_output_bytes: u64,
    provenance: CadProvenance,
}

impl CadProvenance {
    pub(crate) fn engineering_profile(&self) -> Option<&usd_project::EngineeringProfileProvenance> {
        self.engineering_profile.as_ref()
    }

    pub(crate) fn stage_canonical(
        &self,
        root: &Path,
        destination: &Path,
    ) -> Result<(String, Self)> {
        let directory = root
            .parent()
            .ok_or_else(|| anyhow::anyhow!("missing canonical directory"))?;
        let cancellation = Cancellation::fresh();
        let limit = 128 * 1024_u64.pow(3);
        ensure!(
            !destination.exists(),
            "publication directory already exists"
        );
        fs::create_dir_all(destination)?;
        for file in process::check_tree(directory, limit)? {
            let relative = file.strip_prefix(directory)?;
            let target = destination.join(relative);
            fs::create_dir_all(
                target
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("missing asset parent"))?,
            )?;
            process::stage_source(&file, &target, limit, &cancellation)?;
        }
        let filename = root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid canonical filename"))?;
        let fingerprint = canonical_fingerprint(&destination.join(filename), limit, &cancellation)?;
        ensure!(
            fingerprint == self.canonical_closure_blake3,
            "staged CAD closure differs from prepared closure"
        );
        let mut published = self.clone();
        published.published_closure_blake3 = Some(fingerprint);
        Ok((filename.to_owned(), published))
    }
}

impl CadArtifact {
    pub(crate) fn candidate(&self) -> &Path {
        &self.candidate
    }

    pub(crate) fn provenance(&self) -> CadProvenance {
        let mut provenance = self.provenance.clone();
        provenance.imported_at_unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        provenance
    }

    pub(crate) fn revalidate(&self, original: &Path, cancelled: &Cancellation) -> Result<()> {
        ensure!(
            process::fingerprint(original, self.max_input_bytes, cancelled)?
                == self.provenance.source_blake3,
            "original CAD source changed"
        );
        ensure!(
            canonical_fingerprint(&self.candidate, self.max_output_bytes, cancelled)?
                == self.provenance.canonical_closure_blake3,
            "prepared CAD closure changed"
        );
        Ok(())
    }
}

pub(super) fn convert(
    source: &Path,
    extension: &str,
    config: &CadConfig,
    profile: &FormatProfile,
    cancelled: &Cancellation,
    validating: impl FnOnce(),
    permit: process::CadExecutionPermit,
) -> Result<CadArtifact, ProjectWriteError> {
    use ProjectWriteErrorCode::*;
    let profiles = usd_semantic::ProfileRegistry::load_latest_installed().map_err(|error| {
        log::warn!("failed to load installed engineering import profiles: {error:#}");
        failed(CadInvalidConfiguration)
    })?;
    let workspace_limit =
        super::budget::checked_reservation_bytes(config.max_input_bytes, config.max_output_bytes)
            .map_err(|_| failed(CadInvalidConfiguration))?;
    let mut budget = WorkspaceBudget::reserve(workspace_limit).map_err(|_| failed(Busy))?;
    let workspace = tempfile::Builder::new()
        .prefix("nemeton-cad-")
        .tempdir()
        .map_err(|_| failed(FilesystemFailure))?;
    if let Err(error) = config.verify(&permit, workspace.path(), cancelled) {
        return Err(match error {
            process::ProbeError::UnconfirmedTermination { code, child } => {
                permit.retain_and_block(child, Some(workspace), Some(budget));
                failed(code)
            }
            process::ProbeError::Failed => failed(if process::stopped(cancelled) {
                CadCancelled
            } else {
                CadImporterUnavailable
            }),
        });
    }
    let input_directory = workspace.path().join("input");
    fs::create_dir(&input_directory).map_err(|_| failed(FilesystemFailure))?;
    let filename = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failed(CadUnsupportedFormat))?;
    let staged = input_directory.join(filename);
    let source_hash = process::stage_source(source, &staged, config.max_input_bytes, cancelled)
        .map_err(|_| {
            failed(if process::stopped(cancelled) {
                CadCancelled
            } else {
                SourceChanged
            })
        })?;
    let output_directory = workspace.path().join("output");
    fs::create_dir(&output_directory).map_err(|_| failed(FilesystemFailure))?;
    let output = output_directory.join("model.usdc");
    if let Err(error) = process::run_conversion(
        &permit,
        &config.executable,
        config.invocation_prefix(),
        workspace.path(),
        &output_directory,
        &profile.arguments(&staged, &output),
        Duration::from_secs(config.timeout_seconds),
        workspace_limit,
        config.max_output_bytes,
        cancelled,
    ) {
        return Err(match error {
            process::ProcessRunError::Terminated(code) => failed(code),
            process::ProcessRunError::UnconfirmedTermination { code, child } => {
                permit.retain_and_block(child, Some(workspace), Some(budget));
                failed(code)
            }
        });
    }
    // All converter child processes have confirmed termination.
    permit.finish_confirmed();
    if process::stopped(cancelled) {
        return Err(failed(CadCancelled));
    }
    validating();
    validate_output(&output, &output_directory, config.max_output_bytes)
        .map_err(|_| failed(CadInvalidOutput))?;
    let canonical = workspace.path().join("canonical");
    let converter_output_hash =
        tree_fingerprint(&output_directory, config.max_output_bytes, cancelled)
            .map_err(|_| failed(CadInvalidOutput))?;
    let mut check = || -> Result<()> {
        ensure!(
            !process::stopped(cancelled),
            "CAD preparation cancelled or expired"
        );
        process::tree_bytes(workspace.path(), workspace_limit)?;
        if canonical.exists() {
            process::tree_bytes(&canonical, config.max_output_bytes)?;
        }
        Ok(())
    };
    let name = materialize_canonical_source_closure_checked(&output, &canonical, &mut check)
        .map_err(|_| {
            failed(if process::stopped(cancelled) {
                CadCancelled
            } else {
                CadInvalidOutput
            })
        })?;
    let candidate = canonical.join(name);
    if process::stopped(cancelled) {
        return Err(failed(CadCancelled));
    }
    let engineering_profile = match enrich_canonical_candidate(
        &canonical,
        &candidate,
        &format!("cad:{source_hash}"),
        Some(extension),
        &profiles,
    ) {
        Ok(provenance) => provenance,
        Err(error) => {
            log::warn!("CAD engineering identity enrichment failed: {error:#}");
            return Err(failed(CadInvalidOutput));
        }
    };
    let canonical_hash = canonical_fingerprint(&candidate, config.max_output_bytes, cancelled)
        .map_err(|_| {
            failed(if process::stopped(cancelled) {
                CadCancelled
            } else {
                CadInvalidOutput
            })
        })?;
    if process::fingerprint(source, config.max_input_bytes, cancelled)
        .ok()
        .as_deref()
        != Some(source_hash.as_str())
    {
        return Err(failed(if process::stopped(cancelled) {
            CadCancelled
        } else {
            SourceChanged
        }));
    }
    fs::remove_dir_all(&input_directory).map_err(|_| failed(FilesystemFailure))?;
    fs::remove_dir_all(&output_directory).map_err(|_| failed(FilesystemFailure))?;
    let retained = process::tree_bytes(workspace.path(), workspace_limit)
        .map_err(|_| failed(CadInvalidOutput))?;
    budget.shrink(retained);
    Ok(CadArtifact {
        _workspace: workspace,
        _budget: budget,
        candidate,
        max_input_bytes: config.max_input_bytes,
        max_output_bytes: config.max_output_bytes,
        provenance: CadProvenance {
            source_format: extension.to_owned(),
            source_filename: filename.to_owned(),
            source_blake3: source_hash,
            converter_output_blake3: converter_output_hash,
            published_closure_blake3: None,
            converter: "usd-convert-cad",
            converter_version: config.converter_version.clone(),
            options: profile.arguments.clone(),
            canonical_closure_blake3: canonical_hash,
            imported_at_unix_seconds: 0,
            baseline_recoverability: "unavailable",
            engineering_profile,
        },
    })
}

fn enrich_canonical_candidate(
    directory: &Path,
    root: &Path,
    source_scope_id: &str,
    source_extension: Option<&str>,
    profiles: &usd_semantic::ProfileRegistry,
) -> Result<Option<usd_project::EngineeringProfileProvenance>> {
    let owned_layers = collect_owned_usda_layers(directory, root)?;
    let source_scope = usd_model::SourceDocumentScope::try_new(source_scope_id)?;
    match usd_semantic::enrich_canonical_closure(
        directory,
        &owned_layers,
        &source_scope,
        source_extension,
        profiles,
    )? {
        usd_semantic::EnrichmentOutcome::GenericUnmatched => Ok(None),
        usd_semantic::EnrichmentOutcome::Enriched(report) => {
            if let Some(first) = report.unqualified_diagnostics.first() {
                log::warn!(
                    "CAD engineering identity enrichment for profile '{}' skipped {} unqualified attribute(s); first: {:?}",
                    report.profile_id,
                    report.unqualified_diagnostics.len(),
                    first,
                );
            }
            if !report.normalized_parents.is_empty() || !report.normalization_diagnostics.is_empty()
            {
                log::debug!(
                    "CAD canonical normalization for profile '{}' reordered {} parent(s) and preserved {} skipped parent(s)",
                    report.profile_id,
                    report.normalized_parents.len(),
                    report.normalization_diagnostics.len(),
                );
            }
            Ok(Some(usd_project::EngineeringProfileProvenance {
                profile_id: report.profile_id,
                profile_version: report.profile_version,
                profile_hash: report.profile_hash.to_hex(),
                source_system: report.source_system,
                enriched_instance_count: report.enriched_prims.len() as u64,
                derived_type_count: report.derived_types.len() as u64,
                normalization_recipe_hash: Some(report.normalization_recipe_hash.to_hex()),
                previous_profiles: Vec::new(),
            }))
        }
    }
}

fn validate_output(root: &Path, directory: &Path, max_bytes: u64) -> Result<()> {
    let files = process::check_tree(directory, max_bytes)?;
    let mut magic = [0_u8; 8];
    fs::File::open(root)?.read_exact(&mut magic)?;
    ensure!(&magic == b"PXR-USDC", "converter did not produce USDC");
    let report = confined_discovery(directory, root)?;
    ensure!(
        report.optional_unresolved.is_empty(),
        "unresolved optional CAD assets"
    );
    let expected: BTreeSet<_> = report
        .layers
        .iter()
        .chain(&report.non_layer_assets)
        .chain(std::iter::once(&report.root_asset))
        .cloned()
        .collect();
    let actual: BTreeSet<_> = files
        .iter()
        .map(fs::canonicalize)
        .collect::<std::io::Result<_>>()?;
    ensure!(
        actual == expected,
        "converter output contains unexpected or unlocalized files"
    );
    Ok(())
}

fn canonical_fingerprint(root: &Path, max_bytes: u64, cancelled: &Cancellation) -> Result<String> {
    let directory = root
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing prepared directory"))?;
    process::check_tree(directory, max_bytes)?;
    let report = confined_discovery(directory, root)?;
    ensure!(
        report.optional_unresolved.is_empty(),
        "unresolved optional CAD assets"
    );
    for layer in report
        .layers
        .iter()
        .chain(std::iter::once(&report.root_asset))
    {
        ensure!(
            layer.extension().and_then(|e| e.to_str()) == Some("usda"),
            "noncanonical CAD layer"
        );
        let mut magic = [0_u8; 5];
        fs::File::open(layer)?.read_exact(&mut magic)?;
        ensure!(&magic == b"#usda", "CAD layer is not ASCII USD");
    }
    tree_fingerprint(directory, max_bytes, cancelled)
}

fn confined_discovery(
    directory: &Path,
    root: &Path,
) -> Result<crate::project::assets::closure::LocalizedDependencyReport> {
    let resolver = Arc::new(ConfinedResolver::new(directory)?);
    let canonical_root = root.canonicalize()?;
    let report = discover_with_resolver(&canonical_root, resolver)?;
    ensure!(
        report.unresolved.is_empty() && report.optional_unresolved.is_empty(),
        "CAD closure contains unresolved assets"
    );
    let directory = directory.canonicalize()?;
    ensure!(
        report
            .layers
            .iter()
            .chain(&report.non_layer_assets)
            .chain(std::iter::once(&report.root_asset))
            .all(|path| path.starts_with(&directory)),
        "CAD closure escapes workspace"
    );
    Ok(report)
}

fn tree_fingerprint(directory: &Path, max_bytes: u64, cancelled: &Cancellation) -> Result<String> {
    let mut files = process::check_tree(directory, max_bytes)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"Nemeton CAD prepared closure v1\0");
    for file in files {
        let logical = file
            .strip_prefix(directory)?
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid asset name"))?
            .replace('\\', "/");
        hasher.update(&(logical.len() as u64).to_le_bytes());
        hasher.update(logical.as_bytes());
        hasher.update(process::fingerprint(&file, max_bytes, cancelled)?.as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/models/cad_artifact_tests.rs"]
mod tests;
