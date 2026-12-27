//! Strictly read-only planning for identity-aware three-way Model reimport.

use std::path::Path;

use project_protocol::{
    PROJECT_REIMPORT_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode, ReimportPlan,
    ReimportPlanRequest, ReimportPlanStatus,
};
use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_git::{GitRepository as _, RevisionId};
use usd_semantic::{ProfileRegistry, SemanticConfig};

use super::merge_layer::analyze_three_way_closures;
use super::{
    TheirsPreparation, append_profile_migration_diagnostics, build_approval_binding,
    capture_reimport_context, check_derived_identity_collisions, effective_reimport_profile_hash,
    extract_closure_derived_index, parse_optional_profile_hash, prepare_theirs_closure,
    resolve_common_profile, validate_protocol_version,
};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::ProjectApplicationService;

const MISSING_BASELINE_REASON: &str = "Model has no immutable source baseline on this branch. Confirm initial re-baseline to record this source without fabricating history from local edits.";
const UNVERIFIABLE_BASELINE_REASON: &str = "Recorded source baseline snapshot is unavailable or unverifiable in Git storage. Confirm explicit re-baseline to establish a new source baseline.";

/// Computes a deterministic, read-only three-way reimport plan for a registered
/// Project Model without mutating the working tree, manifest, or Git storage.
pub(crate) fn plan_model_reimport(
    service: &ProjectApplicationService,
    request: ReimportPlanRequest,
    source: &Path,
) -> Result<ReimportPlan, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let context = capture_reimport_context(service, request.project_id, request.model_id)?;
    let model_name = context.model_entry.display_name.clone();

    if context.index_has_conflicts {
        let binding = build_approval_binding(
            request.project_id,
            &context,
            context
                .model_entry
                .source_baseline
                .as_ref()
                .map(|b| b.snapshot_id.clone()),
            String::new(),
            None,
        );
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::ConflictedIndex,
                reason: "Repository index contains unresolved merge conflicts; resolve them before reimporting a Model."
                    .to_owned(),
            },
            binding,
            comparison_ours: None,
            comparison_theirs: None,
            diagnostics: Vec::new(),
        });
    }

    if context.has_unsaved_live_edits {
        let binding = build_approval_binding(
            request.project_id,
            &context,
            context
                .model_entry
                .source_baseline
                .as_ref()
                .map(|b| b.snapshot_id.clone()),
            String::new(),
            None,
        );
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::DirtyWorkingTree,
                reason: "Save or discard unsaved viewport edits before reimporting this Model."
                    .to_owned(),
            },
            binding,
            comparison_ours: None,
            comparison_theirs: None,
            diagnostics: Vec::new(),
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
            let binding = build_approval_binding(
                request.project_id,
                &context,
                context
                    .model_entry
                    .source_baseline
                    .as_ref()
                    .map(|b| b.snapshot_id.clone()),
                String::new(),
                None,
            );
            return Ok(ReimportPlan {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id: request.project_id,
                model_id: request.model_id,
                model_name,
                status: ReimportPlanStatus::Blocked { code, reason },
                binding,
                comparison_ours: None,
                comparison_theirs: None,
                diagnostics: Vec::new(),
            });
        }
    };

    let fallback_common_profile = resolve_common_profile(
        &profiles,
        &[
            (&prepared_theirs.dir_path, &prepared_theirs.entrypoint_name),
            (&context.ours_dir, &context.ours_entrypoint),
        ],
        prepared_theirs.source_extension.as_deref(),
    );
    let fallback_profile_hash =
        effective_reimport_profile_hash(&prepared_theirs, fallback_common_profile);
    let mut diagnostics = Vec::new();

    let Some(baseline) = context.model_entry.source_baseline.clone() else {
        let binding = build_approval_binding(
            request.project_id,
            &context,
            None,
            prepared_theirs.fingerprint,
            fallback_profile_hash,
        );
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::MissingBase {
                reason: MISSING_BASELINE_REASON.to_owned(),
                rebaseline_supported: true,
            },
            binding,
            comparison_ours: None,
            comparison_theirs: None,
            diagnostics,
        });
    };

    let expected_snapshot = RevisionId::new(baseline.snapshot_id.clone());
    let base_temp = tempfile::Builder::new()
        .prefix("nemeton-reimport-base-")
        .tempdir()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let base_dir = base_temp.path().join("base");
    match context.repository.materialize_source_snapshot(
        &baseline.ref_name,
        &expected_snapshot,
        &base_dir,
    ) {
        Ok(_) => {}
        Err(
            error @ (usd_git::Error::SourceSnapshotNotFound(_)
            | usd_git::Error::SourceSnapshotMismatch { .. }
            | usd_git::Error::InvalidSourceSnapshotRef(_)),
        ) => {
            diagnostics.push(format!("source baseline verification failed: {error}"));
            let binding = build_approval_binding(
                request.project_id,
                &context,
                None,
                prepared_theirs.fingerprint,
                fallback_profile_hash,
            );
            return Ok(ReimportPlan {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id: request.project_id,
                model_id: request.model_id,
                model_name,
                status: ReimportPlanStatus::MissingBase {
                    reason: UNVERIFIABLE_BASELINE_REASON.to_owned(),
                    rebaseline_supported: true,
                },
                binding,
                comparison_ours: None,
                comparison_theirs: None,
                diagnostics,
            });
        }
        Err(_) => {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::SourceBaselineUnavailable,
            });
        }
    }
    let base_fingerprint =
        closure_directory_fingerprint(&base_dir).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::SourceBaselineUnavailable,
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
    let effective_profile_hash = effective_reimport_profile_hash(&prepared_theirs, common_profile);
    let base_prior_profile_hash = parse_optional_profile_hash(baseline.profile_hash.as_deref());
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
        context.model_entry.id,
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
        context.model_entry.id,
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
        context.model_entry.id,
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

    let binding = build_approval_binding(
        request.project_id,
        &context,
        Some(baseline.snapshot_id.clone()),
        prepared_theirs.fingerprint,
        effective_profile_hash,
    );

    if let Some(reason) =
        check_derived_identity_collisions(&derived_base, &derived_ours, &derived_theirs)
    {
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::ReimportConflict,
                reason,
            },
            binding,
            comparison_ours: None,
            comparison_theirs: None,
            diagnostics,
        });
    }

    let diff_config = TypedDiffConfig::default();
    let comparison_ours = compare_derived_indices(&derived_base, &derived_ours, &diff_config)
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
        })?;
    let comparison_theirs = compare_derived_indices(&derived_base, &derived_theirs, &diff_config)
        .map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CompositionValidationFailed,
    })?;

    append_profile_migration_diagnostics("ours", &comparison_ours, &mut diagnostics);
    append_profile_migration_diagnostics("theirs", &comparison_theirs, &mut diagnostics);

    let migration_unresolved = comparison_ours.summary.migration_unresolved_count
        + comparison_theirs.summary.migration_unresolved_count;
    if migration_unresolved > 0 {
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
                reason: format!(
                    "Engineering profile migration encountered {migration_unresolved} unresolved identity mapping(s); resolve missing or ambiguous native IDs before reimporting."
                ),
            },
            binding,
            comparison_ours: Some(comparison_ours),
            comparison_theirs: Some(comparison_theirs),
            diagnostics,
        });
    }

    let analysis = analyze_three_way_closures(
        &base_dir,
        &context.ours_dir,
        &prepared_theirs.dir_path,
        &comparison_ours,
        &comparison_theirs,
    )
    .map_err(|error| {
        log::warn!("Model reimport three-way analysis failed: {error:#}");
        ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::CompositionValidationFailed,
        }
    })?;

    if let Some(reason) = analysis.blocking_reason {
        return Ok(ReimportPlan {
            protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name,
            status: ReimportPlanStatus::Blocked {
                code: ProjectWriteErrorCode::ReimportConflict,
                reason,
            },
            binding,
            comparison_ours: None,
            comparison_theirs: None,
            diagnostics,
        });
    }

    let status = if analysis.conflicts.is_empty() {
        ReimportPlanStatus::Ready {
            auto_accepted_theirs_count: analysis.auto_accepted_theirs_count,
            preserved_ours_count: analysis.preserved_ours_count,
            already_consistent_count: analysis.already_consistent_count,
            accepted_retessellation_count: analysis.accepted_retessellation_count,
        }
    } else {
        ReimportPlanStatus::Conflicts {
            conflicts: analysis.conflicts,
            auto_accepted_theirs_count: analysis.auto_accepted_theirs_count,
            preserved_ours_count: analysis.preserved_ours_count,
            already_consistent_count: analysis.already_consistent_count,
            accepted_retessellation_count: analysis.accepted_retessellation_count,
        }
    };

    Ok(ReimportPlan {
        protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
        project_id: request.project_id,
        model_id: request.model_id,
        model_name,
        status,
        binding,
        comparison_ours: Some(comparison_ours),
        comparison_theirs: Some(comparison_theirs),
        diagnostics,
    })
}
