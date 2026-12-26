//! Concurrency-checked confirmation and atomic publication for Model reimport.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use openusd::usd::{PrimPredicate, Stage};
use project_protocol::{
    ProjectWriteError, ProjectWriteErrorCode, ReimportApprovalBinding, ReimportConfirmOutcome,
    ReimportConfirmRequest, ReimportConflictChoice, ReimportConflictItem,
    ReimportConflictResolution,
};
use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_git::{GitRepository as _, RevisionId};
use usd_project::SourceBaselineAssociation;
use usd_semantic::{ProfileRegistry, SemanticConfig};
use uuid::Uuid;

use super::merge_layer::{
    analyze_three_way_closures, apply_three_way_merge, compute_changed_relative_paths,
};
use super::{
    PreparedTheirs, ReimportContext, TheirsPreparation, capture_reimport_context,
    check_derived_identity_collisions, extract_closure_derived_index, prepare_theirs_closure,
    resolve_common_profile, validate_protocol_version,
};
use crate::cache::ProjectCacheTarget;
use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::scene::timeline::{restore_timeline_preimage, sync_file_durable};
use crate::project::service::{ProjectApplicationService, inspection};
use crate::project::storage::ProjectStorageLayout;

const PROJECT_METADATA_DIRECTORY: &str = ".usdhub";
const TRANSACTIONS_DIRECTORY: &str = ".transactions";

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

    let theirs_profile_hash = prepared_theirs
        .engineering_profile
        .as_ref()
        .map(|profile| profile.profile_hash.clone());

    if let Some(reason) = check_non_baseline_staleness(
        &context,
        &prepared_theirs,
        theirs_profile_hash.as_deref(),
        &request.binding,
    ) {
        return Ok(ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            reason,
        });
    }

    let transaction_dir = context
        .project_root
        .join(PROJECT_METADATA_DIRECTORY)
        .join(TRANSACTIONS_DIRECTORY)
        .join(format!("reimport-{}", Uuid::new_v4()));
    let _cleanup_guard = TransactionCleanupGuard {
        path: transaction_dir.clone(),
    };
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
            let semantic_config = SemanticConfig::default();

            let derived_base = extract_closure_derived_index(
                &base_dir,
                base_entrypoint,
                request.model_id,
                &base_fingerprint,
                &baseline.snapshot_id,
                false,
                common_profile,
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
    entry.engineering_profile = prepared_theirs.engineering_profile.clone();
    manifest_candidate
        .validate()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;
    let manifest_changed =
        manifest_candidate.canonicalized() != context.manifest.raw().canonicalized();

    // Step 2: Atomically replace the canonical Model import closure and manifest
    // with preimage backup and rollback on failure.
    publish_merged_closure_and_manifest(
        &context.project_root,
        &context.ours_dir,
        &staged_merged_dir,
        &transaction_dir,
        &manifest_candidate,
        manifest_changed,
    )
    .map_err(|error| {
        log::warn!("Model reimport atomic publication failed: {error:#}");
        ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        }
    })?;

    // Step 3: Enqueue cache invalidation for the Model, ProjectRoot, and all
    // transitive referencing Scenes.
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
        log::warn!("Model reimport published; cache warm enqueue deferred: {error:#}");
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
    theirs_profile_hash: Option<&str>,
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
    if theirs_profile_hash != binding.profile_hash.as_deref() {
        return Some(
            "Installed engineering profile changed since the reimport plan was computed."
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
    let layout = ProjectStorageLayout::new(&context.project_root);
    let existing_wrapper = layout.canonical_model_wrapper_path(&context.model_entry);
    let merged_entrypoint = if staged_merged_dir.join(&context.ours_entrypoint).is_file() {
        context.ours_entrypoint.as_str()
    } else {
        prepared_theirs.entrypoint_name.as_str()
    };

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
            .map_err(|err| format!("Merged Model wrapper failed to open: {err}"))?;
        stage
            .traverse(PrimPredicate::ALL, |_| {})
            .map_err(|err| format!("Merged Model wrapper traversal failed: {err}"))?;
        let errors = stage.composition_errors();
        if !errors.is_empty() {
            return Err(format!(
                "Merged Model wrapper has composition errors: {errors:?}"
            ));
        }
    }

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
        &SemanticConfig::default(),
    )
    .map_err(|err| format!("Merged Model closure failed semantic validation: {err:#}"))?;
    if derived.has_identity_collisions() {
        return Err("Merged Model closure contains duplicate engineering identities.".to_owned());
    }
    Ok(())
}

fn publish_merged_closure_and_manifest(
    project_root: &Path,
    ours_dir: &Path,
    staged_merged_dir: &Path,
    transaction_dir: &Path,
    manifest_candidate: &usd_project::ProjectManifestV1,
    manifest_changed: bool,
) -> Result<()> {
    let manifest_file = manifest_path(project_root);
    let manifest_backup = transaction_dir.join("manifest-preimage.json");
    fs::copy(&manifest_file, &manifest_backup).context("capture Project manifest preimage")?;
    sync_file_durable(&manifest_backup)?;

    let backup_ours_dir = transaction_dir.join("ours-backup");
    let mut swapped_closure = false;

    let result = (|| -> Result<()> {
        ensure!(
            ours_dir.is_dir(),
            "canonical Model import directory is missing before swap"
        );
        fs::rename(ours_dir, &backup_ours_dir)
            .context("move existing canonical Model closure to transaction backup")?;
        if let Err(error) = fs::rename(staged_merged_dir, ours_dir) {
            let _ = fs::rename(&backup_ours_dir, ours_dir);
            return Err(error).context("publish staged merged Model closure");
        }
        swapped_closure = true;

        if manifest_changed {
            ManifestStore::write_manifest_atomic(project_root, manifest_candidate)
                .context("publish updated Project manifest after Model reimport")?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        let mut rollback_errors = Vec::new();
        if swapped_closure {
            if ours_dir.exists() {
                if let Err(rm_err) = fs::remove_dir_all(ours_dir) {
                    rollback_errors.push(format!("remove published closure: {rm_err}"));
                }
            }
            if backup_ours_dir.exists() {
                if let Err(restore_err) = fs::rename(&backup_ours_dir, ours_dir) {
                    rollback_errors.push(format!("restore original closure: {restore_err}"));
                }
            }
        }
        if let Err(restore_err) = restore_timeline_preimage(&manifest_file, &manifest_backup) {
            rollback_errors.push(format!("restore manifest preimage: {restore_err:#}"));
        }
        if !rollback_errors.is_empty() {
            return Err(error.context(format!(
                "Model reimport rollback incomplete: {}",
                rollback_errors.join("; ")
            )));
        }
        return Err(error);
    }

    Ok(())
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let mut entries = fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let src_path = entry.path();
        let dst_path = destination.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to copy symlink '{}'",
            src_path.display()
        );
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

struct TransactionCleanupGuard {
    path: std::path::PathBuf,
}

impl Drop for TransactionCleanupGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
