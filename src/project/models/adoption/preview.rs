//! Read-only immutable generation-bound preview for generic USD selective adoption.

use project_protocol::{
    AdoptionConflictItem, AdoptionDiagnostic, AdoptionDiagnosticSeverity, GenericAdoptionPreview,
    GenericAdoptionPreviewRequest, GenericAdoptionPreviewStatus,
    PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_semantic::{adoption_stability_warnings, preview_selective_adoption};

use super::{
    GENERIC_ADOPTION_CAPABILITY_NOTE, build_preview_binding, build_selective_adoption_spec,
    capture_generic_adoption_context, classify_conflict_block, conflicted_index_conflict,
    map_diagnostic, map_enrichment_error_code, map_matched_prim, map_semantic_conflict,
    model_source_scope, permission_denied_conflict, unsaved_live_edits_conflict,
    validate_protocol_version,
};
use crate::project::service::ProjectApplicationService;

/// Evaluates user-approved selective adoption selectors and property mappings
/// read-only against the current Model closure and returns a generation-bound
/// preview with exact matched prims, blocking conflicts, and stability warnings.
pub(crate) fn preview_generic_adoption(
    service: &ProjectApplicationService,
    request: GenericAdoptionPreviewRequest,
) -> Result<GenericAdoptionPreview, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let context = capture_generic_adoption_context(service, request.project_id, request.model_id)?;
    let source_scope = model_source_scope(request.model_id)?;
    let spec = build_selective_adoption_spec(
        &request.selectors,
        &request.identity_property,
        request.display_name_property.as_ref(),
        request.role,
        request.type_id_property.as_ref(),
    );

    let mut precondition_conflicts: Vec<AdoptionConflictItem> = Vec::new();
    let read_only_reason = context.read_only_reason.clone().unwrap_or_else(|| {
        "Canonical Model closure is read-only; generic selective adoption requires write permission."
            .to_owned()
    });
    if !context.writable_permission {
        precondition_conflicts.push(permission_denied_conflict(&read_only_reason));
    }
    if context.index_has_conflicts {
        precondition_conflicts.push(conflicted_index_conflict());
    }
    if context.has_unsaved_live_edits {
        precondition_conflicts.push(unsaved_live_edits_conflict());
    }

    let (
        matched_prims,
        mut conflicts,
        stability_warnings,
        diagnostics,
        to_enrich_count,
        already_adopted_count,
        untouched_generic_count,
        matched_prim_set_hash,
        semantic_preview_hash,
    ) = if context.owned_usda_layers.is_empty() {
        let warnings = adoption_stability_warnings(&spec.identity_property);
        let diag = vec![AdoptionDiagnostic {
            code: "read_only_non_usda_closure".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: context.entrypoint_name.clone(),
            prim_path: None,
            message: read_only_reason.clone(),
        }];
        let empty_hash = blake3::hash(b"").to_hex().to_string();
        (
            Vec::new(),
            precondition_conflicts,
            warnings,
            diag,
            0_u64,
            0_u64,
            0_u64,
            empty_hash.clone(),
            empty_hash,
        )
    } else {
        let semantic_preview = preview_selective_adoption(
            &context.ours_dir,
            &context.owned_usda_layers,
            &source_scope,
            &spec,
        )
        .map_err(|error| ProjectWriteError::Failed {
            code: map_enrichment_error_code(&error),
        })?;

        let mut combined_conflicts = precondition_conflicts;
        combined_conflicts.extend(semantic_preview.conflicts.iter().map(map_semantic_conflict));

        let matched = semantic_preview
            .matched_prims
            .into_iter()
            .map(map_matched_prim)
            .collect();
        let diags = semantic_preview
            .diagnostics
            .into_iter()
            .map(map_diagnostic)
            .collect();

        (
            matched,
            combined_conflicts,
            semantic_preview.stability_warnings,
            diags,
            semantic_preview.to_enrich_count,
            semantic_preview.already_adopted_count,
            semantic_preview.untouched_generic_count,
            semantic_preview.matched_prim_set_hash.to_hex(),
            semantic_preview.preview_hash.to_hex(),
        )
    };

    conflicts.sort_by(|left, right| {
        left.layer
            .cmp(&right.layer)
            .then_with(|| left.prim_path.cmp(&right.prim_path))
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });

    let binding = build_preview_binding(
        request.project_id,
        request.model_id,
        &context,
        matched_prim_set_hash,
        &semantic_preview_hash,
    );

    let status = if !context.writable_permission {
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            reason: read_only_reason,
        }
    } else if context.index_has_conflicts {
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::ConflictedIndex,
            reason: "Repository index contains unresolved merge conflicts; resolve them before applying generic selective adoption."
                .to_owned(),
        }
    } else if context.has_unsaved_live_edits {
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            reason:
                "Save or discard unsaved viewport edits before applying generic selective adoption."
                    .to_owned(),
        }
    } else if !conflicts.is_empty() {
        let (code, reason) = classify_conflict_block(&conflicts);
        GenericAdoptionPreviewStatus::Blocked { code, reason }
    } else if matched_prims.is_empty() {
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::AdoptionConflict,
            reason: "No writable prims matched the provided selectors.".to_owned(),
        }
    } else {
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count,
            already_adopted_count,
            untouched_generic_count,
        }
    };

    Ok(GenericAdoptionPreview {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id: request.project_id,
        model_id: request.model_id,
        model_name: context.model_entry.display_name,
        status,
        binding,
        selectors: request.selectors,
        identity_property: request.identity_property,
        display_name_property: request.display_name_property,
        role: request.role,
        type_id_property: request.type_id_property,
        matched_prims,
        conflicts,
        stability_warnings,
        diagnostics,
        capability_note: GENERIC_ADOPTION_CAPABILITY_NOTE.to_owned(),
    })
}
