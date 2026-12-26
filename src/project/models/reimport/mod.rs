//! Identity-aware three-way Model reimport planning and atomic confirmation.
//!
//! Planning (`plan_model_reimport`) is strictly read-only and computes a
//! deterministic approval binding, semantic comparisons, and explicit conflict
//! items between `Base` (retained immutable Git source snapshot), `Ours`
//! (canonical working-tree closure plus live unsaved revision guard), and
//! `Theirs` (newly staged and profile-enriched incoming source).
//!
//! Confirmation (`confirm_model_reimport`) revalidates the binding under the
//! Project publication lock, validates the merged canonical closure, retains
//! unmerged `Theirs` as an immutable Git source snapshot without creating a
//! normal Git commit, and atomically publishes the merged closure and v3
//! manifest association.

mod confirm;
mod merge_layer;
mod plan;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::sdf::{FieldKey, Layer};
use openusd::usd::Stage;
use openusd::vt::Value;
use project_protocol::{
    PROJECT_REIMPORT_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
    ReimportApprovalBinding,
};
use tempfile::TempDir;
use usd_git::GitRepository as _;
use usd_model::{DerivedSemanticIndex, HashDigest, SourceDocumentScope};
use usd_project::{
    EngineeringProfileProvenance, ModelId, ModelManifestEntry, ModelSourceKind, ProjectId,
    ValidatedProjectManifest,
};
use usd_semantic::{
    DerivedExtractionInput, EnrichmentError, ProfileRegistry, SemanticConfig,
    ValidatedEngineeringProfile, extract_derived_index,
};

use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::cad;
use crate::project::models::import::{ModelImporter as _, UsdModelImporter};
use crate::project::models::wrapper::{
    closure_directory_fingerprint, stage_and_enrich_native_usd_closure,
};
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;

pub(crate) use confirm::confirm_model_reimport;
pub(crate) use plan::plan_model_reimport;

pub(super) struct ReimportContext {
    pub(super) project_root: PathBuf,
    pub(super) manifest: ValidatedProjectManifest,
    pub(super) model_entry: ModelManifestEntry,
    pub(super) ours_dir: PathBuf,
    pub(super) ours_entrypoint: String,
    pub(super) manifest_fingerprint: String,
    pub(super) ours_fingerprint: String,
    pub(super) ours_live_revisions: BTreeMap<String, u64>,
    pub(super) has_unsaved_live_edits: bool,
    pub(super) branch: Option<String>,
    pub(super) head_commit_id: Option<String>,
    pub(super) index_fingerprint: String,
    pub(super) index_has_conflicts: bool,
    pub(super) repository: usd_git::Repository,
}

pub(super) struct PreparedTheirs {
    _temp_dir: TempDir,
    pub(super) dir_path: PathBuf,
    pub(super) entrypoint_name: String,
    pub(super) fingerprint: String,
    pub(super) engineering_profile: Option<EngineeringProfileProvenance>,
    pub(super) source_extension: Option<String>,
}

pub(super) enum TheirsPreparation {
    Prepared(PreparedTheirs),
    Blocked {
        code: ProjectWriteErrorCode,
        reason: String,
    },
}

pub(super) fn validate_protocol_version(actual: u16) -> Result<(), ProjectWriteError> {
    if actual != PROJECT_REIMPORT_PROTOCOL_VERSION {
        return Err(ProjectWriteError::UnsupportedProtocolVersion {
            expected: PROJECT_REIMPORT_PROTOCOL_VERSION,
            actual,
        });
    }
    Ok(())
}

pub(super) fn capture_reimport_context(
    service: &ProjectApplicationService,
    project_id: ProjectId,
    model_id: ModelId,
) -> Result<ReimportContext, ProjectWriteError> {
    let entry = service
        .registry
        .get(project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectNotFound,
        })?;
    let project_root = entry.repository_locator().to_path_buf();
    let manifest = ManifestStore::read_current_canonical(&project_root).map_err(|_| {
        ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        }
    })?;
    if manifest.raw().project_id != entry.content_project_id() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }
    let model_entry = manifest
        .model(model_id)
        .cloned()
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        })?;

    let repository =
        usd_git::Repository::open(&project_root).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;
    let branch = repository
        .current_branch()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;
    let head_commit_id = repository
        .head()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?
        .map(|revision| revision.id().as_str().to_owned());
    let index_snapshot = repository
        .index_snapshot()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;

    let manifest_bytes =
        fs::read(manifest_path(&project_root)).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;
    let manifest_fingerprint = blake3::hash(&manifest_bytes).to_hex().to_string();

    let layout = ProjectStorageLayout::new(&project_root);
    let ours_dir = layout.canonical_model_import_dir(model_id);
    if !ours_dir.is_dir() {
        return Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        });
    }
    let ours_fingerprint =
        closure_directory_fingerprint(&ours_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let ours_entrypoint = resolve_model_entrypoint(&project_root, &model_entry, &ours_dir)
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;

    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let mut ours_live_revisions = BTreeMap::new();
    let mut has_unsaved_live_edits = false;
    if let Some(summary) = runtime_authority.inspect_live_state(&project_root, project_id)? {
        has_unsaved_live_edits = summary.has_unsaved_edits;
        ours_live_revisions.insert(summary.scene_id.to_string(), summary.live_revision.0);
    }

    let index_has_conflicts = index_snapshot.has_conflicts();
    Ok(ReimportContext {
        project_root,
        manifest,
        model_entry,
        ours_dir,
        ours_entrypoint,
        manifest_fingerprint,
        ours_fingerprint,
        ours_live_revisions,
        has_unsaved_live_edits,
        branch,
        head_commit_id,
        index_fingerprint: index_snapshot.fingerprint,
        index_has_conflicts,
        repository,
    })
}

