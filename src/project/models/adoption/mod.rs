//! Generic USD selective adoption orchestration for registered Project Models.
//!
//! Coordinates read-only hierarchy inspection, immutable generation-bound
//! previewing, and explicit user-authorized canonical `.usda` enrichment
//! without creating automatic Git commits or mutating `project.json`.
//! Distinct from Project Scene adoption (`src/project/scene/adoption/`).

mod apply;
mod inspect;
mod preview;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use project_protocol::{
    AdoptionBoundaryProposal, AdoptionConflictItem, AdoptionConflictKind, AdoptionDiagnostic,
    AdoptionDiagnosticSeverity, AdoptionMatchedPrim, AdoptionPatternSelector,
    AdoptionPrimWriteStatus, AdoptionPropertyDescriptor, AdoptionPropertySource,
    AdoptionProposalConfidence, AdoptionSubtreeSummary, AdoptionTargetRole,
    GenericAdoptionPreviewBinding, GenericAdoptionSourceGeneration,
    PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::GitRepository as _;
use usd_model::{EngineeringRole, SourceDocumentScope};
use usd_project::{ModelId, ModelManifestEntry, ProjectId, ValidatedProjectManifest};
use usd_semantic::{
    AdoptionConflict, AdoptionConflictKind as SemanticConflictKind,
    AdoptionDiagnostic as SemanticDiagnostic,
    AdoptionDiagnosticSeverity as SemanticDiagnosticSeverity,
    AdoptionPropertySource as SemanticPropertySource, AdoptionSelectorInput, BoundaryProposal,
    EnrichmentError, MatchedAdoptionPrim, PrimWriteStatus, PropertyDescriptor, ProposalConfidence,
    SelectiveAdoptionSpec, SubtreeSummary,
};

use crate::project::assets::closure::collect_owned_usda_layers;
use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::closure_staging::resolve_model_entrypoint_optional;
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;

pub(crate) use apply::apply_generic_adoption;
pub(crate) use inspect::inspect_generic_adoption;
pub(crate) use preview::preview_generic_adoption;

/// Canonical capability statement surfaced in generic selective adoption previews.
pub(super) const GENERIC_ADOPTION_CAPABILITY_NOTE: &str = "Generic selective adoption enables Nemeton semantic identity and comparison for approved prims while keeping specialized connector synchronization unavailable and preserving untouched prims as generic.";

const BINDING_PREVIEW_HASH_DOMAIN: &[u8] = b"USDHub generic adoption binding preview hash v1\0";
const SERVICE_CONFLICT_ID_DOMAIN: &[u8] = b"USDHub generic adoption service conflict id v1\0";
const READ_ONLY_NON_USDA_REASON: &str =
    "Packaged .usdz or non-USDA model closure is read-only for generic selective adoption.";

/// Read-only snapshot of repository, manifest, closure, live-edit, and permission
/// state for a registered Project Model.
pub(super) struct GenericAdoptionContext {
    pub(super) project_root: PathBuf,
    pub(super) manifest: ValidatedProjectManifest,
    pub(super) model_entry: ModelManifestEntry,
    pub(super) ours_dir: PathBuf,
    pub(super) entrypoint_name: Option<String>,
    pub(super) owned_usda_layers: Vec<PathBuf>,
    pub(super) source_generation: GenericAdoptionSourceGeneration,
    pub(super) has_unsaved_live_edits: bool,
    pub(super) index_has_conflicts: bool,
    pub(super) writable_permission: bool,
    pub(super) read_only_reason: Option<String>,
}

pub(super) fn validate_protocol_version(actual: u16) -> Result<(), ProjectWriteError> {
    if actual != PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION {
        return Err(ProjectWriteError::UnsupportedProtocolVersion {
            expected: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            actual,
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

/// Captures read-only repository, manifest, owned `.usda` closure, live revision,
/// and filesystem write-permission state without mutating disk or Git storage.
pub(super) fn capture_generic_adoption_context(
    service: &ProjectApplicationService,
    project_id: ProjectId,
    model_id: ModelId,
) -> Result<GenericAdoptionContext, ProjectWriteError> {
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
    let closure_fingerprint =
        closure_directory_fingerprint(&ours_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;

    let runtime_authority = service.publication_coordinator.runtime_authority_arc();
    let mut live_revisions = BTreeMap::new();
    let mut has_unsaved_live_edits = false;
    if let Some(summary) = runtime_authority.inspect_live_state(&project_root, project_id)? {
        has_unsaved_live_edits = summary.has_unsaved_edits;
        live_revisions.insert(summary.scene_id.to_string(), summary.live_revision.0);
    }

    let (entrypoint_name, owned_usda_layers) =
        discover_owned_usda_closure(&project_root, &model_entry, &ours_dir).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        })?;

    let (writable_permission, read_only_reason) =
        check_writable_permission(&project_root, &ours_dir, &owned_usda_layers).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        })?;

    let index_has_conflicts = index_snapshot.has_conflicts();
    let source_generation = GenericAdoptionSourceGeneration {
        branch,
        head_commit_id,
        index_fingerprint: index_snapshot.fingerprint,
        manifest_fingerprint,
        closure_fingerprint,
        live_revisions,
    };

    Ok(GenericAdoptionContext {
        project_root,
        manifest,
        model_entry,
        ours_dir,
        entrypoint_name,
        owned_usda_layers,
        source_generation,
        has_unsaved_live_edits,
        index_has_conflicts,
        writable_permission,
        read_only_reason,
    })
}

fn discover_owned_usda_closure(
    project_root: &Path,
    model_entry: &ModelManifestEntry,
    ours_dir: &Path,
) -> Result<(Option<String>, Vec<PathBuf>)> {
    let entrypoint = resolve_model_entrypoint_optional(project_root, model_entry, ours_dir)?;
    let Some(entry_name) = entrypoint else {
        return Ok((None, Vec::new()));
    };
    let is_usda = Path::new(&entry_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"));
    if !is_usda {
        return Ok((Some(entry_name), Vec::new()));
    }
    let root_layer = ours_dir.join(&entry_name);
    let layers = collect_owned_usda_layers(ours_dir, &root_layer)?;
    Ok((Some(entry_name), layers))
}

/// Checks read-only filesystem permissions for `project_root`, `ours_dir.parent()`,
/// `ours_dir`, and every discovered owned `.usda` layer without performing any disk writes.
fn check_writable_permission(
    project_root: &Path,
    ours_dir: &Path,
    owned_usda_layers: &[PathBuf],
) -> Result<(bool, Option<String>)> {
    if owned_usda_layers.is_empty() {
        return Ok((false, Some(READ_ONLY_NON_USDA_REASON.to_owned())));
    }
    if path_is_readonly(project_root)? {
        return Ok((
            false,
            Some(
                "Project root directory is read-only; generic selective adoption requires write permission."
                    .to_owned(),
            ),
        ));
    }
    if let Some(models_parent) = ours_dir.parent()
        && path_is_readonly(models_parent)?
    {
        return Ok((
            false,
            Some(
                "Canonical Model imports parent directory is read-only; generic selective adoption requires write permission."
                    .to_owned(),
            ),
        ));
    }
    if path_is_readonly(ours_dir)? {
        return Ok((
            false,
            Some(
                "Canonical Model import directory is read-only; generic selective adoption requires write permission."
                    .to_owned(),
            ),
        ));
    }
    for layer_path in owned_usda_layers {
        if path_is_readonly(layer_path)? {
            let rel = relative_posix_path(ours_dir, layer_path);
            return Ok((
                false,
                Some(format!(
                    "Canonical Model layer '{rel}' is read-only; generic selective adoption requires write permission."
                )),
            ));
        }
        let mut cursor = layer_path.parent();
        while let Some(dir) = cursor {
            if dir == ours_dir {
                break;
            }
            if path_is_readonly(dir)? {
                let rel = relative_posix_path(ours_dir, dir);
                return Ok((
                    false,
                    Some(format!(
                        "Canonical Model directory '{rel}' is read-only; generic selective adoption requires write permission."
                    )),
                ));
            }
            cursor = dir.parent();
        }
    }
    Ok((true, None))
}

fn path_is_readonly(path: &Path) -> Result<bool> {
    let meta = fs::metadata(path)
        .with_context(|| format!("inspect filesystem permissions for {}", path.display()))?;
    Ok(meta.permissions().readonly())
}

fn relative_posix_path(base: &Path, target: &Path) -> String {
    target
        .strip_prefix(base)
        .unwrap_or(target)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Builds the authoritative immutable preview binding shared by preview and apply.
pub(super) fn build_preview_binding(
    project_id: ProjectId,
    model_id: ModelId,
    context: &GenericAdoptionContext,
    matched_prim_set_hash: String,
    semantic_preview_hash: &str,
) -> GenericAdoptionPreviewBinding {
    let preview_hash = compute_binding_preview_hash(
        project_id,
        model_id,
        context,
        &matched_prim_set_hash,
        semantic_preview_hash,
    );
    GenericAdoptionPreviewBinding {
        project_id,
        model_id,
        source_generation: context.source_generation.clone(),
        matched_prim_set_hash,
        preview_hash,
    }
}

fn compute_binding_preview_hash(
    project_id: ProjectId,
    model_id: ModelId,
    context: &GenericAdoptionContext,
    matched_prim_set_hash: &str,
    semantic_preview_hash: &str,
) -> String {
    let source_generation = &context.source_generation;
    let mut hasher = blake3::Hasher::new();
    hasher.update(BINDING_PREVIEW_HASH_DOMAIN);
    feed_str(&mut hasher, &project_id.to_string());
    feed_str(&mut hasher, &model_id.to_string());
    feed_opt_str(&mut hasher, source_generation.branch.as_deref());
    feed_opt_str(&mut hasher, source_generation.head_commit_id.as_deref());
    feed_str(&mut hasher, &source_generation.index_fingerprint);
    feed_str(&mut hasher, &source_generation.manifest_fingerprint);
    feed_str(&mut hasher, &source_generation.closure_fingerprint);
    hasher.update(&(source_generation.live_revisions.len() as u64).to_le_bytes());
    for (scene_id, revision) in &source_generation.live_revisions {
        feed_str(&mut hasher, scene_id);
        hasher.update(&revision.to_le_bytes());
    }
    feed_str(&mut hasher, matched_prim_set_hash);
    feed_str(&mut hasher, semantic_preview_hash);
    hasher.update(&[u8::from(context.writable_permission)]);
    hasher.update(&[u8::from(context.index_has_conflicts)]);
    hasher.update(&[u8::from(context.has_unsaved_live_edits)]);
    hasher.finalize().to_hex().to_string()
}

pub(super) fn build_selective_adoption_spec(
    selectors: &[AdoptionPatternSelector],
    identity_property: &AdoptionPropertySource,
    display_name_property: Option<&AdoptionPropertySource>,
    role: AdoptionTargetRole,
    type_id_property: Option<&AdoptionPropertySource>,
) -> SelectiveAdoptionSpec {
    SelectiveAdoptionSpec {
        selectors: selectors
            .iter()
            .map(|selector| AdoptionSelectorInput {
                subtree_root: selector.subtree_root.clone(),
                prim_pattern: selector.prim_pattern.clone(),
                prim_type_filter: selector.prim_type_filter.clone(),
            })
            .collect(),
        identity_property: to_semantic_property_source(identity_property),
        display_name_property: display_name_property.map(to_semantic_property_source),
        role: to_semantic_role(role),
        type_id_property: type_id_property.map(to_semantic_property_source),
    }
}

pub(super) fn to_semantic_property_source(
    source: &AdoptionPropertySource,
) -> SemanticPropertySource {
    match source {
        AdoptionPropertySource::Attribute { name } => {
            SemanticPropertySource::Attribute { name: name.clone() }
        }
        AdoptionPropertySource::PrimName => SemanticPropertySource::PrimName,
    }
}

pub(super) fn from_semantic_property_source(
    source: &SemanticPropertySource,
) -> AdoptionPropertySource {
    match source {
        SemanticPropertySource::Attribute { name } => {
            AdoptionPropertySource::Attribute { name: name.clone() }
        }
        SemanticPropertySource::PrimName => AdoptionPropertySource::PrimName,
    }
}

pub(super) fn to_semantic_role(role: AdoptionTargetRole) -> EngineeringRole {
    match role {
        AdoptionTargetRole::Instance => EngineeringRole::Instance,
        AdoptionTargetRole::Type => EngineeringRole::Type,
    }
}

pub(super) fn map_subtree_summary(summary: SubtreeSummary) -> AdoptionSubtreeSummary {
    AdoptionSubtreeSummary {
        prim_path: summary.prim_path,
        type_name: summary.type_name,
        writable_descendant_count: summary.writable_descendant_count,
        already_adopted_count: summary.already_adopted_count,
        read_only_descendant_count: summary.read_only_descendant_count,
    }
}

pub(super) fn map_boundary_proposal(proposal: BoundaryProposal) -> AdoptionBoundaryProposal {
    AdoptionBoundaryProposal {
        proposal_id: proposal.proposal_id,
        label: proposal.label,
        suggested_selector: AdoptionPatternSelector {
            subtree_root: proposal.suggested_selector.subtree_root,
            prim_pattern: proposal.suggested_selector.prim_pattern,
            prim_type_filter: proposal.suggested_selector.prim_type_filter,
        },
        matched_prim_count: proposal.matched_prim_count,
        sample_prim_paths: proposal.sample_prim_paths,
        structural_summary: proposal.structural_summary,
        evidence: proposal.evidence,
        uncertainty_notes: proposal.uncertainty_notes,
        confidence: match proposal.confidence {
            ProposalConfidence::High => AdoptionProposalConfidence::High,
            ProposalConfidence::Medium => AdoptionProposalConfidence::Medium,
            ProposalConfidence::Uncertain => AdoptionProposalConfidence::Uncertain,
        },
        recommended_id_properties: proposal
            .recommended_id_properties
            .iter()
            .map(from_semantic_property_source)
            .collect(),
    }
}

pub(super) fn map_property_descriptor(
    descriptor: PropertyDescriptor,
) -> AdoptionPropertyDescriptor {
    AdoptionPropertyDescriptor {
        source: from_semantic_property_source(&descriptor.source),
        label: descriptor.label,
        usd_type_names: descriptor.usd_type_names,
        present_count: descriptor.present_count,
        non_empty_count: descriptor.non_empty_count,
        unique_in_current_file: descriptor.unique_in_current_file,
        eligible_for_identity: descriptor.eligible_for_identity,
        eligible_for_display_name: descriptor.eligible_for_display_name,
        ineligibility_reason: descriptor.ineligibility_reason,
        stability_caution: descriptor.stability_caution,
    }
}

pub(super) fn map_diagnostic(diagnostic: SemanticDiagnostic) -> AdoptionDiagnostic {
    AdoptionDiagnostic {
        code: diagnostic.code,
        severity: match diagnostic.severity {
            SemanticDiagnosticSeverity::Info => AdoptionDiagnosticSeverity::Info,
            SemanticDiagnosticSeverity::Warning => AdoptionDiagnosticSeverity::Warning,
        },
        layer: diagnostic.layer,
        prim_path: diagnostic.prim_path,
        message: diagnostic.message,
    }
}

pub(super) fn map_matched_prim(prim: MatchedAdoptionPrim) -> AdoptionMatchedPrim {
    AdoptionMatchedPrim {
        layer: prim.layer,
        prim_path: prim.prim_path,
        type_name: prim.type_name,
        native_id: prim.native_id,
        scoped_entity_key: prim.scoped_entity_key.map(|key| key.as_str().to_owned()),
        display_name: prim.display_name,
        type_id: prim.type_id,
        status: match prim.status {
            PrimWriteStatus::WillEnrich => AdoptionPrimWriteStatus::WillEnrich,
            PrimWriteStatus::AlreadyAdopted => AdoptionPrimWriteStatus::AlreadyAdopted,
            PrimWriteStatus::Blocked => AdoptionPrimWriteStatus::Blocked,
        },
        status_detail: prim.status_detail,
    }
}

pub(super) fn map_semantic_conflict(conflict: &AdoptionConflict) -> AdoptionConflictItem {
    AdoptionConflictItem {
        conflict_id: conflict.conflict_id.clone(),
        kind: match conflict.kind {
            SemanticConflictKind::InvalidSelector => AdoptionConflictKind::InvalidSelector,
            SemanticConflictKind::MissingIdentityProperty => {
                AdoptionConflictKind::MissingIdentityProperty
            }
            SemanticConflictKind::InvalidIdentityValueType => {
                AdoptionConflictKind::InvalidIdentityValueType
            }
            SemanticConflictKind::EmptyOrInvalidIdentityValue => {
                AdoptionConflictKind::EmptyOrInvalidIdentityValue
            }
            SemanticConflictKind::DuplicateIdentity => AdoptionConflictKind::DuplicateIdentity,
            SemanticConflictKind::NamespaceConflict => AdoptionConflictKind::NamespaceConflict,
            SemanticConflictKind::ReadOnlyOrNonOwnedLayer => {
                AdoptionConflictKind::ReadOnlyOrNonOwnedLayer
            }
            SemanticConflictKind::PrototypeOrProxyPrim => {
                AdoptionConflictKind::PrototypeOrProxyPrim
            }
            SemanticConflictKind::NonDefPrimSpec => AdoptionConflictKind::NonDefPrimSpec,
            SemanticConflictKind::NoMatchingPrims => AdoptionConflictKind::NoMatchingPrims,
        },
        layer: conflict.layer.clone(),
        prim_path: conflict.prim_path.clone(),
        property: conflict.property.clone(),
        summary: conflict.summary.clone(),
        detail: conflict.detail.clone(),
    }
}

pub(super) fn make_service_conflict(
    kind: AdoptionConflictKind,
    summary: impl Into<String>,
    detail: impl Into<String>,
) -> AdoptionConflictItem {
    let summary = summary.into();
    let detail = detail.into();
    let kind_tag = match kind {
        AdoptionConflictKind::PermissionDenied => "permission_denied",
        AdoptionConflictKind::ConflictedIndex => "conflicted_index",
        AdoptionConflictKind::UnsavedLiveEdits => "unsaved_live_edits",
        _ => "service_conflict",
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(SERVICE_CONFLICT_ID_DOMAIN);
    feed_str(&mut hasher, kind_tag);
    feed_str(&mut hasher, &summary);
    feed_str(&mut hasher, &detail);
    let hex = hasher.finalize().to_hex();
    AdoptionConflictItem {
        conflict_id: format!("conflict-{}", &hex[..16]),
        kind,
        layer: None,
        prim_path: None,
        property: None,
        summary,
        detail,
    }
}

pub(super) fn permission_denied_conflict(reason: &str) -> AdoptionConflictItem {
    make_service_conflict(
        AdoptionConflictKind::PermissionDenied,
        "Model closure is read-only",
        reason,
    )
}

pub(super) fn conflicted_index_conflict() -> AdoptionConflictItem {
    make_service_conflict(
        AdoptionConflictKind::ConflictedIndex,
        "Repository index contains unresolved conflicts",
        "Resolve repository merge conflicts before applying generic selective adoption.",
    )
}

pub(super) fn unsaved_live_edits_conflict() -> AdoptionConflictItem {
    make_service_conflict(
        AdoptionConflictKind::UnsavedLiveEdits,
        "Unsaved live viewport edits present",
        "Save or discard unsaved viewport edits before applying generic selective adoption.",
    )
}

pub(super) fn classify_conflict_block(
    conflicts: &[AdoptionConflictItem],
) -> (ProjectWriteErrorCode, String) {
    let has_invalid_selector = conflicts
        .iter()
        .any(|item| item.kind == AdoptionConflictKind::InvalidSelector);
    let code = if has_invalid_selector {
        ProjectWriteErrorCode::AdoptionSelectorInvalid
    } else {
        ProjectWriteErrorCode::AdoptionConflict
    };
    let reason = if let Some(first) = conflicts.first() {
        if conflicts.len() == 1 {
            format!("{}: {}", first.summary, first.detail)
        } else {
            format!(
                "Generic selective adoption is blocked by {} conflicts (first: {}).",
                conflicts.len(),
                first.summary
            )
        }
    } else {
        "Generic selective adoption is blocked by unresolved conflicts.".to_owned()
    };
    (code, reason)
}

pub(super) fn map_enrichment_error_code(error: &EnrichmentError) -> ProjectWriteErrorCode {
    match error {
        EnrichmentError::BlockingConflicts { .. } => ProjectWriteErrorCode::AdoptionConflict,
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

fn feed_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            feed_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn feed_str(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}
