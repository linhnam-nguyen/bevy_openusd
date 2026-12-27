//! Strictly read-only preview for latest-profile migration over a Project Model.

use project_protocol::{
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, ProfileMigrationPreview,
    ProfileMigrationPreviewRequest, ProfileMigrationStatus, ProjectWriteError,
    ProjectWriteErrorCode,
};
use usd_model::ProfileMigrationSummary;
use usd_semantic::{ProfileRegistry, plan_profile_migration};

use super::{
    OwnedLayerProfileMatch, build_migration_binding, build_updated_provenance,
    capture_profile_migration_context, map_enrichment_error_code, match_owned_layers_profile,
    model_source_scope, parse_prior_profile_hash, prior_profile_badge, target_profile_badge,
    validate_protocol_version,
};
use crate::project::service::ProjectApplicationService;

/// Computes a strictly read-only, immutable-binding preview describing how
/// upgrading a registered Project Model to the latest installed engineering
/// profile affects canonical `.usda` layers and manifest provenance.
pub(crate) fn preview_profile_migration(
    service: &ProjectApplicationService,
    request: ProfileMigrationPreviewRequest,
) -> Result<ProfileMigrationPreview, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let registry =
        ProfileRegistry::load_latest_installed().map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    let context = capture_profile_migration_context(service, request.project_id, request.model_id)?;
    let prior_badge = prior_profile_badge(context.model_entry.engineering_profile.as_ref());
    let model_name = context.model_entry.display_name.clone();

    if context.index_has_conflicts {
        return Ok(build_non_migrating_preview(
            &request,
            &context,
            model_name,
            prior_badge,
            ProfileMigrationStatus::Blocked {
                code: ProjectWriteErrorCode::ConflictedIndex,
                reason: "Repository index contains unresolved merge conflicts; resolve them before migrating engineering profiles."
                    .to_owned(),
            },
            Vec::new(),
        ));
    }

    if context.has_unsaved_live_edits {
        return Ok(build_non_migrating_preview(
            &request,
            &context,
            model_name,
            prior_badge,
            ProfileMigrationStatus::Blocked {
                code: ProjectWriteErrorCode::DirtyWorkingTree,
                reason:
                    "Save or discard unsaved viewport edits before migrating engineering profiles."
                        .to_owned(),
            },
            Vec::new(),
        ));
    }

    if context.owned_usda_layers.is_empty() {
        return Ok(build_non_migrating_preview(
            &request,
            &context,
            model_name,
            prior_badge,
            ProfileMigrationStatus::GenericOrNoMatchingProfile {
                reason: "Model closure contains no writable canonical .usda layers; packaged and generic models remain untouched."
                    .to_owned(),
            },
            Vec::new(),
        ));
    }

    if !context.writable_permission {
        let reason = context.read_only_reason.clone().unwrap_or_else(|| {
            "Canonical Model closure is read-only; profile migration requires write permission."
                .to_owned()
        });
        return Ok(build_non_migrating_preview(
            &request,
            &context,
            model_name,
            prior_badge,
            ProfileMigrationStatus::Blocked {
                code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
                reason,
            },
            Vec::new(),
        ));
    }

    let target_profile = match match_owned_layers_profile(&context, &registry)? {
        OwnedLayerProfileMatch::Matched(profile) => profile,
        OwnedLayerProfileMatch::GenericOrNoMatch { reason } => {
            return Ok(build_non_migrating_preview(
                &request,
                &context,
                model_name,
                prior_badge,
                ProfileMigrationStatus::GenericOrNoMatchingProfile { reason },
                Vec::new(),
            ));
        }
        OwnedLayerProfileMatch::AmbiguousOrMixed { reason } => {
            return Ok(build_non_migrating_preview(
                &request,
                &context,
                model_name,
                prior_badge,
                ProfileMigrationStatus::Blocked {
                    code: ProjectWriteErrorCode::CompositionValidationFailed,
                    reason,
                },
                Vec::new(),
            ));
        }
    };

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

    let plan = prepared.plan();
    let target_badge = Some(target_profile_badge(target_profile));
    let binding = build_migration_binding(
        request.project_id,
        request.model_id,
        &context,
        Some(target_profile),
        plan.plan_hash.to_hex(),
    );

    let updated_prov = build_updated_provenance(prior_prov, plan);
    let manifest_will_change = prior_prov != Some(&updated_prov);

    let mut affected_paths: Vec<String> = plan
        .affected_layers
        .iter()
        .map(|rel| format!("imports/models/{}/{rel}", request.model_id))
        .collect();
    if manifest_will_change {
        affected_paths.push("project.json".to_owned());
    }
    affected_paths.sort();
    affected_paths.dedup();

    let status = if plan.summary.unresolved_count > 0 || !plan.blocking_conflicts.is_empty() {
        let count = plan
            .summary
            .unresolved_count
            .max(plan.blocking_conflicts.len());
        ProfileMigrationStatus::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            reason: format!(
                "Profile migration is blocked by {count} unresolved prim identity mapping(s) or conflict(s)."
            ),
        }
    } else if prior_hash == Some(plan.target_profile_hash)
        && !plan.requires_canonical_usda_write
        && !manifest_will_change
    {
        ProfileMigrationStatus::UpToDate
    } else {
        ProfileMigrationStatus::MigrationAvailable
    };

    let diagnostics = plan.summary.diagnostics.clone();

    Ok(ProfileMigrationPreview {
        protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
        project_id: request.project_id,
        model_id: request.model_id,
        model_name,
        status,
        prior_profile: prior_badge,
        target_profile: target_badge,
        summary: plan.summary.clone(),
        affected_paths,
        untouched_generic_adoption_count: plan.untouched_generic_adoption_count as u64,
        requires_canonical_usda_write: plan.requires_canonical_usda_write,
        binding,
        diagnostics,
    })
}

fn build_non_migrating_preview(
    request: &ProfileMigrationPreviewRequest,
    context: &super::ProfileMigrationContext,
    model_name: String,
    prior_profile: Option<project_protocol::ProfileProvenanceBadge>,
    status: ProfileMigrationStatus,
    diagnostics: Vec<String>,
) -> ProfileMigrationPreview {
    let empty_plan_hash = blake3::hash(b"").to_hex().to_string();
    let binding = build_migration_binding(
        request.project_id,
        request.model_id,
        context,
        None,
        empty_plan_hash,
    );
    let prior_prov = context.model_entry.engineering_profile.as_ref();
    let summary = ProfileMigrationSummary {
        prior_profile_id: prior_prov.map(|p| p.profile_id.clone()),
        prior_profile_version: prior_prov.map(|p| p.profile_version.clone()),
        prior_profile_hash: parse_prior_profile_hash(prior_prov),
        ..ProfileMigrationSummary::default()
    };
    ProfileMigrationPreview {
        protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
        project_id: request.project_id,
        model_id: request.model_id,
        model_name,
        status,
        prior_profile,
        target_profile: None,
        summary,
        affected_paths: Vec::new(),
        untouched_generic_adoption_count: 0,
        requires_canonical_usda_write: false,
        binding,
        diagnostics,
    }
}
