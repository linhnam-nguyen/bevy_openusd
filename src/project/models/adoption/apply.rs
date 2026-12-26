//! Explicit user-authorized canonical publication for generic USD selective adoption.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::ar::DefaultResolver;
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage};
use project_protocol::{
    GenericAdoptionApplyOutcome, GenericAdoptionApplyRequest, GenericAdoptionSourceGeneration,
    ProjectWriteError, ProjectWriteErrorCode,
};
use usd_model::{HashDigest, SourceDocumentScope};
use usd_semantic::{
    AdoptionApplyError, DerivedExtractionInput, SemanticConfig, extract_derived_index,
    prepare_selective_adoption,
};

use super::{
    GenericAdoptionContext, build_preview_binding, build_selective_adoption_spec,
    capture_generic_adoption_context, classify_conflict_block, conflicted_index_conflict,
    map_enrichment_error_code, map_semantic_conflict, model_source_scope,
    permission_denied_conflict, unsaved_live_edits_conflict, validate_protocol_version,
};
use crate::cache::ProjectCacheTarget;
use crate::project::models::closure_staging::{copy_dir_recursive, transaction_dir};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::{ProjectApplicationService, inspection};
use crate::project::storage::ProjectStorageLayout;

/// Validates preview bindings under the Project publication lock, applies
/// user-approved selective `customData.nemeton` enrichment in a staged copy,
/// verifies composed wrapper + derived semantic extraction, atomically publishes
/// the canonical Model closure without mutating `project.json` or creating any
/// Git commit, and enqueues transitive cache invalidation.
pub(crate) fn apply_generic_adoption(
    service: &mut ProjectApplicationService,
    request: GenericAdoptionApplyRequest,
) -> Result<GenericAdoptionApplyOutcome, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;

    if request.binding.project_id != request.project_id
        || request.binding.model_id != request.model_id
    {
        return Ok(GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason:
                "Generic adoption preview binding does not match the requested Project or Model."
                    .to_owned(),
        });
    }

    if !request.user_acknowledged_stability_warning {
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            reason: "Explicit acknowledgment of the identity stability warning is required before applying generic adoption."
                .to_owned(),
            conflicts: Vec::new(),
        });
    }

    let publisher = service
        .publication_coordinator
        .publisher(request.project_id);
    let _publication = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;

    let context = capture_generic_adoption_context(service, request.project_id, request.model_id)?;

    if !context.writable_permission {
        let reason = context.read_only_reason.clone().unwrap_or_else(|| {
            "Canonical Model closure is read-only; generic selective adoption requires write permission."
                .to_owned()
        });
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            conflicts: vec![permission_denied_conflict(&reason)],
            reason,
        });
    }
    if context.index_has_conflicts {
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ConflictedIndex,
            reason: "Repository index contains unresolved merge conflicts; resolve them before applying generic selective adoption."
                .to_owned(),
            conflicts: vec![conflicted_index_conflict()],
        });
    }
    if context.has_unsaved_live_edits {
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            reason:
                "Save or discard unsaved viewport edits before applying generic selective adoption."
                    .to_owned(),
            conflicts: vec![unsaved_live_edits_conflict()],
        });
    }

    if let Some(reason) = describe_source_generation_drift(
        &request.binding.source_generation,
        &context.source_generation,
    ) {
        return Ok(GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason,
        });
    }

    let source_scope = model_source_scope(request.model_id)?;
    let spec = build_selective_adoption_spec(
        &request.selectors,
        &request.identity_property,
        request.display_name_property.as_ref(),
        request.role,
        request.type_id_property.as_ref(),
    );

    let prepared = prepare_selective_adoption(
        &context.ours_dir,
        &context.owned_usda_layers,
        &source_scope,
        &spec,
    )
    .map_err(|error| ProjectWriteError::Failed {
        code: map_enrichment_error_code(&error),
    })?;

    let recomputed = prepared.preview();
    if !recomputed.conflicts.is_empty() {
        let conflicts: Vec<_> = recomputed
            .conflicts
            .iter()
            .map(map_semantic_conflict)
            .collect();
        let (code, reason) = classify_conflict_block(&conflicts);
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code,
            reason,
            conflicts,
        });
    }

    let expected_match_hash = recomputed.matched_prim_set_hash;
    let recomputed_match_hex = expected_match_hash.to_hex();
    let recomputed_semantic_hex = recomputed.preview_hash.to_hex();
    let expected_binding = build_preview_binding(
        request.project_id,
        request.model_id,
        &context,
        recomputed_match_hex,
        &recomputed_semantic_hex,
    );
    if request.binding.matched_prim_set_hash != expected_binding.matched_prim_set_hash
        || request.binding.preview_hash != expected_binding.preview_hash
    {
        return Ok(GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason: "Generic adoption preview binding no longer matches the current Model closure or request parameters."
                .to_owned(),
        });
    }

    // Idempotent zero-write fast path: every matched prim is already adopted.
    if recomputed.to_enrich_count == 0 {
        let project = inspection::project_summary_as(
            context.manifest.raw(),
            &context.project_root,
            request.project_id,
        )?;
        return Ok(GenericAdoptionApplyOutcome::Completed {
            project: Box::new(project),
            model_id: request.model_id,
            enriched_count: 0,
            already_adopted_count: recomputed.already_adopted_count,
            untouched_generic_count: recomputed.untouched_generic_count,
            changed_paths: Vec::new(),
        });
    }

    let (transaction_dir, _cleanup_guard) =
        transaction_dir(&context.project_root, "generic-adoption");

    let staged_dir = transaction_dir
        .join("imports")
        .join("models")
        .join(request.model_id.to_string());
    copy_dir_recursive(&context.ours_dir, &staged_dir).map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::FilesystemFailure,
    })?;

    let staged_usda_layers =
        mirror_owned_layer_paths(&context.ours_dir, &staged_dir, &context.owned_usda_layers)
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            })?;

    let apply_report =
        match prepared.apply_to_directory(&staged_dir, &staged_usda_layers, &expected_match_hash) {
            Ok(report) => report,
            Err(AdoptionApplyError::BlockingConflicts { conflicts }) => {
                let mapped: Vec<_> = conflicts.iter().map(map_semantic_conflict).collect();
                let (code, reason) = classify_conflict_block(&mapped);
                return Ok(GenericAdoptionApplyOutcome::Blocked {
                    code,
                    reason,
                    conflicts: mapped,
                });
            }
            Err(AdoptionApplyError::StaleMatchSet { .. }) => {
                return Ok(GenericAdoptionApplyOutcome::StalePreview {
                    code: ProjectWriteErrorCode::StaleApproval,
                    reason: "Matched prim set changed while staging generic selective adoption."
                        .to_owned(),
                });
            }
            Err(AdoptionApplyError::Enrichment(error)) => {
                return Err(ProjectWriteError::Failed {
                    code: map_enrichment_error_code(&error),
                });
            }
        };

    if let Err(reason) =
        validate_staged_adopted_closure(&context, &transaction_dir, &staged_dir, &source_scope)
    {
        return Ok(GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
            reason,
            conflicts: Vec::new(),
        });
    }

    swap_closure_directory_atomic(&context.ours_dir, &staged_dir, &transaction_dir).map_err(
        |error| {
            log::warn!("Generic selective adoption atomic swap failed: {error:#}");
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        },
    )?;

    let initial_targets = vec![
        ProjectCacheTarget::Model {
            id: request.model_id.to_string(),
        },
        ProjectCacheTarget::ProjectRoot,
    ];
    let expanded_targets =
        crate::cache::warming::expand_affected_targets(&context.project_root, initial_targets);
    if let Err(error) = service
        .cache_warm
        .enqueue_targets_for_mutation(&context.project_root, expanded_targets)
    {
        log::warn!("Generic selective adoption published; cache warm enqueue deferred: {error:#}");
    }

    let mut changed_paths: Vec<String> = apply_report
        .modified_layers
        .into_iter()
        .map(|rel| format!("imports/models/{}/{rel}", request.model_id))
        .collect();
    changed_paths.sort();
    changed_paths.dedup();

    let project = inspection::project_summary_as(
        context.manifest.raw(),
        &context.project_root,
        request.project_id,
    )?;

    Ok(GenericAdoptionApplyOutcome::Completed {
        project: Box::new(project),
        model_id: request.model_id,
        enriched_count: apply_report.enriched_count,
        already_adopted_count: apply_report.already_adopted_count,
        untouched_generic_count: apply_report.untouched_generic_count,
        changed_paths,
    })
}

