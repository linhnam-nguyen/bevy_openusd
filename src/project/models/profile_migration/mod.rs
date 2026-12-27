//! Latest-profile migration orchestration for registered Project Models.
//!
//! Coordinates read-only migration previewing against a frozen snapshot of
//! installed engineering profiles and explicit user-confirmed canonical `.usda`
//! and manifest provenance publication without creating automatic Git commits
//! or mutating retained source baselines.

mod apply;
mod preview;

use std::fs;
use std::path::{Path, PathBuf};

use project_protocol::{
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, ProfileMigrationBinding, ProfileProvenanceBadge,
    ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::GitRepository as _;
use usd_model::{HashDigest, SourceDocumentScope};
use usd_project::{
    EngineeringProfileProvenance, ModelId, ModelManifestEntry, ModelSourceKind, ProjectId,
    ValidatedProjectManifest,
};
use usd_semantic::{
    EnrichmentError, ProfileMigrationPlan, ProfileRegistry, ProfileRegistryError,
    ValidatedEngineeringProfile,
};

use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::closure_staging::{
    check_writable_permission, discover_owned_usda_closure,
};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;

pub(crate) use apply::apply_profile_migration;
pub(crate) use preview::preview_profile_migration;

/// Read-only snapshot of repository, manifest, closure, live-edit, and permission
/// state for one registered Project Model.
pub(super) struct ProfileMigrationContext {
    pub(super) project_root: PathBuf,
    pub(super) manifest: ValidatedProjectManifest,
    pub(super) model_entry: ModelManifestEntry,
    pub(super) ours_dir: PathBuf,
    pub(super) entrypoint_name: Option<String>,
    pub(super) owned_usda_layers: Vec<PathBuf>,
    pub(super) ours_fingerprint: String,
    pub(super) manifest_fingerprint: String,
    pub(super) branch: Option<String>,
    pub(super) head_commit_id: Option<String>,
    pub(super) index_has_conflicts: bool,
    pub(super) has_unsaved_live_edits: bool,
    pub(super) writable_permission: bool,
    pub(super) read_only_reason: Option<String>,
}

/// Result of matching a Model's owned `.usda` layers against a frozen profile registry.
pub(super) enum OwnedLayerProfileMatch<'a> {
    Matched(&'a ValidatedEngineeringProfile),
    GenericOrNoMatch { reason: String },
    AmbiguousOrMixed { reason: String },
}

pub(super) fn validate_protocol_version(actual: u32) -> Result<(), ProjectWriteError> {
    if actual != PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION {
        return Err(ProjectWriteError::UnsupportedProtocolVersion {
            expected: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION as u16,
            actual: u16::try_from(actual).unwrap_or(u16::MAX),
        });
    }
    Ok(())
}

pub(super) fn model_source_scope(
    model_id: ModelId,
) -> Result<SourceDocumentScope, ProjectWriteError> {
    SourceDocumentScope::try_new(format!("model:{model_id}")).map_err(|_| {
        ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        }
    })
}

/// Captures read-only repository, manifest, owned `.usda` closure, live-edit,
/// and filesystem write-permission state without mutating disk or Git storage.
pub(super) fn capture_profile_migration_context(
    service: &ProjectApplicationService,
    project_id: ProjectId,
    model_id: ModelId,
) -> Result<ProfileMigrationContext, ProjectWriteError> {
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
    let ours_meta = fs::symlink_metadata(&ours_dir).map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::FilesystemFailure,
    })?;
    if !ours_meta.is_dir() || ours_meta.file_type().is_symlink() {
        return Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        });
    }
    let ours_fingerprint =
        closure_directory_fingerprint(&ours_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;

    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let has_unsaved_live_edits = runtime_authority
        .inspect_live_state(&project_root, project_id)?
        .is_some_and(|summary| summary.has_unsaved_edits);

    let (entrypoint_name, owned_usda_layers) =
        discover_owned_usda_closure(&project_root, &model_entry, &ours_dir).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        })?;

    let (writable_permission, read_only_reason) = check_writable_permission(
        &project_root,
        &ours_dir,
        &owned_usda_layers,
        "profile migration",
    )
    .map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::FilesystemFailure,
    })?;

    Ok(ProfileMigrationContext {
        project_root,
        manifest,
        model_entry,
        ours_dir,
        entrypoint_name,
        owned_usda_layers,
        ours_fingerprint,
        manifest_fingerprint,
        branch,
        head_commit_id,
        index_has_conflicts: index_snapshot.has_conflicts(),
        has_unsaved_live_edits,
        writable_permission,
        read_only_reason,
    })
}

