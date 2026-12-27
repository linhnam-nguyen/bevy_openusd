//! Stable USDHub Model wrappers.
//!
//! A wrapper owns the Project Model identity and contains one opaque source
//! reference. It does not turn composed source dependencies into additional
//! Project Models or flatten the source Stage.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use usd_project::{
    EngineeringProfileProvenance, ModelId, ModelManifestEntry, ProjectManifestV1, ProjectRoot,
    SceneId, SceneMember, SceneMemberTarget, ScenePlacementTransform, SourceBaselineAssociation,
    StorageKey,
};
use uuid::Uuid;

use super::{
    cad::CadProvenance,
    import::{ModelImporter, UsdModelImporter},
};
use crate::project::{
    assets::closure::{
        collect_owned_usda_layers, materialize_canonical_source_closure_with_default_resolver,
        materialize_source_closure,
    },
    catalog::manifest_store::ManifestStore,
    scene::{adoption::authoring as adoption_authoring, authoring as scene_authoring},
    storage::ProjectStorageLayout,
};

mod authoring;

const PROJECT_METADATA_DIRECTORY: &str = ".usdhub";
const TRANSACTIONS_DIRECTORY: &str = ".transactions";
const MODELS_DIRECTORY: &str = "models";
const MODEL_ROOT_PRIM: &str = "ModelRoot";
const SOURCE_PRIM: &str = "Source";
const MODEL_ID_METADATA: &str = "usdhub:modelId";
const SCHEMA_VERSION_METADATA: &str = "usdhub:schemaVersion";
const MODEL_SCHEMA_VERSION: i32 = 1;
const REFERENCES_FIELD: &str = "references";

pub(crate) fn model_wrapper_path(project_root: &Path, model_id: usd_project::ModelId) -> PathBuf {
    let layout = ProjectStorageLayout::new(project_root);
    if let Ok(manifest) = ManifestStore::read_validated(project_root)
        && let Some(model) = manifest.model(model_id)
    {
        let canonical = layout.canonical_model_wrapper_path(model);
        return canonical;
    }
    if layout.canonical_manifest_present() {
        // Do not turn a missing or invalid canonical wrapper into a legacy
        // read.
        return layout
            .canonical_models_dir()
            .join(model_id.to_string())
            .join("model.usda");
    }
    layout.legacy_model_wrapper_path(model_id)
}

/// Inputs for publishing one stable Model wrapper.
pub(super) struct ModelWrapperRequest<'a> {
    pub project_root: &'a Path,
    pub base_manifest: &'a ProjectManifestV1,
    pub prepared: &'a super::import::PreparedModel,
    pub set_as_root: bool,
    pub placement: Option<ModelPlacement<'a>>,
}

/// Existing authored Scene layer that receives a new Model placement.
pub(super) struct ModelPlacement<'a> {
    pub parent_scene_id: SceneId,
    pub parent_members: &'a [SceneMember],
    pub transform: ScenePlacementTransform,
}

/// Published Model identity and manifest state.
#[derive(Clone, Debug)]
pub(super) struct PublishedModel {
    pub id: usd_project::ModelId,
    pub placement: Option<SceneMember>,
    pub manifest: ProjectManifestV1,
    pub updated_ancestors: Vec<SceneId>,
}

/// Publish a stable wrapper and register its single Model identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TransactionFailure {
    RejectedBeforeMutation,
    RolledBack,
    RollbackIncomplete,
    Unknown,
}