pub(super) fn resolve_model_entrypoint(
    project_root: &Path,
    model_entry: &ModelManifestEntry,
    ours_dir: &Path,
) -> Result<String> {
    let layout = ProjectStorageLayout::new(project_root);
    let wrapper_path = layout.canonical_model_wrapper_path(model_entry);
    if wrapper_path.is_file()
        && let Some(wrapper_str) = wrapper_path.to_str()
        && let Ok(layer) = Layer::open(wrapper_str)
        && let Some(entrypoint) = extract_entrypoint_from_wrapper(&layer, &wrapper_path, ours_dir)
    {
        return Ok(entrypoint);
    }

    if ours_dir.join("model.usda").is_file() {
        return Ok("model.usda".to_owned());
    }
    let mut entries: Vec<String> = fs::read_dir(ours_dir)
        .with_context(|| format!("read canonical Model import dir {}", ours_dir.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| {
            Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("usda")
                        || ext.eq_ignore_ascii_case("usd")
                        || ext.eq_ignore_ascii_case("usdc")
                        || ext.eq_ignore_ascii_case("usdz")
                })
        })
        .collect();
    entries.sort();
    entries
        .into_iter()
        .next()
        .context("canonical Model import directory has no USD entrypoint")
}

fn extract_entrypoint_from_wrapper(
    layer: &Layer,
    wrapper_path: &Path,
    ours_dir: &Path,
) -> Option<String> {
    let data = layer.data();
    let wrapper_dir = wrapper_path.parent()?;
    let canonical_ours = fs::canonicalize(ours_dir).ok()?;
    for spec_path in data.spec_paths() {
        let Ok(Some(value)) = data.try_field(&spec_path, FieldKey::References.as_str()) else {
            continue;
        };
        let Value::ReferenceListOp(list_op) = value.as_ref() else {
            continue;
        };
        for reference in list_op.iter() {
            if reference.asset_path.is_empty() {
                continue;
            }
            let resolved = wrapper_dir.join(&reference.asset_path);
            let Ok(canonical_target) = fs::canonicalize(&resolved) else {
                continue;
            };
            if let Ok(relative) = canonical_target.strip_prefix(&canonical_ours)
                && let Some(rel_str) = relative.to_str()
            {
                return Some(rel_str.replace('\\', "/"));
            }
        }
    }
    None
}

