//! Concurrency-checked confirmation and atomic publication for Model reimport.

use std::collections::BTreeMap;
use std::path::Path;

use project_protocol::{
    ProjectWriteError, ProjectWriteErrorCode, ReimportApprovalBinding, ReimportConfirmOutcome,
    ReimportConfirmRequest, ReimportConflictChoice, ReimportConflictItem,
    ReimportConflictResolution,
};
use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_git::{GitRepository as _, RevisionId};
use usd_model::HashDigest;
use usd_project::SourceBaselineAssociation;
use usd_semantic::{ProfileRegistry, SemanticConfig};

use super::merge_layer::{
    analyze_three_way_closures, apply_three_way_merge, compute_changed_relative_paths,
};
use super::{
    PreparedTheirs, ReimportContext, TheirsPreparation, capture_reimport_context,
    check_derived_identity_collisions, effective_reimport_profile_hash,
    extract_closure_derived_index, parse_optional_profile_hash, prepare_theirs_closure,
    resolve_common_profile, validate_protocol_version,
};
use crate::project::models::closure_staging::{
    ClosurePublishError, copy_dir_recursive, enqueue_model_cache_invalidation,
    publish_closure_and_manifest_atomic, purge_stale_profile_cache, transaction_dir,
    validate_staged_model_wrapper,
};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::{ProjectApplicationService, inspection};

