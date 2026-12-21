//! Application service for authoritative Model publication.

use std::path::Path;

use project_protocol::{
    PlacementSpec, ProjectImportPhase, ProjectImportProgress, ProjectModelWriteResponse,
    ProjectWriteError, ProjectWriteErrorCode, ProjectWriteTarget,
};
use usd_project::ProjectRoot;

use super::wrapper::{
    ModelPlacement, ModelWrapperRequest, TransactionCleanup, TransactionFailure,
    publish_model_wrapper_with_provenance,
};
use super::{preparation::ProjectModelPreparationQueue, prepared::PreparationContext};
use crate::project::service::{ProjectApplicationService, ProjectStageMutation, inspection};
use project_protocol::{ModelPreparationBinding, ModelPublicationReconciliation};

#[cfg(test)]
#[path = "../../../tests/unit/project/models/publication_recovery_tests.rs"]
mod publication_recovery_tests;

pub(crate) fn capture_context(
    service: &ProjectApplicationService,
    binding: &ModelPreparationBinding,
) -> Result<PreparationContext, ProjectWriteError> {
    let publisher = service
        .publication_coordinator
        .publisher(binding.project_id);
    let _publication = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;
    let entry = service
        .registry
        .get(binding.project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        })?;
    let root = entry.repository_locator();
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_current_canonical(root)
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            })?;
    if manifest.raw().project_id != entry.content_project_id() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }
    context_for_target(binding.project_id, &binding.target, root, &manifest)
}

fn context_for_target(
    project_id: usd_project::ProjectId,
    target: &ProjectWriteTarget,
    root: &Path,
    manifest: &usd_project::ValidatedProjectManifest,
) -> Result<PreparationContext, ProjectWriteError> {
    let parent_scene = match target {
        ProjectWriteTarget::Project(id) if *id == project_id => match manifest.raw().root {
            ProjectRoot::Scene(id) => id,
            _ => {
                return Err(ProjectWriteError::Invalid {
                    code: ProjectWriteErrorCode::InvalidRootForComposition,
                });
            }
        },
        ProjectWriteTarget::Scene(id) if manifest.scene(*id).is_some() => *id,
        _ => {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            });
        }
    };
    let repository =
        crate::project::service::repository_summary(project_id, root).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::RepositoryUnavailable,
            }
        })?;
    Ok(PreparationContext {
        parent_scene,
        branch: repository.active_branch,
        head: repository.head.map(|head| head.id),
    })
}

pub(crate) fn reconcile_model_publication(
    service: &ProjectApplicationService,
    preparation: &ProjectModelPreparationQueue,
    binding: &ModelPreparationBinding,
) -> Result<ModelPublicationReconciliation, ProjectWriteError> {
    let publisher = service
        .publication_coordinator
        .publisher(binding.project_id);
    let _publication = publisher.lock().map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::Busy,
    })?;
    let Some(receipt) = preparation.receipt(binding)? else {
        return Ok(ModelPublicationReconciliation::NotStarted);
    };
    match receipt.failure {
        Some(TransactionFailure::RejectedBeforeMutation) => {
            return Ok(ModelPublicationReconciliation::RejectedBeforeMutation);
        }
        Some(TransactionFailure::RolledBack) => {
            return Ok(ModelPublicationReconciliation::RolledBack {
                model_id: receipt.model_id,
            });
        }
        Some(TransactionFailure::RollbackIncomplete) => {
            return Ok(ModelPublicationReconciliation::RollbackIncomplete {
                model_id: receipt.model_id,
            });
        }
        _ => {}
    }
    if !receipt.canonical_published {
        return Ok(ModelPublicationReconciliation::Indeterminate {
            model_id: receipt.model_id,
        });
    }
    if !receipt.cleanup_complete {
        return Ok(ModelPublicationReconciliation::PublishedCleanupPending {
            model_id: receipt.model_id,
        });
    }
    let entry = service
        .registry
        .get(binding.project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        })?;
    let root = entry.repository_locator();
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_current_canonical(root)
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            })?;
    if manifest.raw().project_id != entry.content_project_id() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }
    let current = context_for_target(binding.project_id, &binding.target, root, &manifest)?;
    if !receipt.canonical_published
        || current != receipt.context
        || manifest.model(receipt.model_id).is_none()
    {
        // An attempted write may have left transaction residue. Never infer
        // safe absence from a missing Model ID after an ambiguous failure.
        return Ok(ModelPublicationReconciliation::Indeterminate {
            model_id: receipt.model_id,
        });
    }
    let model = manifest
        .model(receipt.model_id)
        .expect("Model checked above");
    let wrapper = crate::project::storage::ProjectStorageLayout::new(root)
        .canonical_model_wrapper_path(model);
    if !wrapper.is_file() {
        return Ok(ModelPublicationReconciliation::Indeterminate {
            model_id: receipt.model_id,
        });
    }
    let Some(parent) = manifest.scene(receipt.context.parent_scene) else {
        return Ok(ModelPublicationReconciliation::Indeterminate {
            model_id: receipt.model_id,
        });
    };
    let parent_path = crate::project::storage::ProjectStorageLayout::new(root)
        .readable_scene_path(manifest.raw(), parent);
    let members = crate::project::scene::authoring::read_scene_members(&parent_path, parent.id)
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
    if !receipt.placement_id.is_some_and(|id| {
        members.iter().any(|member| {
            member.id == id
                && member.target == usd_project::SceneMemberTarget::Model(receipt.model_id)
        })
    }) {
        return Ok(ModelPublicationReconciliation::Indeterminate {
            model_id: receipt.model_id,
        });
    }
    let project = inspection::project_summary_as(manifest.raw(), root, binding.project_id).ok();
    Ok(ModelPublicationReconciliation::Published {
        model_id: receipt.model_id,
        project,
        stage_handoff_submitted: receipt.stage_handoff_submitted,
    })
}

