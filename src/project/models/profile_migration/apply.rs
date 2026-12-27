//! Explicit user-confirmed canonical publication for latest-profile migration.

use std::collections::BTreeMap;
use std::path::Path;

use openusd::ar::DefaultResolver;
use openusd::usd::{InitialLoadSet, Stage};
use project_protocol::{
    ProfileMigrationApplyOutcome, ProfileMigrationApplyRequest, ProfileMigrationBinding,
    ProjectWriteError, ProjectWriteErrorCode,
};
use usd_model::{HashDigest, SourceDocumentScope};
use usd_semantic::{
    DerivedExtractionInput, ProfileMigrationApplyError, ProfileRegistry, SemanticConfig,
    ValidatedEngineeringProfile, extract_derived_index, plan_profile_migration,
};

use super::{
    OwnedLayerProfileMatch, ProfileMigrationContext, build_updated_provenance,
    capture_profile_migration_context, map_enrichment_error_code, match_owned_layers_profile,
    model_source_scope, parse_prior_profile_hash, validate_protocol_version,
};
use crate::project::models::closure_staging::{
    ClosurePublishError, copy_dir_recursive, enqueue_model_cache_invalidation,
    mirror_owned_layer_paths, publish_closure_and_manifest_atomic, publish_manifest_checked_atomic,
    purge_stale_profile_cache, transaction_dir, validate_staged_model_wrapper,
};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::{ProjectApplicationService, inspection};