/// Validates approval bindings under the Project publication lock, applies
/// resolved three-way edits (or explicit initial re-baseline), retains unmerged
/// incoming source as an immutable Git snapshot, and atomically publishes the
/// canonical Model closure and v3 manifest without creating a normal Git commit.
pub(crate) fn confirm_model_reimport(
    service: &mut ProjectApplicationService,
    request: ReimportConfirmRequest,
    source: &Path,
) -> Result<ReimportConfirmOutcome, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    if request.binding.project_id != request.project_id
        || request.binding.model_id != request.model_id
    {
        return Ok(ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            reason: "Reimport approval binding does not match the requested Project or Model."
                .to_owned(),
        });
    }

    let publisher = service
        .publication_coordinator
        .publisher(request.project_id);
    let _publication = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;

    let mut context = capture_reimport_context(service, request.project_id, request.model_id)?;
    if context.index_has_conflicts {
        return Ok(ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::ConflictedIndex,
            reason: "Repository index contains unresolved merge conflicts; resolve them before confirming reimport."
                .to_owned(),
        });
    }
    if context.has_unsaved_live_edits {
        return Ok(ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            reason: "Save or discard unsaved viewport edits before confirming Model reimport."
                .to_owned(),
        });
    }

    let profiles =
        ProfileRegistry::load_latest_installed().map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let prepared_theirs = match prepare_theirs_closure(
        &context.model_entry,
        &context.ours_entrypoint,
        source,
        &profiles,
    )? {
        TheirsPreparation::Prepared(prepared) => prepared,
        TheirsPreparation::Blocked { code, reason } => {
            return Ok(ReimportConfirmOutcome::Blocked { code, reason });
        }
    };

    if let Some(reason) = check_non_baseline_staleness(&context, &prepared_theirs, &request.binding)
    {
        return Ok(ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            reason,
        });
    }

    let (transaction_dir, _cleanup_guard) = transaction_dir(&context.project_root, "reimport");
    let base_dir = transaction_dir.join("base");
    let verified_baseline = match context.model_entry.source_baseline.clone() {
        None => None,
        Some(baseline) => match context.repository.materialize_source_snapshot(
            &baseline.ref_name,
            &RevisionId::new(baseline.snapshot_id.clone()),
            &base_dir,
        ) {
            Ok(_) => Some(baseline),
            Err(
                usd_git::Error::SourceSnapshotNotFound(_)
                | usd_git::Error::SourceSnapshotMismatch { .. }
                | usd_git::Error::InvalidSourceSnapshotRef(_),
            ) => None,
            Err(_) => {
                return Err(ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::SourceBaselineUnavailable,
                });
            }
        },
    };
    let current_base_snapshot_id = verified_baseline.as_ref().map(|b| b.snapshot_id.clone());
    if current_base_snapshot_id.as_deref() != request.binding.base_snapshot_id.as_deref() {
        return Ok(ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            reason: "Model source baseline changed since the reimport plan was computed."
                .to_owned(),
        });
    }

    let staged_merged_dir = transaction_dir
        .join("imports")
        .join("models")
        .join(request.model_id.to_string());

    let (applied_resolutions, changed_closure_paths) = match verified_baseline {
        None => {
            let fallback_common_profile = resolve_common_profile(
                &profiles,
                &[
                    (&prepared_theirs.dir_path, &prepared_theirs.entrypoint_name),
                    (&context.ours_dir, &context.ours_entrypoint),
                ],
                prepared_theirs.source_extension.as_deref(),
            );
            let effective_profile_hash =
                effective_reimport_profile_hash(&prepared_theirs, fallback_common_profile);
            if effective_profile_hash.as_deref() != request.binding.profile_hash.as_deref() {
                return Ok(ReimportConfirmOutcome::NeedsReplan {
                    code: ProjectWriteErrorCode::ReimportStalePlan,
                    reason:
                        "Installed engineering profile changed since the reimport plan was computed."
                            .to_owned(),
                });
            }
            if !request.allow_initial_rebaseline {
                return Ok(ReimportConfirmOutcome::Blocked {
                    code: ProjectWriteErrorCode::MissingSourceBaseline,
                    reason: "Model has no verified source baseline; explicit initial re-baseline confirmation is required."
                        .to_owned(),
                });
            }
            copy_dir_recursive(&prepared_theirs.dir_path, &staged_merged_dir).map_err(|_| {
                ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                }
            })?;
            let changed = compute_changed_relative_paths(&context.ours_dir, &staged_merged_dir)
                .map_err(|_| ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                })?;
            (0_u64, changed)
        }
        Some(baseline) => {
            let base_fingerprint = closure_directory_fingerprint(&base_dir).map_err(|_| {
                ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::SourceBaselineUnavailable,
                }
            })?;
            let base_entrypoint = if base_dir.join(&context.ours_entrypoint).is_file() {
                context.ours_entrypoint.as_str()
            } else {
                prepared_theirs.entrypoint_name.as_str()
            };
            let common_profile = resolve_common_profile(
                &profiles,
                &[
                    (&prepared_theirs.dir_path, &prepared_theirs.entrypoint_name),
                    (&context.ours_dir, &context.ours_entrypoint),
                    (&base_dir, base_entrypoint),
                ],
                prepared_theirs.source_extension.as_deref(),
            );
            let effective_profile_hash =
                effective_reimport_profile_hash(&prepared_theirs, common_profile);
            if effective_profile_hash.as_deref() != request.binding.profile_hash.as_deref() {
                return Ok(ReimportConfirmOutcome::NeedsReplan {
                    code: ProjectWriteErrorCode::ReimportStalePlan,
                    reason:
                        "Installed engineering profile changed since the reimport plan was computed."
                            .to_owned(),
                });
            }
            let base_prior_profile_hash =
                parse_optional_profile_hash(baseline.profile_hash.as_deref());
            let ours_prior_profile_hash = parse_optional_profile_hash(
                context
                    .model_entry
                    .engineering_profile
                    .as_ref()
                    .map(|profile| profile.profile_hash.as_str()),
            );
            let semantic_config = SemanticConfig::default();

            let derived_base = extract_closure_derived_index(
                &base_dir,
                base_entrypoint,
                request.model_id,
                &base_fingerprint,
                &baseline.snapshot_id,
                false,
                common_profile,
                base_prior_profile_hash,
                &semantic_config,
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
            })?;
            let derived_ours = extract_closure_derived_index(
                &context.ours_dir,
                &context.ours_entrypoint,
                request.model_id,
                &context.ours_fingerprint,
                "working-tree",
                true,
                common_profile,
                ours_prior_profile_hash,
                &semantic_config,
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
            })?;
            let derived_theirs = extract_closure_derived_index(
                &prepared_theirs.dir_path,
                &prepared_theirs.entrypoint_name,
                request.model_id,
                &prepared_theirs.fingerprint,
                "incoming-source",
                false,
                common_profile,
                None,
                &semantic_config,
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
            })?;

            if let Some(reason) =
                check_derived_identity_collisions(&derived_base, &derived_ours, &derived_theirs)
            {
                return Ok(ReimportConfirmOutcome::Blocked {
                    code: ProjectWriteErrorCode::ReimportConflict,
                    reason,
                });
            }

            let diff_config = TypedDiffConfig::default();
            let comparison_ours =
                compare_derived_indices(&derived_base, &derived_ours, &diff_config).map_err(
                    |_| ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::CompositionValidationFailed,
                    },
                )?;
            let comparison_theirs =
                compare_derived_indices(&derived_base, &derived_theirs, &diff_config).map_err(
                    |_| ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::CompositionValidationFailed,
                    },
                )?;

            let migration_unresolved = comparison_ours.summary.migration_unresolved_count
                + comparison_theirs.summary.migration_unresolved_count;
            if migration_unresolved > 0 {
                return Ok(ReimportConfirmOutcome::Blocked {
                    code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                    reason: format!(
                        "Engineering profile migration encountered {migration_unresolved} unresolved identity mapping(s); resolve missing or ambiguous native IDs before confirming reimport."
                    ),
                });
            }

            let analysis = analyze_three_way_closures(
                &base_dir,
                &context.ours_dir,
                &prepared_theirs.dir_path,
                &comparison_ours,
                &comparison_theirs,
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::CompositionValidationFailed,
            })?;

            if let Some(reason) = analysis.blocking_reason {
                return Ok(ReimportConfirmOutcome::Blocked {
                    code: ProjectWriteErrorCode::ReimportConflict,
                    reason,
                });
            }

            let resolution_map =
                match validate_resolutions(&analysis.conflicts, &request.resolutions) {
                    Ok(map) => map,
                    Err(reason) => {
                        return Ok(ReimportConfirmOutcome::Blocked {
                            code: ProjectWriteErrorCode::ReimportConflict,
                            reason,
                        });
                    }
                };
            let applied = analysis.conflicts.len() as u64;
            let changed = apply_three_way_merge(
                &base_dir,
                &context.ours_dir,
                &prepared_theirs.dir_path,
                &analysis,
                &resolution_map,
                &staged_merged_dir,
            )
            .map_err(|error| {
                log::warn!("Model reimport merge application failed: {error:#}");
                ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::CompositionValidationFailed,
                }
            })?;
            (applied, changed)
        }
    };

    if let Err(reason) = validate_staged_merged_closure(
        &context,
        &transaction_dir,
        &staged_merged_dir,
        &prepared_theirs,
        &profiles,
    ) {
        return Ok(ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
            reason,
        });
    }

    // Step 1: Retain unmerged normalized Theirs (never merged Ours) as an
    // immutable Git source snapshot before touching canonical files or manifest.
    let provenance_message = format!(
        "Source baseline snapshot for model {} ({})",
        request.model_id, context.model_entry.display_name
    );
    let new_snapshot = context
        .repository
        .create_source_snapshot(
            &request.model_id.to_string(),
            &prepared_theirs.dir_path,
            &provenance_message,
        )
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;

    let theirs_profile_hash = prepared_theirs
        .engineering_profile
        .as_ref()
        .map(|profile| profile.profile_hash.clone());
    let new_association = SourceBaselineAssociation {
        snapshot_id: new_snapshot.snapshot_id.as_str().to_owned(),
        ref_name: new_snapshot.ref_name.clone(),
        source_fingerprint: prepared_theirs.fingerprint.clone(),
        profile_hash: theirs_profile_hash,
        normalization_recipe_hash: prepared_theirs
            .engineering_profile
            .as_ref()
            .and_then(|profile| profile.normalization_recipe_hash.clone()),
        source_document_scope: format!("model:{}", request.model_id),
    };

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
    entry.source_baseline = Some(new_association);
    entry.engineering_profile = match (
        &entry.engineering_profile,
        prepared_theirs.engineering_profile.clone(),
    ) {
        (Some(existing), Some(next)) if existing.profile_hash != next.profile_hash => {
            Some(existing.with_migrated_profile(next))
        }
        (Some(existing), Some(mut next)) => {
            next.previous_profiles = existing.previous_profiles.clone();
            Some(next)
        }
        (None, Some(next)) => Some(next),
        (_, None) => None,
    };
    let applied_profile = entry.engineering_profile.clone();
    manifest_candidate
        .validate()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;
    let manifest_changed =
        manifest_candidate.canonicalized() != context.manifest.raw().canonicalized();

    // Step 2: Atomically replace the canonical Model import closure and manifest
    // with preimage revalidation, backup, and rollback on failure.
    if let Err(error) = publish_closure_and_manifest_atomic(
        &context.project_root,
        &context.ours_dir,
        &staged_merged_dir,
        &transaction_dir,
        &manifest_candidate,
        manifest_changed,
        &context.ours_fingerprint,
        &context.manifest_fingerprint,
        "Model reimport",
    ) {
        match error {
            ClosurePublishError::PreimageConflict(reason) => {
                return Ok(ReimportConfirmOutcome::NeedsReplan {
                    code: ProjectWriteErrorCode::ReimportStalePlan,
                    reason,
                });
            }
            ClosurePublishError::Filesystem(error) => {
                log::warn!("Model reimport atomic publication failed: {error:#}");
                return Err(ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                });
            }
        }
    }

    // Step 3: Enqueue cache invalidation for the Model, ProjectRoot, and all
    // transitive referencing Scenes, and surgically purge stale profile semantic
    // cache rows when the Model's engineering profile upgraded.
    enqueue_model_cache_invalidation(
        service,
        &context.project_root,
        request.model_id,
        "Model reimport",
    );
    if let Some(applied) = applied_profile.as_ref()
        && let Some(prior) = context.model_entry.engineering_profile.as_ref()
        && (prior.profile_hash != applied.profile_hash || prior.profile_id != applied.profile_id)
        && let Ok(active_hash) = HashDigest::from_hex(&applied.profile_hash)
    {
        purge_stale_profile_cache(
            &context.project_root,
            Some(prior.profile_id.as_str()),
            &applied.profile_id,
            active_hash,
            "Model reimport",
        );
    }

    let mut changed_paths: Vec<String> = changed_closure_paths
        .into_iter()
        .map(|rel| format!("imports/models/{}/{rel}", request.model_id))
        .collect();
    if manifest_changed {
        changed_paths.push("project.json".to_owned());
    }
    changed_paths.sort();
    changed_paths.dedup();

    let project = inspection::project_summary_as(
        &manifest_candidate,
        &context.project_root,
        request.project_id,
    )?;

    Ok(ReimportConfirmOutcome::Completed {
        project,
        model_id: request.model_id,
        new_baseline_snapshot_id: new_snapshot.snapshot_id.as_str().to_owned(),
        new_baseline_ref: new_snapshot.ref_name,
        applied_resolutions,
        changed_paths,
    })
}