pub(crate) fn publish_model(
    service: &mut ProjectApplicationService,
    preparation: &ProjectModelPreparationQueue,
    project_id: usd_project::ProjectId,
    target: ProjectWriteTarget,
    source: &Path,
    operation_id: String,
    generation: u64,
    placement_spec: PlacementSpec,
) -> Result<ProjectModelWriteResponse, ProjectWriteError> {
    publish_model_operation(
        service,
        preparation,
        project_id,
        target,
        source,
        operation_id,
        generation,
        placement_spec,
        None,
    )
}

pub(crate) fn publish_bound_model(
    service: &mut ProjectApplicationService,
    preparation: &ProjectModelPreparationQueue,
    binding: ModelPreparationBinding,
    source: &Path,
    placement: PlacementSpec,
) -> Result<ProjectModelWriteResponse, ProjectWriteError> {
    publish_model_operation(
        service,
        preparation,
        binding.project_id,
        binding.target.clone(),
        source,
        binding.operation_id.clone(),
        binding.generation,
        placement,
        Some(&binding),
    )
}

fn publish_model_operation(
    service: &mut ProjectApplicationService,
    preparation: &ProjectModelPreparationQueue,
    project_id: usd_project::ProjectId,
    target: ProjectWriteTarget,
    source: &Path,
    operation_id: String,
    generation: u64,
    placement_spec: PlacementSpec,
    binding: Option<&ModelPreparationBinding>,
) -> Result<ProjectModelWriteResponse, ProjectWriteError> {
    service.progress.publish(ProjectImportProgress {
        operation_id: operation_id.clone(),
        generation,
        phase: ProjectImportPhase::Validating,
    });
    let result = publish_model_inner(
        service,
        preparation,
        project_id,
        target,
        source,
        operation_id.clone(),
        generation,
        placement_spec,
        binding,
    );
    service.progress.publish(ProjectImportProgress {
        operation_id,
        generation,
        phase: if result.is_ok()
            || binding.is_some_and(|binding| {
                preparation
                    .receipt(binding)
                    .ok()
                    .flatten()
                    .is_some_and(|receipt| receipt.canonical_published && receipt.cleanup_complete)
            }) {
            ProjectImportPhase::Completed
        } else {
            ProjectImportPhase::Failed
        },
    });
    result
}