fn describe_source_generation_drift(
    expected: &GenericAdoptionSourceGeneration,
    actual: &GenericAdoptionSourceGeneration,
) -> Option<String> {
    if expected.branch != actual.branch {
        return Some(
            "Active Git branch changed since the generic adoption preview was computed.".to_owned(),
        );
    }
    if expected.head_commit_id != actual.head_commit_id {
        return Some(
            "Repository HEAD changed since the generic adoption preview was computed.".to_owned(),
        );
    }
    if expected.index_fingerprint != actual.index_fingerprint {
        return Some(
            "Repository index changed since the generic adoption preview was computed.".to_owned(),
        );
    }
    if expected.manifest_fingerprint != actual.manifest_fingerprint {
        return Some(
            "Project manifest changed since the generic adoption preview was computed.".to_owned(),
        );
    }
    if expected.closure_fingerprint != actual.closure_fingerprint {
        return Some(
            "Local Model working-tree files changed since the generic adoption preview was computed."
                .to_owned(),
        );
    }
    if expected.live_revisions != actual.live_revisions {
        return Some(
            "Live scene revisions changed since the generic adoption preview was computed."
                .to_owned(),
        );
    }
    None
}

fn mirror_owned_layer_paths(
    ours_dir: &Path,
    staged_dir: &Path,
    owned_usda_layers: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut staged = Vec::with_capacity(owned_usda_layers.len());
    for layer in owned_usda_layers {
        let rel = layer.strip_prefix(ours_dir).with_context(|| {
            format!(
                "owned layer '{}' is not under canonical closure '{}'",
                layer.display(),
                ours_dir.display()
            )
        })?;
        staged.push(staged_dir.join(rel));
    }
    Ok(staged)
}