/// Validates preview bindings under the Project publication lock, applies
/// user-confirmed canonical `.usda` profile migration edits in a staged copy,
/// verifies composed wrapper + derived semantic extraction, atomically publishes
/// the canonical closure and updated `project.json` provenance (preserving
/// `previous_profiles` and keeping `source_baseline` untouched without creating
/// any normal Git commit), enqueues targeted cache invalidation, and surgically
/// purges stale prior-profile derived Turso entries.
pub(crate) fn apply_profile_migration(
    service: &mut ProjectApplicationService,
    request: ProfileMigrationApplyRequest,
) -> Result<ProfileMigrationApplyOutcome, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;

    if request.binding.project_id != request.project_id
        || request.binding.model_id != request.model_id
    {
        return Ok(ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason:
                "Profile migration preview binding does not match the requested Project or Model."
                    .to_owned(),
        });
    }

    if !request.user_confirmed_canonical_write {
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            reason: "Explicit user confirmation is required before writing canonical profile migration edits."
                .to_owned(),
            unresolved_count: 0,
            diagnostics: Vec::new(),
        });
    }

    let publisher = service
        .publication_coordinator
        .publisher(request.project_id);
    let _publication = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;

    let registry =
        ProfileRegistry::load_latest_installed().map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let context = capture_profile_migration_context(service, request.project_id, request.model_id)?;

    if context.index_has_conflicts {
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ConflictedIndex,
            reason: "Repository index contains unresolved merge conflicts; resolve them before applying profile migration."
                .to_owned(),
            unresolved_count: 0,
            diagnostics: Vec::new(),
        });
    }
    if context.has_unsaved_live_edits {
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            reason: "Save or discard unsaved viewport edits before applying profile migration."
                .to_owned(),
            unresolved_count: 0,
            diagnostics: Vec::new(),
        });
    }
    if context.owned_usda_layers.is_empty() {
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            reason:
                "Model closure contains no writable canonical .usda layers for profile migration."
                    .to_owned(),
            unresolved_count: 0,
            diagnostics: Vec::new(),
        });
    }
    if !context.writable_permission {
        let reason = context.read_only_reason.clone().unwrap_or_else(|| {
            "Canonical Model closure is read-only; profile migration requires write permission."
                .to_owned()
        });
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            reason,
            unresolved_count: 0,
            diagnostics: Vec::new(),
        });
    }

    if let Some(reason) = describe_context_staleness(&context, &request.binding) {
        return Ok(ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason,
        });
    }

    let target_profile = match match_owned_layers_profile(&context, &registry)? {
        OwnedLayerProfileMatch::Matched(profile) => profile,
        OwnedLayerProfileMatch::GenericOrNoMatch { reason } => {
            if request.binding.target_profile_hash.is_some() {
                return Ok(ProfileMigrationApplyOutcome::StalePreview {
                    code: ProjectWriteErrorCode::StaleApproval,
                    reason: format!(
                        "Installed engineering profile changed since preview: {reason}"
                    ),
                });
            }
            return Ok(ProfileMigrationApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::InvalidSelection,
                reason,
                unresolved_count: 0,
                diagnostics: Vec::new(),
            });
        }
        OwnedLayerProfileMatch::AmbiguousOrMixed { reason } => {
            return Ok(ProfileMigrationApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
                reason,
                unresolved_count: 0,
                diagnostics: Vec::new(),
            });
        }
    };

    if let Some(reason) = describe_target_profile_staleness(target_profile, &request.binding) {
        return Ok(ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason,
        });
    }

    let source_scope = model_source_scope(request.model_id)?;
    let prior_prov = context.model_entry.engineering_profile.as_ref();
    let prior_hash = parse_prior_profile_hash(prior_prov);

    let prepared = plan_profile_migration(
        &context.ours_dir,
        &context.owned_usda_layers,
        &source_scope,
        prior_prov.map(|prov| prov.profile_id.as_str()),
        prior_prov.map(|prov| prov.profile_version.as_str()),
        prior_hash,
        target_profile,
    )
    .map_err(|error| ProjectWriteError::Failed {
        code: map_enrichment_error_code(&error),
    })?;

    let plan = prepared.plan().clone();
    if plan.plan_hash.to_hex() != request.binding.migration_plan_hash {
        return Ok(ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            reason: "Computed profile migration plan changed since preview; recompute preview before applying."
                .to_owned(),
        });
    }

    if plan.summary.unresolved_count > 0 || !plan.blocking_conflicts.is_empty() {
        let count = plan
            .summary
            .unresolved_count
            .max(plan.blocking_conflicts.len()) as u64;
        return Ok(ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            reason: format!(
                "Profile migration is blocked by {count} unresolved prim identity mapping(s) or conflict(s)."
            ),
            unresolved_count: count,
            diagnostics: plan.summary.diagnostics,
        });
    }

    let updated_provenance = build_updated_provenance(prior_prov, &plan);
    let mut manifest_candidate = context.manifest.raw().clone();
    let Some(entry) = manifest_candidate
        .models
        .iter_mut()
        .find(|entry| entry.id == request.model_id)
    else {
        return Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        });
    };
    entry.engineering_profile = Some(updated_provenance);
    manifest_candidate
        .validate()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;
    let manifest_changed =
        manifest_candidate.canonicalized() != context.manifest.raw().canonicalized();

    let mut changed_paths: Vec<String> = Vec::new();
    let final_summary = if plan.requires_canonical_usda_write {
        let (tx_dir, _cleanup_guard) = transaction_dir(&context.project_root, "profile-migration");
        let staged_dir = tx_dir
            .join("imports")
            .join("models")
            .join(request.model_id.to_string());
        copy_dir_recursive(&context.ours_dir, &staged_dir).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        })?;

        let staged_usda_layers =
            mirror_owned_layer_paths(&context.ours_dir, &staged_dir, &context.owned_usda_layers)
                .map_err(|_| ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                })?;

        let apply_report = match prepared.apply_to_directory(
            &staged_dir,
            &staged_usda_layers,
            &plan.plan_hash,
        ) {
            Ok(report) => report,
            Err(ProfileMigrationApplyError::StalePlan { .. }) => {
                return Ok(ProfileMigrationApplyOutcome::StalePreview {
                    code: ProjectWriteErrorCode::StaleApproval,
                    reason: "Profile migration plan changed while staging canonical edits."
                        .to_owned(),
                });
            }
            Err(ProfileMigrationApplyError::UnresolvedMigration { count }) => {
                return Ok(ProfileMigrationApplyOutcome::Blocked {
                    code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                    reason: format!(
                        "Profile migration is blocked by {count} unresolved prim identity mapping(s)."
                    ),
                    unresolved_count: count as u64,
                    diagnostics: plan.summary.diagnostics,
                });
            }
            Err(ProfileMigrationApplyError::BlockingConflicts { conflicts }) => {
                let count = conflicts.len() as u64;
                let diagnostics = conflicts.into_iter().map(|c| format!("{c:?}")).collect();
                return Ok(ProfileMigrationApplyOutcome::Blocked {
                    code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                    reason: format!("Profile migration is blocked by {count} conflict(s)."),
                    unresolved_count: count,
                    diagnostics,
                });
            }
            Err(ProfileMigrationApplyError::Enrichment(error)) => {
                return Err(ProjectWriteError::Failed {
                    code: map_enrichment_error_code(&error),
                });
            }
        };

        if let Err(reason) = validate_staged_migrated_closure(
            &context,
            &tx_dir,
            &staged_dir,
            &source_scope,
            target_profile,
        ) {
            return Ok(ProfileMigrationApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
                reason,
                unresolved_count: 0,
                diagnostics: Vec::new(),
            });
        }

        if let Err(error) = publish_closure_and_manifest_atomic(
            &context.project_root,
            &context.ours_dir,
            &staged_dir,
            &tx_dir,
            &manifest_candidate,
            manifest_changed,
            &context.ours_fingerprint,
            &context.manifest_fingerprint,
            "Profile migration",
        ) {
            match error {
                ClosurePublishError::PreimageConflict(reason) => {
                    return Ok(ProfileMigrationApplyOutcome::StalePreview {
                        code: ProjectWriteErrorCode::StaleApproval,
                        reason,
                    });
                }
                ClosurePublishError::Filesystem(error) => {
                    log::warn!("Profile migration atomic publication failed: {error:#}");
                    return Err(ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::FilesystemFailure,
                    });
                }
            }
        }

        for rel in apply_report.modified_layers {
            changed_paths.push(format!("imports/models/{}/{rel}", request.model_id));
        }
        apply_report.summary
    } else {
        if manifest_changed
            && let Err(error) = publish_manifest_checked_atomic(
                &context.project_root,
                &manifest_candidate,
                &context.manifest_fingerprint,
                "Profile migration",
            )
        {
            match error {
                ClosurePublishError::PreimageConflict(reason) => {
                    return Ok(ProfileMigrationApplyOutcome::StalePreview {
                        code: ProjectWriteErrorCode::StaleApproval,
                        reason,
                    });
                }
                ClosurePublishError::Filesystem(error) => {
                    log::warn!("Profile migration manifest publication failed: {error:#}");
                    return Err(ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::FilesystemFailure,
                    });
                }
            }
        }
        plan.summary
    };

    if manifest_changed {
        changed_paths.push("project.json".to_owned());
    }
    changed_paths.sort();
    changed_paths.dedup();

    if !changed_paths.is_empty() {
        enqueue_model_cache_invalidation(
            service,
            &context.project_root,
            request.model_id,
            "Profile migration",
        );
    }

    purge_stale_profile_cache(
        &context.project_root,
        prior_prov.map(|prov| prov.profile_id.as_str()),
        &plan.target_profile_id,
        plan.target_profile_hash,
        "Profile migration",
    );

    let project = inspection::project_summary_as(
        &manifest_candidate,
        &context.project_root,
        request.project_id,
    )?;

    Ok(ProfileMigrationApplyOutcome::Completed {
        project: Box::new(project),
        model_id: request.model_id,
        summary: final_summary,
        changed_paths,
        prior_profile_hash: prior_prov.map(|prov| prov.profile_hash.clone()),
        applied_profile_hash: plan.target_profile_hash.to_hex(),
    })
}