fn publish_model_inner(
    service: &mut ProjectApplicationService,
    preparation: &ProjectModelPreparationQueue,
    project_id: usd_project::ProjectId,
    target: ProjectWriteTarget,
    source: &Path,
    operation_id: String,
    generation: u64,
    placement_spec: PlacementSpec,
    binding: Option<&ModelPreparationBinding>,
) -> Result<ProjectModelWriteResponse, ProjectWriteError> {
    let placement_transform = placement_spec
        .resolve()
        .map_err(|_| ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidPlacement,
        })?;
    let publisher = service.publication_coordinator.publisher(project_id);
    let _publication = publisher
        .lock()
        .expect("Project publication lock is not poisoned");
    preparation.ensure_write_admission()?;

    let entry = service
        .registry
        .get(project_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::SelectionUnavailable,
        })?;
    let validated = crate::project::catalog::manifest_store::ManifestStore::read_current_canonical(
        entry.repository_locator(),
    )
    .map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::ManifestUnavailable,
    })?;
    if validated.raw().project_id != entry.content_project_id() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidSelection,
        });
    }

    let (parent_scene_id, set_as_root) = match target.clone() {
        ProjectWriteTarget::Project(target_project_id) if target_project_id == project_id => {
            match validated.raw().root {
                ProjectRoot::Scene(scene_id) => (Some(scene_id), false),
                ProjectRoot::Empty | ProjectRoot::Model(_) => {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::InvalidRootForComposition,
                    });
                }
            }
        }
        ProjectWriteTarget::Project(_) => {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            });
        }
        ProjectWriteTarget::Scene(scene_id) => {
            if validated.scene(scene_id).is_none() {
                return Err(ProjectWriteError::Invalid {
                    code: ProjectWriteErrorCode::InvalidSelection,
                });
            }
            (Some(scene_id), false)
        }
        ProjectWriteTarget::Model(_) => {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidRootForComposition,
            });
        }
    };

    let context = binding
        .map(|_| context_for_target(project_id, &target, entry.repository_locator(), &validated))
        .transpose()?;
    let prepared = preparation
        .take_matching(&operation_id, generation, binding, source, context.as_ref())
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::SelectionUnavailable,
        })?;
    prepared.revalidate(source, project_id, &target)?;
    let provenance = prepared.provenance();

    let project_root = entry.repository_locator();
    let parent_members = parent_scene_id
        .map(|scene_id| {
            crate::project::scene::authoring::read_scene_members(
                &crate::project::scene::authoring::scene_path(project_root, scene_id),
                scene_id,
            )
        })
        .transpose()
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?
        .unwrap_or_default();
    if parent_scene_id.is_some() {
        service.stage_mutations.ensure_capacity(project_root)?;
    }

    let placement = parent_scene_id.map(|parent_scene_id| ModelPlacement {
        parent_scene_id,
        parent_members: &parent_members,
        transform: placement_transform,
    });
    service.progress.publish(ProjectImportProgress {
        operation_id: operation_id.clone(),
        generation,
        phase: ProjectImportPhase::Publishing,
    });
    if let (Some(binding), Some(context)) = (binding, context) {
        preparation.begin_publication(binding, context, prepared.model.id)?;
    }
    let outcome = publish_model_wrapper_with_provenance(
        ModelWrapperRequest {
            project_root,
            base_manifest: validated.raw(),
            prepared: &prepared.model,
            set_as_root,
            placement,
        },
        provenance.as_ref(),
    )
    .map_err(|failure| {
        if let Some(binding) = binding {
            preparation.mark_failed(binding, failure.outcome);
        }
        log::warn!("Model publication failed: {:#}", failure.error);
        ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        }
    })?;
    let published = outcome.published;
    let cleanup_complete = outcome.cleanup == TransactionCleanup::Complete;
    // Canonical publication has succeeded. Record the identity before any
    // fallible live-stage, summary or cache operations.
    let placement_id = published.placement.as_ref().map(|member| member.id);
    if let Some(binding) = binding {
        preparation.mark_published(binding, placement_id, cleanup_complete, false);
    }
    let stage_handoff_submitted = parent_scene_id.is_none_or(|parent_scene_id| {
        service
            .stage_mutations
            .submit_for_project(
                project_root,
                ProjectStageMutation::PublishModel {
                    project_id,
                    model_id: published.id,
                    parent_scene_id: Some(parent_scene_id),
                    placement: published.placement.clone(),
                },
            )
            .is_ok()
    });
    if let Some(binding) = binding {
        preparation.mark_stage_handoff_submitted(binding, stage_handoff_submitted);
    }
    let mut cache_targets = vec![
        crate::cache::ProjectCacheTarget::Model {
            id: published.id.to_string(),
        },
        crate::cache::ProjectCacheTarget::ProjectRoot,
    ];
    if let Some(parent_scene_id) = parent_scene_id {
        cache_targets.push(crate::cache::ProjectCacheTarget::Scene {
            id: parent_scene_id.to_string(),
        });
    }
    for ancestor_id in &published.updated_ancestors {
        cache_targets.push(crate::cache::ProjectCacheTarget::Scene {
            id: ancestor_id.to_string(),
        });
    }
    let cache_targets = crate::cache::warming::expand_affected_targets(project_root, cache_targets);
    if service
        .cache_warm
        .enqueue_targets_for_mutation(project_root, cache_targets)
        .is_err()
    {
        log::warn!(
            "Published Model cache warming could not be queued; canonical data remains intact"
        );
    }

    let project = inspection::project_summary_as(&published.manifest, project_root, project_id)
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ModelPublishedIncomplete,
        })?;
    if !cleanup_complete || !stage_handoff_submitted {
        return Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ModelPublishedIncomplete,
        });
    }
    Ok(ProjectModelWriteResponse {
        project,
        model_id: published.id,
        placement_id: published.placement.map(|member| member.id),
        operation_id: operation_id.clone(),
        generation,
        progress: ProjectImportProgress {
            operation_id: operation_id.clone(),
            generation,
            phase: ProjectImportPhase::Completed,
        },
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/project/models/service_tests.rs"]
mod tests;