pub(super) fn prepare_theirs_closure(
    model_entry: &ModelManifestEntry,
    ours_entrypoint: &str,
    source_path: &Path,
    profiles: &ProfileRegistry,
) -> Result<TheirsPreparation, ProjectWriteError> {
    let metadata = match fs::symlink_metadata(source_path) {
        Ok(meta) => meta,
        Err(_) => {
            return Ok(TheirsPreparation::Blocked {
                code: ProjectWriteErrorCode::InvalidSelection,
                reason: "Selected reimport source file does not exist or is unreadable.".to_owned(),
            });
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(TheirsPreparation::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            reason: "Selected reimport source must be a regular non-symlink file.".to_owned(),
        });
    }

    let source_extension = cad::extension(source_path);
    let Some(ext) = source_extension.as_deref() else {
        return Ok(TheirsPreparation::Blocked {
            code: ProjectWriteErrorCode::SourceDocumentMismatch,
            reason: "Selected reimport source has no recognized file extension.".to_owned(),
        });
    };

    match &model_entry.source_kind {
        ModelSourceKind::Usd => {
            if !cad::is_usd_extension(ext) {
                return Ok(TheirsPreparation::Blocked {
                    code: ProjectWriteErrorCode::SourceDocumentMismatch,
                    reason: format!(
                        "Model '{}' expects a native USD source, but received '.{ext}'.",
                        model_entry.display_name
                    ),
                });
            }
            let existing_is_usdz = Path::new(ours_entrypoint)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("usdz"));
            let incoming_is_usdz = ext.eq_ignore_ascii_case("usdz");
            if existing_is_usdz != incoming_is_usdz {
                return Ok(TheirsPreparation::Blocked {
                    code: ProjectWriteErrorCode::SourceDocumentMismatch,
                    reason: "Reimporting between packaged .usdz and unpacked USD layers is not supported."
                        .to_owned(),
                });
            }
            prepare_native_usd_theirs(
                model_entry,
                ours_entrypoint,
                source_path,
                source_extension,
                profiles,
            )
        }
        ModelSourceKind::External(kind) => {
            let Some(expected_ext) = kind.strip_prefix("cad:") else {
                return Ok(TheirsPreparation::Blocked {
                    code: ProjectWriteErrorCode::SourceDocumentMismatch,
                    reason: format!(
                        "Unsupported external Model source kind '{kind}' for reimport."
                    ),
                });
            };
            if !ext.eq_ignore_ascii_case(expected_ext) {
                return Ok(TheirsPreparation::Blocked {
                    code: ProjectWriteErrorCode::SourceDocumentMismatch,
                    reason: format!(
                        "Model '{}' expects a '.{expected_ext}' CAD source, but received '.{ext}'.",
                        model_entry.display_name
                    ),
                });
            }
            prepare_cad_theirs(source_path, source_extension)
        }
    }
}

fn prepare_native_usd_theirs(
    model_entry: &ModelManifestEntry,
    ours_entrypoint: &str,
    source_path: &Path,
    source_extension: Option<String>,
    profiles: &ProfileRegistry,
) -> Result<TheirsPreparation, ProjectWriteError> {
    let importer = UsdModelImporter;
    let inspection = match importer.inspect(source_path) {
        Ok(inspection) => inspection,
        Err(error) => {
            return Ok(TheirsPreparation::Blocked {
                code: ProjectWriteErrorCode::SourceDocumentMismatch,
                reason: format!("Incoming USD source failed validation: {error:#}"),
            });
        }
    };

    let temp_dir = tempfile::Builder::new()
        .prefix("nemeton-reimport-theirs-")
        .tempdir()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let stage_dir = temp_dir.path().join("closure");

    let staged = match stage_and_enrich_native_usd_closure(
        source_path,
        &stage_dir,
        model_entry.id,
        !inspection.composition.dependencies.is_empty(),
        Some(ours_entrypoint),
        profiles,
    ) {
        Ok(staged) => staged,
        Err(error) => {
            if let Some(enrichment_error) = error.downcast_ref::<EnrichmentError>() {
                return Ok(match enrichment_error {
                    EnrichmentError::BlockingConflicts { .. } => TheirsPreparation::Blocked {
                        code: ProjectWriteErrorCode::ReimportConflict,
                        reason: format!(
                            "Incoming source contains duplicate or conflicting engineering identities: {enrichment_error}"
                        ),
                    },
                    EnrichmentError::MixedProfileLayers { .. }
                    | EnrichmentError::InvalidLayerStructure { .. }
                    | EnrichmentError::UnsupportedLayerFormat { .. } => {
                        TheirsPreparation::Blocked {
                            code: ProjectWriteErrorCode::SourceDocumentMismatch,
                            reason: format!(
                                "Incoming source structure could not be canonically enriched: {enrichment_error}"
                            ),
                        }
                    }
                    _ => TheirsPreparation::Blocked {
                        code: ProjectWriteErrorCode::CompositionValidationFailed,
                        reason: format!("Incoming source enrichment failed: {enrichment_error}"),
                    },
                });
            }
            return Ok(TheirsPreparation::Blocked {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
                reason: format!("Failed to stage incoming USD closure: {error:#}"),
            });
        }
    };

    let fingerprint =
        closure_directory_fingerprint(&stage_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    Ok(TheirsPreparation::Prepared(PreparedTheirs {
        _temp_dir: temp_dir,
        dir_path: stage_dir,
        entrypoint_name: staged.entrypoint_name,
        fingerprint,
        engineering_profile: staged.engineering_profile,
        source_extension,
    }))
}

fn prepare_cad_theirs(
    source_path: &Path,
    source_extension: Option<String>,
) -> Result<TheirsPreparation, ProjectWriteError> {
    let prepared = match cad::prepare(source_path, &cad::Cancellation::fresh(), || {}) {
        Ok(prepared) => prepared,
        Err(ProjectWriteError::Invalid { code } | ProjectWriteError::Failed { code }) => {
            return Ok(TheirsPreparation::Blocked {
                code,
                reason: format!("CAD conversion failed for incoming source ({code:?})."),
            });
        }
        Err(other) => return Err(other),
    };
    let Some(provenance) = prepared.provenance() else {
        return Ok(TheirsPreparation::Blocked {
            code: ProjectWriteErrorCode::CadInvalidOutput,
            reason: "CAD conversion did not produce canonical provenance.".to_owned(),
        });
    };
    let temp_dir = tempfile::Builder::new()
        .prefix("nemeton-reimport-cad-")
        .tempdir()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let stage_dir = temp_dir.path().join("closure");
    let (entrypoint_name, final_provenance) = provenance
        .stage_canonical(&prepared.model.source, &stage_dir)
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::CadInvalidOutput,
        })?;
    let engineering_profile = final_provenance.engineering_profile().cloned();
    let mut provenance_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stage_dir.join(".nemeton-cad-import.json"))
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    serde_json::to_writer_pretty(&mut provenance_file, &final_provenance).map_err(|_| {
        ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        }
    })?;
    provenance_file
        .write_all(b"\n")
        .and_then(|()| provenance_file.sync_all())
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let fingerprint =
        closure_directory_fingerprint(&stage_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    Ok(TheirsPreparation::Prepared(PreparedTheirs {
        _temp_dir: temp_dir,
        dir_path: stage_dir,
        entrypoint_name,
        fingerprint,
        engineering_profile,
        source_extension,
    }))
}