fn validate_staged_adopted_closure(
    context: &GenericAdoptionContext,
    transaction_dir: &Path,
    staged_dir: &Path,
    source_scope: &SourceDocumentScope,
) -> std::result::Result<(), String> {
    let layout = ProjectStorageLayout::new(&context.project_root);
    let existing_wrapper = layout.canonical_model_wrapper_path(&context.model_entry);
    if existing_wrapper.is_file() {
        let staged_wrapper = ProjectStorageLayout::new(transaction_dir)
            .canonical_model_wrapper_path(&context.model_entry);
        let Some(wrapper_parent) = staged_wrapper.parent() else {
            return Err("Staged Model wrapper path has no parent directory.".to_owned());
        };
        fs::create_dir_all(wrapper_parent)
            .map_err(|err| format!("Failed to stage Model wrapper for validation: {err}"))?;
        fs::copy(&existing_wrapper, &staged_wrapper)
            .map_err(|err| format!("Failed to copy Model wrapper for validation: {err}"))?;
        let wrapper_str = staged_wrapper
            .to_str()
            .ok_or_else(|| "Staged Model wrapper path is not valid UTF-8.".to_owned())?;
        let stage = Stage::open(wrapper_str)
            .map_err(|err| format!("Adopted Model wrapper failed to open: {err}"))?;
        stage
            .traverse(PrimPredicate::ALL, |_| {})
            .map_err(|err| format!("Adopted Model wrapper traversal failed: {err}"))?;
        let errors = stage.composition_errors();
        if !errors.is_empty() {
            return Err(format!(
                "Adopted Model wrapper has composition errors: {errors:?}"
            ));
        }
    }

    let entrypoint_name = context
        .entrypoint_name
        .as_deref()
        .ok_or_else(|| "Model closure has no resolved .usda entrypoint.".to_owned())?;
    let staged_entrypoint = staged_dir.join(entrypoint_name);
    let entrypoint_str = staged_entrypoint
        .to_str()
        .ok_or_else(|| "Staged Model entrypoint path is not valid UTF-8.".to_owned())?;
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([staged_dir]))
        .load(InitialLoadSet::LoadAll)
        .open(entrypoint_str)
        .map_err(|err| format!("Staged adopted Model stage failed to open: {err}"))?;
    let errors = stage.composition_errors();
    if !errors.is_empty() {
        return Err(format!(
            "Staged adopted Model closure has composition errors: {errors:?}"
        ));
    }

    let staged_fingerprint = closure_directory_fingerprint(staged_dir)
        .map_err(|err| format!("Failed to fingerprint staged adopted closure: {err:#}"))?;
    let source_proof_hash = HashDigest::from_hex(&staged_fingerprint)
        .map_err(|err| format!("Invalid staged closure fingerprint digest: {err}"))?;
    let input = DerivedExtractionInput {
        source_scope: source_scope.clone(),
        source_proof_hash,
        revision_id: "staged-generic-adoption".to_owned(),
        is_dirty_working: true,
        profile: None,
        logical_root_dir: Some(staged_dir.to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived = extract_derived_index(&stage, &input, &SemanticConfig::default())
        .map_err(|err| format!("Staged adopted Model failed semantic index extraction: {err:#}"))?;
    if derived.has_identity_collisions() {
        return Err(
            "Staged adopted Model closure contains duplicate engineering identities.".to_owned(),
        );
    }
    Ok(())
}

fn swap_closure_directory_atomic(
    ours_dir: &Path,
    staged_dir: &Path,
    transaction_dir: &Path,
) -> Result<()> {
    let backup_ours_dir = transaction_dir.join("ours-backup");
    ensure!(
        ours_dir.is_dir(),
        "canonical Model import directory is missing before swap"
    );
    fs::rename(ours_dir, &backup_ours_dir)
        .context("move existing canonical Model closure to transaction backup")?;
    if let Err(error) = fs::rename(staged_dir, ours_dir) {
        if let Err(restore_err) = fs::rename(&backup_ours_dir, ours_dir) {
            return Err(error).with_context(|| {
                format!("publish staged Model closure and rollback failed: {restore_err}")
            });
        }
        return Err(error).context("publish staged Model closure");
    }
    Ok(())
}