fn check_non_baseline_staleness(
    context: &ReimportContext,
    prepared_theirs: &PreparedTheirs,
    binding: &ReimportApprovalBinding,
) -> Option<String> {
    if context.branch != binding.branch {
        return Some("Active Git branch changed since the reimport plan was computed.".to_owned());
    }
    if context.head_commit_id != binding.head_commit_id {
        return Some("Repository HEAD changed since the reimport plan was computed.".to_owned());
    }
    if context.index_fingerprint != binding.index_fingerprint {
        return Some("Repository index changed since the reimport plan was computed.".to_owned());
    }
    if context.manifest_fingerprint != binding.manifest_fingerprint {
        return Some("Project manifest changed since the reimport plan was computed.".to_owned());
    }
    if context.ours_fingerprint != binding.ours_fingerprint {
        return Some(
            "Local Model working-tree files changed since the reimport plan was computed."
                .to_owned(),
        );
    }
    if context.ours_live_revisions != binding.ours_live_revisions {
        return Some(
            "Live unsaved scene edits changed since the reimport plan was computed.".to_owned(),
        );
    }
    if prepared_theirs.fingerprint != binding.theirs_fingerprint {
        return Some(
            "Incoming source file contents changed since the reimport plan was computed."
                .to_owned(),
        );
    }
    None
}