pub(super) fn resolve_common_profile<'a>(
    profiles: &'a ProfileRegistry,
    candidates: &[(&Path, &str)],
    source_extension: Option<&str>,
) -> Option<&'a ValidatedEngineeringProfile> {
    for (dir, entrypoint) in candidates {
        let layer_path = dir.join(entrypoint);
        if !layer_path.is_file() {
            continue;
        }
        if layer_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("usdz"))
        {
            continue;
        }
        if let Ok(Some(matched)) = profiles.matches_layer_file(&layer_path, source_extension) {
            return Some(matched);
        }
    }
    None
}

pub(super) fn extract_closure_derived_index(
    closure_dir: &Path,
    entrypoint_name: &str,
    model_id: ModelId,
    closure_fingerprint: &str,
    revision_id: &str,
    is_dirty_working: bool,
    common_profile: Option<&ValidatedEngineeringProfile>,
    config: &SemanticConfig,
) -> Result<DerivedSemanticIndex> {
    let entrypoint = closure_dir.join(entrypoint_name);
    let entrypoint_str = entrypoint
        .to_str()
        .context("Model closure entrypoint path must be valid UTF-8")?;
    let stage = Stage::open(entrypoint_str)
        .with_context(|| format!("open Model closure stage {}", entrypoint.display()))?;
    ensure!(
        stage.composition_errors().is_empty(),
        "Model closure stage '{}' has composition errors: {:?}",
        entrypoint.display(),
        stage.composition_errors()
    );
    let source_scope = SourceDocumentScope::try_new(format!("model:{model_id}"))
        .context("construct Model source document scope")?;
    let source_proof_hash =
        HashDigest::from_hex(closure_fingerprint).context("parse closure fingerprint digest")?;
    let input = DerivedExtractionInput {
        source_scope,
        source_proof_hash,
        revision_id: revision_id.to_owned(),
        is_dirty_working,
        profile: common_profile,
        logical_root_dir: Some(closure_dir.to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    extract_derived_index(&stage, &input, config)
}

pub(super) fn check_derived_identity_collisions(
    base: &DerivedSemanticIndex,
    ours: &DerivedSemanticIndex,
    theirs: &DerivedSemanticIndex,
) -> Option<String> {
    if base.has_identity_collisions() {
        return Some(
            "Retained source baseline contains duplicate engineering identities.".to_owned(),
        );
    }
    if ours.has_identity_collisions() {
        return Some(
            "Local Model working tree contains duplicate engineering identities.".to_owned(),
        );
    }
    if theirs.has_identity_collisions() {
        return Some("Incoming source contains duplicate engineering identities.".to_owned());
    }
    None
}

pub(super) fn build_approval_binding(
    project_id: ProjectId,
    context: &ReimportContext,
    base_snapshot_id: Option<String>,
    theirs_fingerprint: String,
    profile_hash: Option<String>,
) -> ReimportApprovalBinding {
    ReimportApprovalBinding {
        project_id,
        model_id: context.model_entry.id,
        branch: context.branch.clone(),
        head_commit_id: context.head_commit_id.clone(),
        index_fingerprint: context.index_fingerprint.clone(),
        base_snapshot_id,
        ours_fingerprint: context.ours_fingerprint.clone(),
        ours_live_revisions: context.ours_live_revisions.clone(),
        theirs_fingerprint,
        profile_hash,
        manifest_fingerprint: context.manifest_fingerprint.clone(),
    }
}