fn describe_context_staleness(
    context: &ProfileMigrationContext,
    binding: &ProfileMigrationBinding,
) -> Option<String> {
    if context.branch != binding.branch {
        return Some(
            "Active Git branch changed since the profile migration preview was computed."
                .to_owned(),
        );
    }
    if context.head_commit_id != binding.head_commit_id {
        return Some(
            "Repository HEAD changed since the profile migration preview was computed.".to_owned(),
        );
    }
    if context.ours_fingerprint != binding.ours_fingerprint {
        return Some(
            "Local Model working-tree files changed since the profile migration preview was computed."
                .to_owned(),
        );
    }
    if context.manifest_fingerprint != binding.manifest_fingerprint {
        return Some(
            "Project manifest changed since the profile migration preview was computed.".to_owned(),
        );
    }
    let current_prior = context
        .model_entry
        .engineering_profile
        .as_ref()
        .map(|prov| prov.profile_hash.as_str());
    if current_prior != binding.prior_profile_hash.as_deref() {
        return Some(
            "Recorded Model engineering profile provenance changed since preview.".to_owned(),
        );
    }
    None
}

fn describe_target_profile_staleness(
    target_profile: &ValidatedEngineeringProfile,
    binding: &ProfileMigrationBinding,
) -> Option<String> {
    let raw = target_profile.profile();
    let hash_hex = target_profile.profile_hash().to_hex();
    if binding.target_profile_id.as_deref() != Some(raw.profile_id.as_str())
        || binding.target_profile_version.as_deref() != Some(raw.profile_version.as_str())
        || binding.target_profile_hash.as_deref() != Some(hash_hex.as_str())
    {
        return Some(
            "Installed engineering profile changed since the profile migration preview was computed."
                .to_owned(),
        );
    }
    None
}

fn validate_staged_migrated_closure(
    context: &ProfileMigrationContext,
    transaction_dir: &Path,
    staged_dir: &Path,
    source_scope: &SourceDocumentScope,
    target_profile: &ValidatedEngineeringProfile,
) -> std::result::Result<(), String> {
    validate_staged_model_wrapper(
        &context.project_root,
        &context.model_entry,
        transaction_dir,
        "Migrated",
    )?;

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
        .map_err(|err| format!("Staged migrated Model stage failed to open: {err}"))?;
    let errors = stage.composition_errors();
    if !errors.is_empty() {
        return Err(format!(
            "Staged migrated Model closure has composition errors: {errors:?}"
        ));
    }

    let staged_fingerprint = closure_directory_fingerprint(staged_dir)
        .map_err(|err| format!("Failed to fingerprint staged migrated closure: {err:#}"))?;
    let source_proof_hash = HashDigest::from_hex(&staged_fingerprint)
        .map_err(|err| format!("Invalid staged closure fingerprint digest: {err}"))?;
    let input = DerivedExtractionInput {
        source_scope: source_scope.clone(),
        source_proof_hash,
        revision_id: "staged-profile-migration".to_owned(),
        is_dirty_working: true,
        profile: Some(target_profile),
        prior_profile_hash: Some(target_profile.profile_hash()),
        logical_root_dir: Some(staged_dir.to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived =
        extract_derived_index(&stage, &input, &SemanticConfig::default()).map_err(|err| {
            format!("Staged migrated Model failed semantic index extraction: {err:#}")
        })?;
    if derived.has_identity_collisions() {
        return Err(
            "Staged migrated Model closure contains duplicate engineering identities.".to_owned(),
        );
    }
    Ok(())
}