fn validate_resolutions(
    conflicts: &[ReimportConflictItem],
    resolutions: &[ReimportConflictResolution],
) -> std::result::Result<BTreeMap<String, ReimportConflictChoice>, String> {
    let mut map = BTreeMap::new();
    for resolution in resolutions {
        if map
            .insert(resolution.conflict_id.clone(), resolution.choice)
            .is_some()
        {
            return Err(format!(
                "Duplicate resolution supplied for conflict '{}'.",
                resolution.conflict_id
            ));
        }
    }

    let mut expected_ids = BTreeMap::new();
    for conflict in conflicts {
        expected_ids.insert(conflict.conflict_id.as_str(), conflict);
        let Some(choice) = map.get(&conflict.conflict_id) else {
            return Err(format!(
                "Missing resolution for reimport conflict '{}' ({}).",
                conflict.conflict_id, conflict.summary
            ));
        };
        if !conflict.allowed_choices.contains(choice) {
            return Err(format!(
                "Resolution '{choice:?}' is not allowed for conflict '{}'.",
                conflict.conflict_id
            ));
        }
    }

    for provided_id in map.keys() {
        if !expected_ids.contains_key(provided_id.as_str()) {
            return Err(format!(
                "Unknown resolution supplied for non-existent conflict '{provided_id}'."
            ));
        }
    }

    Ok(map)
}

