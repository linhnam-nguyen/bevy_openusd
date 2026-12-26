//! Read-only hierarchy, proposal, and property inspection for generic USD selective adoption.

use project_protocol::{
    AdoptionDiagnostic, AdoptionDiagnosticSeverity, GenericAdoptionInspectRequest,
    GenericAdoptionInspection, PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, ProjectWriteError,
};
use usd_semantic::inspect_generic_adoption_closure;

use super::{
    capture_generic_adoption_context, map_boundary_proposal, map_diagnostic,
    map_enrichment_error_code, map_property_descriptor, map_subtree_summary,
    validate_protocol_version,
};
use crate::project::service::ProjectApplicationService;

/// Inspects a registered Project Model read-only to surface inspectable subtrees,
/// deterministic bottom-up boundary proposals, candidate properties, and write-permission
/// status without mutating the working tree, manifest, Git repository, or caches.
pub(crate) fn inspect_generic_adoption(
    service: &ProjectApplicationService,
    request: GenericAdoptionInspectRequest,
) -> Result<GenericAdoptionInspection, ProjectWriteError> {
    validate_protocol_version(request.protocol_version)?;
    let context = capture_generic_adoption_context(service, request.project_id, request.model_id)?;

    let mut context_diagnostics = Vec::new();
    if context.index_has_conflicts {
        context_diagnostics.push(AdoptionDiagnostic {
            code: "conflicted_index".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: None,
            prim_path: None,
            message: "Repository index contains unresolved merge conflicts; resolve them before applying generic selective adoption."
                .to_owned(),
        });
    }
    if context.has_unsaved_live_edits {
        context_diagnostics.push(AdoptionDiagnostic {
            code: "unsaved_live_edits".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: None,
            prim_path: None,
            message: "Unsaved live viewport edits are present; save or discard them before applying generic selective adoption."
                .to_owned(),
        });
    }

    if context.owned_usda_layers.is_empty() {
        let message = context
            .read_only_reason
            .clone()
            .unwrap_or_else(|| "Model closure contains no editable .usda layers.".to_owned());
        context_diagnostics.push(AdoptionDiagnostic {
            code: "read_only_non_usda_closure".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: context.entrypoint_name.clone(),
            prim_path: None,
            message,
        });
        return Ok(GenericAdoptionInspection {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: request.project_id,
            model_id: request.model_id,
            model_name: context.model_entry.display_name,
            source_generation: context.source_generation,
            writable_permission: false,
            read_only_reason: context.read_only_reason,
            total_inspected_prims: 0,
            writable_prim_count: 0,
            already_adopted_prim_count: 0,
            read_only_or_proxy_prim_count: 0,
            subtrees: Vec::new(),
            proposals: Vec::new(),
            available_properties: Vec::new(),
            diagnostics: context_diagnostics,
        });
    }

    if !context.writable_permission {
        context_diagnostics.push(AdoptionDiagnostic {
            code: "read_only_permission".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: None,
            prim_path: None,
            message: context.read_only_reason.clone().unwrap_or_else(|| {
                "Model closure is read-only; generic selective adoption cannot write canonical layers."
                    .to_owned()
            }),
        });
    }

    let report = inspect_generic_adoption_closure(&context.ours_dir, &context.owned_usda_layers)
        .map_err(|error| ProjectWriteError::Failed {
            code: map_enrichment_error_code(&error),
        })?;

    let mut diagnostics: Vec<AdoptionDiagnostic> =
        report.diagnostics.into_iter().map(map_diagnostic).collect();
    diagnostics.extend(context_diagnostics);

    Ok(GenericAdoptionInspection {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id: request.project_id,
        model_id: request.model_id,
        model_name: context.model_entry.display_name,
        source_generation: context.source_generation,
        writable_permission: context.writable_permission,
        read_only_reason: context.read_only_reason,
        total_inspected_prims: report.total_inspected_prims,
        writable_prim_count: report.writable_prim_count,
        already_adopted_prim_count: report.already_adopted_prim_count,
        read_only_or_proxy_prim_count: report.read_only_or_proxy_prim_count,
        subtrees: report
            .subtrees
            .into_iter()
            .map(map_subtree_summary)
            .collect(),
        proposals: report
            .proposals
            .into_iter()
            .map(map_boundary_proposal)
            .collect(),
        available_properties: report
            .available_properties
            .into_iter()
            .map(map_property_descriptor)
            .collect(),
        diagnostics,
    })
}