/// Matches all owned `.usda` layers of a Model against `registry`, failing
/// closed on ambiguous or mixed profile matches across layers.
pub(super) fn match_owned_layers_profile<'a>(
    context: &ProfileMigrationContext,
    registry: &'a ProfileRegistry,
) -> Result<OwnedLayerProfileMatch<'a>, ProjectWriteError> {
    let source_extension =
        source_extension_for_model(&context.model_entry, context.entrypoint_name.as_deref());
    let mut unique_match: Option<&'a ValidatedEngineeringProfile> = None;

    for layer_path in &context.owned_usda_layers {
        match registry.matches_layer_file(layer_path, source_extension.as_deref()) {
            Ok(Some(matched)) => match unique_match {
                None => unique_match = Some(matched),
                Some(existing) if existing.profile().profile_id == matched.profile().profile_id => {
                }
                Some(existing) => {
                    return Ok(OwnedLayerProfileMatch::AmbiguousOrMixed {
                        reason: format!(
                            "Owned Model layers match multiple engineering profiles ('{}' and '{}'); cannot safely migrate.",
                            existing.profile().profile_id,
                            matched.profile().profile_id
                        ),
                    });
                }
            },
            Ok(None) => {}
            Err(ProfileRegistryError::AmbiguousProfileMatch {
                creator,
                matched_profiles,
            }) => {
                return Ok(OwnedLayerProfileMatch::AmbiguousOrMixed {
                    reason: format!(
                        "Layer creator '{creator}' ambiguously matched multiple engineering profiles ({}).",
                        matched_profiles.join(", ")
                    ),
                });
            }
            Err(_) => {
                return Err(ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                });
            }
        }
    }

    match unique_match {
        None => Ok(OwnedLayerProfileMatch::GenericOrNoMatch {
            reason: "No installed engineering profile matches this Model's owned layers; generic and selectively adopted prims remain untouched."
                .to_owned(),
        }),
        Some(matched) if !matched.supports_engineering_identity() => {
            Ok(OwnedLayerProfileMatch::GenericOrNoMatch {
                reason: format!(
                    "Matched engineering profile '{}' does not enable engineering_identity capability.",
                    matched.profile().profile_id
                ),
            })
        }
        Some(matched) => Ok(OwnedLayerProfileMatch::Matched(matched)),
    }
}

pub(super) fn prior_profile_badge(
    provenance: Option<&EngineeringProfileProvenance>,
) -> Option<ProfileProvenanceBadge> {
    provenance.map(|prov| ProfileProvenanceBadge {
        profile_id: prov.profile_id.clone(),
        profile_version: prov.profile_version.clone(),
        profile_hash: prov.profile_hash.clone(),
        source_system: prov.source_system.clone(),
    })
}

pub(super) fn target_profile_badge(
    profile: &ValidatedEngineeringProfile,
) -> ProfileProvenanceBadge {
    let raw = profile.profile();
    ProfileProvenanceBadge {
        profile_id: raw.profile_id.clone(),
        profile_version: raw.profile_version.clone(),
        profile_hash: profile.profile_hash().to_hex(),
        source_system: raw.source_system.clone(),
    }
}

pub(super) fn build_migration_binding(
    project_id: ProjectId,
    model_id: ModelId,
    context: &ProfileMigrationContext,
    target_profile: Option<&ValidatedEngineeringProfile>,
    migration_plan_hash: String,
) -> ProfileMigrationBinding {
    let prior_profile_hash = context
        .model_entry
        .engineering_profile
        .as_ref()
        .map(|prov| prov.profile_hash.clone());
    ProfileMigrationBinding {
        project_id,
        model_id,
        branch: context.branch.clone(),
        head_commit_id: context.head_commit_id.clone(),
        ours_fingerprint: context.ours_fingerprint.clone(),
        manifest_fingerprint: context.manifest_fingerprint.clone(),
        prior_profile_hash,
        target_profile_id: target_profile.map(|p| p.profile().profile_id.clone()),
        target_profile_version: target_profile.map(|p| p.profile().profile_version.clone()),
        target_profile_hash: target_profile.map(|p| p.profile_hash().to_hex()),
        migration_plan_hash,
    }
}

pub(super) fn build_updated_provenance(
    existing: Option<&EngineeringProfileProvenance>,
    plan: &ProfileMigrationPlan,
) -> EngineeringProfileProvenance {
    let next = EngineeringProfileProvenance {
        profile_id: plan.target_profile_id.clone(),
        profile_version: plan.target_profile_version.clone(),
        profile_hash: plan.target_profile_hash.to_hex(),
        source_system: plan.source_system.clone(),
        enriched_instance_count: plan.enriched_instance_count,
        derived_type_count: plan.derived_type_count,
        normalization_recipe_hash: Some(plan.normalization_recipe_hash.to_hex()),
        previous_profiles: Vec::new(),
    };
    match existing {
        Some(prior) => prior.with_migrated_profile(next),
        None => next,
    }
}

pub(super) fn parse_prior_profile_hash(
    provenance: Option<&EngineeringProfileProvenance>,
) -> Option<HashDigest> {
    provenance.and_then(|prov| HashDigest::from_hex(&prov.profile_hash).ok())
}

pub(super) fn map_enrichment_error_code(error: &EnrichmentError) -> ProjectWriteErrorCode {
    match error {
        EnrichmentError::BlockingConflicts { .. } => {
            ProjectWriteErrorCode::ProfileMigrationUnresolved
        }
        EnrichmentError::InvalidLayerStructure { .. }
        | EnrichmentError::RoundTripVerification { .. }
        | EnrichmentError::MixedProfileLayers { .. } => {
            ProjectWriteErrorCode::CompositionValidationFailed
        }
        EnrichmentError::NonOwnedLayer { .. }
        | EnrichmentError::UnsupportedLayerFormat { .. }
        | EnrichmentError::LayerIo { .. }
        | EnrichmentError::ProfileRegistry(_) => ProjectWriteErrorCode::FilesystemFailure,
    }
}

fn source_extension_for_model(
    model_entry: &ModelManifestEntry,
    entrypoint_name: Option<&str>,
) -> Option<String> {
    if let ModelSourceKind::External(kind) = &model_entry.source_kind
        && let Some(ext) = kind.strip_prefix("cad:")
    {
        return Some(ext.to_ascii_lowercase());
    }
    entrypoint_name
        .and_then(|name| Path::new(name).extension().and_then(|ext| ext.to_str()))
        .map(str::to_ascii_lowercase)
}