fn validate_staged_merged_closure(
    context: &ReimportContext,
    transaction_dir: &Path,
    staged_merged_dir: &Path,
    prepared_theirs: &PreparedTheirs,
    profiles: &ProfileRegistry,
) -> std::result::Result<(), String> {
    let merged_entrypoint = if staged_merged_dir.join(&context.ours_entrypoint).is_file() {
        context.ours_entrypoint.as_str()
    } else {
        prepared_theirs.entrypoint_name.as_str()
    };

    validate_staged_model_wrapper(
        &context.project_root,
        &context.model_entry,
        transaction_dir,
        "Merged",
    )?;

    let merged_fingerprint = closure_directory_fingerprint(staged_merged_dir)
        .map_err(|err| format!("Failed to fingerprint merged closure: {err:#}"))?;
    let common_profile = resolve_common_profile(
        profiles,
        &[(staged_merged_dir, merged_entrypoint)],
        prepared_theirs.source_extension.as_deref(),
    );
    let derived = extract_closure_derived_index(
        staged_merged_dir,
        merged_entrypoint,
        context.model_entry.id,
        &merged_fingerprint,
        "staged-merged",
        false,
        common_profile,
        None,
        &SemanticConfig::default(),
    )
    .map_err(|err| format!("Merged Model closure failed semantic validation: {err:#}"))?;
    if derived.has_identity_collisions() {
        return Err("Merged Model closure contains duplicate engineering identities.".to_owned());
    }
    Ok(())
}