#[derive(Debug)]
pub(super) struct ModelPublicationFailure {
    pub outcome: TransactionFailure,
    pub error: anyhow::Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TransactionCleanup {
    Complete,
    Pending,
}

#[derive(Clone, Debug)]
pub(super) struct CanonicalPublicationOutcome {
    pub published: PublishedModel,
    pub cleanup: TransactionCleanup,
}

/// Staged and optionally profile-enriched native USD source closure.
pub(in crate::project::models) struct StagedNativeUsdClosure {
    pub entrypoint_name: String,
    pub engineering_profile: Option<EngineeringProfileProvenance>,
}

/// Computes a deterministic 64-character lowercase hex BLAKE3 digest over all
/// regular files in `directory`, ordered by normalized relative POSIX path.
///
/// Fails closed if any symlink or non-regular filesystem entry is encountered.
pub(in crate::project::models) fn closure_directory_fingerprint(
    directory: &Path,
) -> Result<String> {
    let mut files = Vec::new();
    collect_closure_files(directory, directory, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nemeton-source-closure-v1\0");
    let mut buffer = [0_u8; 64 * 1024];
    for (relative, path) in files {
        let metadata = fs::metadata(&path)
            .with_context(|| format!("read closure file metadata {}", path.display()))?;
        hasher.update(&(relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update(&metadata.len().to_le_bytes());
        let mut file = fs::File::open(&path)
            .with_context(|| format!("open closure file {}", path.display()))?;
        loop {
            let read = file
                .read(&mut buffer)
                .with_context(|| format!("read closure file {}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_closure_files(
    root: &Path,
    current: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let mut entries = fs::read_dir(current)
        .with_context(|| format!("read source closure directory {}", current.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("inspect closure entry {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            bail!(
                "source closure must not contain symlinks: {}",
                path.display()
            );
        }
        if metadata.is_dir() {
            collect_closure_files(root, &path, files)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("relativize closure path {}", path.display()))?
                .to_str()
                .context("source closure relative path must be valid UTF-8")?
                .replace('\\', "/");
            files.push((relative, path));
        } else {
            bail!(
                "source closure contains unsupported filesystem entry: {}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Materializes and, when matched against an installed engineering profile,
/// canonically normalizes and enriches a native USD source closure into
/// `destination`.
pub(in crate::project::models) fn stage_and_enrich_native_usd_closure(
    source: &Path,
    destination: &Path,
    model_id: ModelId,
    has_dependencies: bool,
    preferred_standalone_name: Option<&str>,
    profiles: &usd_semantic::ProfileRegistry,
) -> Result<StagedNativeUsdClosure> {
    let source_extension = source
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let source_is_usdz = source_extension.as_deref() == Some("usdz");

    let matched_profile = if !source_is_usdz {
        profiles
            .matches_layer_file(source, source_extension.as_deref())
            .context("match engineering import profile for USD Model source")?
    } else {
        None
    };

    let (mut entrypoint_name, engineering_profile) = if matched_profile
        .is_some_and(usd_semantic::ValidatedEngineeringProfile::supports_engineering_identity)
    {
        let name = materialize_canonical_source_closure_with_default_resolver(source, destination)?;
        let localized_root = destination.join(&name);
        let owned_layers = collect_owned_usda_layers(destination, &localized_root)?;
        let source_scope = usd_model::SourceDocumentScope::try_new(format!("model:{model_id}"))
            .context("construct Model source document scope")?;
        let enrichment = usd_semantic::enrich_canonical_closure(
            destination,
            &owned_layers,
            &source_scope,
            source_extension.as_deref(),
            profiles,
        )
        .context("enrich canonical USD Model closure")?;
        let engineering_profile = match enrichment {
            usd_semantic::EnrichmentOutcome::Enriched(report) => {
                if let Some(first) = report.unqualified_diagnostics.first() {
                    log::warn!(
                        "native USD engineering identity enrichment for profile '{}' skipped {} unqualified attribute(s); first: {:?}",
                        report.profile_id,
                        report.unqualified_diagnostics.len(),
                        first,
                    );
                }
                if !report.normalized_parents.is_empty()
                    || !report.normalization_diagnostics.is_empty()
                {
                    log::debug!(
                        "native USD canonical normalization for profile '{}' reordered {} parent(s) and preserved {} skipped parent(s)",
                        report.profile_id,
                        report.normalized_parents.len(),
                        report.normalization_diagnostics.len(),
                    );
                }
                Some(EngineeringProfileProvenance {
                    profile_id: report.profile_id,
                    profile_version: report.profile_version,
                    profile_hash: report.profile_hash.to_hex(),
                    source_system: report.source_system,
                    enriched_instance_count: report.enriched_prims.len() as u64,
                    derived_type_count: report.derived_types.len() as u64,
                    normalization_recipe_hash: Some(report.normalization_recipe_hash.to_hex()),
                    previous_profiles: Vec::new(),
                })
            }
            usd_semantic::EnrichmentOutcome::GenericUnmatched => {
                bail!(
                    "matched engineering import profile produced no enrichment for canonical closure"
                );
            }
        };
        (name, engineering_profile)
    } else {
        (materialize_source_closure(source, destination)?, None)
    };

    let target_standalone = preferred_standalone_name.unwrap_or("model.usda");
    if !has_dependencies
        && entrypoint_name != target_standalone
        && !Path::new(&entrypoint_name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("usdz"))
    {
        fs::rename(
            destination.join(&entrypoint_name),
            destination.join(target_standalone),
        )
        .context("normalize controlled Model source filename")?;
        entrypoint_name = target_standalone.to_owned();
    }

    Ok(StagedNativeUsdClosure {
        entrypoint_name,
        engineering_profile,
    })
}

pub(super) fn publish_model_wrapper_with_provenance(
    request: ModelWrapperRequest<'_>,
    provenance: Option<&CadProvenance>,
) -> std::result::Result<CanonicalPublicationOutcome, ModelPublicationFailure> {
    publish_model_wrapper_with_cleanup(request, provenance, remove_transaction_directory)
}

pub(super) fn publish_model_wrapper_with_cleanup(
    request: ModelWrapperRequest<'_>,
    provenance: Option<&CadProvenance>,
    mut remove_tx: impl FnMut(&Path) -> Result<()>,
) -> std::result::Result<CanonicalPublicationOutcome, ModelPublicationFailure> {
    let mut outcome = TransactionFailure::RejectedBeforeMutation;
    let mut scratch = None;
    publish_model_wrapper_inner(
        request,
        provenance,
        &mut outcome,
        &mut scratch,
        &mut remove_tx,
    )
    .map_err(|error| {
        // Early validation or staging failures have not touched canonical files.
        if outcome == TransactionFailure::RejectedBeforeMutation {
            if let Some(path) = scratch.as_deref() {
                if let Err(cleanup) = remove_tx(path) {
                    return ModelPublicationFailure {
                        outcome: TransactionFailure::RollbackIncomplete,
                        error: error.context(format!("Model staging cleanup failed: {cleanup:#}")),
                    };
                }
            }
        }
        ModelPublicationFailure { outcome, error }
    })
}

fn remove_transaction_directory(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("remove Model transaction directory"),
    }
}

fn publish_model_wrapper_inner(
    request: ModelWrapperRequest<'_>,
    provenance: Option<&CadProvenance>,
    outcome: &mut TransactionFailure,
    scratch: &mut Option<PathBuf>,
    remove_tx: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CanonicalPublicationOutcome> {
    request
        .base_manifest
        .validate()
        .context("validate base Project manifest")?;
    ensure_current_manifest(request.project_root, request.base_manifest)?;

    let importer = UsdModelImporter;
    ensure!(
        (request.prepared.source_kind == importer.kind() && provenance.is_none())
            || (matches!(&request.prepared.source_kind, usd_project::ModelSourceKind::External(kind) if kind.starts_with("cad:"))
                && provenance.is_some()),
        "prepared Model importer and provenance do not match"
    );
    ensure!(
        request.prepared.source.is_file(),
        "prepared Model source disappeared or is not a file"
    );
    let model_name = request.prepared.name.trim();
    ensure!(
        !model_name.is_empty(),
        "published Model name must not be empty"
    );
    let storage_key = next_model_storage_key(request.base_manifest, model_name)?;
    let model_name = storage_key.as_str().to_owned();
    let revalidated = importer.inspect(&request.prepared.source)?;
    ensure!(
        revalidated == request.prepared.inspection,
        "prepared Model source changed after importer preparation"
    );
    ensure!(
        !request
            .base_manifest
            .models
            .iter()
            .any(|entry| entry.id == request.prepared.id),
        "prepared Model identity is already registered in the Project manifest"
    );
    if let Some(placement) = request.placement.as_ref() {
        ensure!(
            request
                .base_manifest
                .scenes
                .iter()
                .any(|entry| entry.id == placement.parent_scene_id),
            "Model placement parent Scene is not registered in the Project manifest"
        );
        ensure!(
            !request.set_as_root,
            "a Model placement cannot also replace the Project root"
        );
    }

    let native_profiles = if provenance.is_none() {
        Some(
            usd_semantic::ProfileRegistry::load_latest_installed()
                .context("load installed engineering import profiles")?,
        )
    } else {
        None
    };

    let source_prims = authoring::source_entrypoint_prims(&request.prepared.source)?;
    let model_directory = ProjectStorageLayout::new(request.project_root)
        .canonical_models_dir()
        .join(model_name.as_str());
    ensure!(
        !model_directory.exists(),
        "canonical Model wrapper directory already exists"
    );

    let placement = request
        .placement
        .as_ref()
        .map(|placement_request| SceneMember {
            id: usd_project::SceneMemberId::new_v4(),
            target: SceneMemberTarget::Model(request.prepared.id),
            name: Some(model_name.clone()),
            transform: placement_request.transform,
        });
    let parent_members = request.placement.as_ref().map(|placement_request| {
        let mut members = placement_request.parent_members.to_vec();
        members.push(
            placement
                .as_ref()
                .expect("Model placement request creates a placement")
                .clone(),
        );
        members
    });

    request
        .prepared
        .source_kind
        .validate()
        .context("validate Model source kind")?;

    let transaction_directory = request
        .project_root
        .join(PROJECT_METADATA_DIRECTORY)
        .join(TRANSACTIONS_DIRECTORY)
        .join(Uuid::new_v4().to_string());
    *scratch = Some(transaction_directory.clone());
    let temporary_model_directory = transaction_directory
        .join("models")
        .join(request.prepared.id.to_string());
    fs::create_dir_all(&temporary_model_directory)
        .context("create Model wrapper transaction directory")?;
    let temporary_source_directory = transaction_directory
        .join("imports")
        .join(MODELS_DIRECTORY)
        .join(request.prepared.id.to_string());
    let temporary_wrapper_path = temporary_model_directory.join("model.usda");
    let source_directory = ProjectStorageLayout::new(request.project_root)
        .canonical_model_import_dir(request.prepared.id);
    let parent_scene_path = request.placement.as_ref().map(|placement| {
        scene_authoring::scene_path(request.project_root, placement.parent_scene_id)
    });
    let temporary_parent_path = request.placement.as_ref().map(|placement| {
        transaction_directory
            .join("scenes")
            .join(format!("{}.usda", placement.parent_scene_id))
    });
    let parent_backup_path = transaction_directory.join("parent-backup.usda");
    let mut parent_published = false;
    let mut parent_backup_created = false;
    let mut model_published = false;
    let mut source_published = false;

    if let Some(path) = temporary_parent_path.as_ref() {
        fs::create_dir_all(path.parent().expect("temporary parent path has a parent"))
            .context("create Model placement transaction directory")?;
    }

    let manifest_path =
        crate::project::catalog::manifest_store::manifest_path(request.project_root);
    let manifest_backup = transaction_directory.join("manifest-preimage.json");
    fs::copy(&manifest_path, &manifest_backup).context("capture Project manifest preimage")?;
    crate::project::scene::timeline::sync_file_durable(&manifest_backup)?;
    let seeds: Vec<_> = request
        .placement
        .as_ref()
        .map(|placement| placement.parent_scene_id)
        .into_iter()
        .collect();
    let ancestor_preimages = crate::project::scene::timeline::capture_ancestor_preimages(
        request.project_root,
        request.base_manifest,
        &seeds,
        &transaction_directory.join("timeline-preimages"),
    )?;
    let mut recovery_required = false;
    *outcome = TransactionFailure::Unknown;
    let result = (|| -> Result<(ProjectManifestV1, Vec<SceneId>)> {
        let (source_name, final_provenance, engineering_profile) =
            if let Some(provenance) = provenance {
                let (name, record) = provenance
                    .stage_canonical(&request.prepared.source, &temporary_source_directory)?;
                let engineering_profile = record.engineering_profile().cloned();
                (name, Some(record), engineering_profile)
            } else {
                let profiles = native_profiles
                    .as_ref()
                    .expect("native USD import loads engineering profile registry");
                let staged = stage_and_enrich_native_usd_closure(
                    &request.prepared.source,
                    &temporary_source_directory,
                    request.prepared.id,
                    !request
                        .prepared
                        .inspection
                        .composition
                        .dependencies
                        .is_empty(),
                    Some("model.usda"),
                    profiles,
                )?;
                (staged.entrypoint_name, None, staged.engineering_profile)
            };
        if let Some(provenance) = final_provenance.as_ref() {
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temporary_source_directory.join(".nemeton-cad-import.json"))
                .context("create CAD provenance in publication transaction")?;
            serde_json::to_writer_pretty(&mut file, provenance)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        authoring::author_model_wrapper(
            &temporary_wrapper_path,
            request.project_root,
            &model_directory.join("model.usda"),
            request.prepared.id,
            &source_directory.join(&source_name),
            &temporary_source_directory.join(&source_name),
            &source_prims,
            &model_name,
            &request.prepared.inspection.composition.spatial,
        )?;
        authoring::validate_model_wrapper(
            &temporary_wrapper_path,
            request.prepared.id,
            &request.prepared.inspection.composition.spatial,
        )?;

        if let (Some(parent_path), Some(temporary_parent_path), Some(parent_members)) = (
            parent_scene_path.as_ref(),
            temporary_parent_path.as_ref(),
            parent_members.as_deref(),
        ) {
            adoption_authoring::prepare_parent_layer_with_staged_model(
                parent_path,
                temporary_parent_path,
                request.project_root,
                request
                    .placement
                    .as_ref()
                    .expect("parent path implies Model placement")
                    .parent_scene_id,
                parent_members,
                request.prepared.id,
                &model_directory.join("model.usda"),
                &temporary_wrapper_path,
            )?;
            scene_authoring::validate_scene_file(
                temporary_parent_path,
                request
                    .placement
                    .as_ref()
                    .expect("parent path implies Model placement")
                    .parent_scene_id,
                parent_members,
            )?;
        }

        let source_fingerprint = closure_directory_fingerprint(&temporary_source_directory)
            .context("fingerprint staged Model source closure")?;
        let source_baseline = if request.project_root.join(".git").exists() {
            use usd_git::GitRepository as _;
            let mut repository = usd_git::Repository::open(request.project_root)
                .context("open Project Git repository for source baseline retention")?;
            let provenance_message = format!(
                "Initial source baseline for model {} ({})",
                request.prepared.id, model_name
            );
            let snapshot = repository
                .create_source_snapshot(
                    &request.prepared.id.to_string(),
                    &temporary_source_directory,
                    &provenance_message,
                )
                .context("create immutable Git source baseline snapshot")?;
            Some(SourceBaselineAssociation {
                snapshot_id: snapshot.snapshot_id.as_str().to_owned(),
                ref_name: snapshot.ref_name,
                source_fingerprint,
                profile_hash: engineering_profile
                    .as_ref()
                    .map(|profile| profile.profile_hash.clone()),
                normalization_recipe_hash: engineering_profile
                    .as_ref()
                    .and_then(|profile| profile.normalization_recipe_hash.clone()),
                source_document_scope: format!("model:{}", request.prepared.id),
            })
        } else {
            None
        };

        let mut manifest_candidate = request.base_manifest.clone();
        manifest_candidate.models.push(ModelManifestEntry {
            id: request.prepared.id,
            source_kind: request.prepared.source_kind.clone(),
            storage_key,
            display_name: model_name.clone(),
            engineering_profile,
            source_baseline,
        });
        if request.set_as_root {
            manifest_candidate.root = ProjectRoot::Model(request.prepared.id);
        }
        manifest_candidate
            .validate()
            .context("validate proposed Model manifest")?;

        let mut timeline_overrides =
            crate::project::scene::timeline::TimelineStageOverrides::default();
        if let (Some(placement), Some(path)) =
            (request.placement.as_ref(), temporary_parent_path.as_ref())
        {
            timeline_overrides
                .scenes
                .insert(placement.parent_scene_id, path.clone());
        }
        timeline_overrides
            .models
            .insert(request.prepared.id, temporary_wrapper_path.clone());
        let prepared_timelines = crate::project::scene::timeline::prepare_ancestor_timelines(
            request.project_root,
            &manifest_candidate,
            &seeds,
            timeline_overrides,
            &transaction_directory.join("staged-ancestor-timelines"),
        )?;
        if let Some(parent_path) = parent_scene_path.as_ref() {
            ensure!(
                parent_path.exists(),
                "Model placement parent Scene layer is missing"
            );
            fs::copy(parent_path, &parent_backup_path)
                .context("backup parent Scene layer before Model publication")?;
            parent_backup_created = true;
            fs::rename(
                temporary_parent_path
                    .as_ref()
                    .expect("parent path implies temporary parent path"),
                parent_path,
            )
            .context("publish updated parent Scene layer")?;
            parent_published = true;
        }

        let models_directory = model_directory
            .parent()
            .context("canonical Model directory has no parent")?;
        let imports_directory = source_directory
            .parent()
            .context("canonical Model import directory has no parent")?;
        fs::create_dir_all(imports_directory)
            .context("create canonical Model imports directory")?;
        fs::rename(&temporary_source_directory, &source_directory)
            .context("publish canonical Model import closure")?;
        source_published = true;
        fs::create_dir_all(models_directory).context("create canonical Model directory")?;
        fs::rename(&temporary_model_directory, &model_directory)
            .context("publish canonical Model wrapper directory")?;
        model_published = true;
        if manifest_candidate != request.base_manifest.canonicalized() {
            ManifestStore::write_manifest_atomic(request.project_root, &manifest_candidate)
                .context("publish Model Project manifest")?;
        }
        let updated_ancestors = prepared_timelines
            .publish()
            .context("publish prepared Model ancestor timeline metadata")?;
        Ok((manifest_candidate, updated_ancestors))
    })();

    let final_result = match result {
        Ok((manifest_candidate, updated_ancestors)) => Ok(PublishedModel {
            id: request.prepared.id,
            placement,
            manifest: manifest_candidate,
            updated_ancestors,
        }),
        Err(error) => {
            let mut rollback_errors = Vec::new();
            let mut record = |result: Result<()>| {
                if let Err(error) = result {
                    rollback_errors.push(format!("{error:#}"));
                }
            };
            record(crate::project::scene::timeline::restore_ancestor_preimages(
                &ancestor_preimages,
            ));
            record(crate::project::scene::timeline::restore_timeline_preimage(
                &manifest_path,
                &manifest_backup,
            ));
            if parent_published {
                if let Some(parent_path) = parent_scene_path.as_ref() {
                    if parent_backup_created {
                        record(crate::project::scene::timeline::restore_timeline_preimage(
                            parent_path,
                            &parent_backup_path,
                        ));
                    } else {
                        record(
                            fs::remove_file(parent_path).context("remove newly published parent"),
                        );
                    }
                }
            }
            if model_published && model_directory.exists() {
                record(
                    fs::remove_dir_all(&model_directory).context("remove newly published Model"),
                );
            }
            if source_published && source_directory.exists() {
                record(
                    fs::remove_dir_all(&source_directory).context("remove newly published source"),
                );
            }
            recovery_required = !rollback_errors.is_empty();
            if recovery_required {
                Err(error.context(format!(
                    "Model publication recovery required at {}: {}",
                    transaction_directory.display(),
                    rollback_errors.join("; ")
                )))
            } else {
                Err(error)
            }
        }
    };
    match final_result {
        Ok(published) => match remove_tx(&transaction_directory) {
            Ok(()) => Ok(CanonicalPublicationOutcome {
                published,
                cleanup: TransactionCleanup::Complete,
            }),
            Err(error) => {
                log::warn!("Published Model transaction cleanup deferred: {error:#}");
                Ok(CanonicalPublicationOutcome {
                    published,
                    cleanup: TransactionCleanup::Pending,
                })
            }
        },
        Err(error) if recovery_required => {
            *outcome = TransactionFailure::RollbackIncomplete;
            Err(error)
        }
        Err(error) => match remove_tx(&transaction_directory) {
            Ok(()) => {
                *outcome = TransactionFailure::RolledBack;
                Err(error)
            }
            Err(cleanup) => {
                *outcome = TransactionFailure::RollbackIncomplete;
                Err(error.context(format!("Model rollback cleanup failed: {cleanup:#}")))
            }
        },
    }
}

fn next_model_storage_key(manifest: &ProjectManifestV1, name: &str) -> Result<StorageKey> {
    for ordinal in 1_u32.. {
        let candidate = if ordinal == 1 {
            name.to_owned()
        } else {
            format!("{name} ({ordinal})")
        };
        let storage_key = StorageKey::new(candidate)?;
        let already_used = manifest
            .scenes
            .iter()
            .any(|entry| entry.storage_key == storage_key)
            || manifest
                .models
                .iter()
                .any(|entry| entry.storage_key == storage_key);
        if !already_used {
            return Ok(storage_key);
        }
    }
    unreachable!("u32 storage-key suffix space exhausted")
}

fn ensure_current_manifest(project_root: &Path, expected: &ProjectManifestV1) -> Result<()> {
    let current = ManifestStore::read_current_canonical(project_root)
        .context("read current canonical Project manifest before Model publication")?;
    ensure!(
        current.raw() == &expected.canonicalized(),
        "Project manifest changed after Model preparation"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/models/wrapper/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/project/models/wrapper/transaction_outcome_tests.rs"]
mod transaction_outcome_tests;
