use std::{
    env, fs,
    path::{Path, PathBuf},
};

use project_protocol::{
    ProjectCommitRequest, ProjectCommitResponse, ProjectExportSceneRequest, ProjectInspection,
    ProjectSceneExportResponse, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_project::ProjectSummary;
use uuid::Uuid;

use crate::project::{
    catalog::manifest_store::ManifestStore, models::preparation::ProjectModelPreparationQueue,
    service::ProjectApplicationService,
};

impl ProjectApplicationService {
    pub fn commit(
        &mut self,
        request: ProjectCommitRequest,
    ) -> Result<ProjectCommitResponse, ProjectWriteError> {
        crate::history::commit::service::commit(self, request)
    }

    pub fn preview_commit_scope(
        &self,
        request: project_protocol::CommitScopePreviewRequest,
    ) -> Result<project_protocol::CommitScopePreview, ProjectWriteError> {
        crate::history::commit::scoped_service::preview_commit_scope(self, request)
    }

    pub fn commit_scoped(
        &mut self,
        request: project_protocol::ScopedCommitRequest,
    ) -> Result<project_protocol::ScopedCommitOutcome, ProjectWriteError> {
        crate::history::commit::scoped_service::commit_scoped(self, request)
    }

    pub fn commit_graph(
        &self,
        request: project_protocol::CommitGraphRequest,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<project_protocol::CommitGraphResponse, crate::project::service::CommitHistoryError>
    {
        crate::history::graph::commit_graph(self, request, cancelled)
    }

    pub fn compare_revisions(
        &self,
        request: project_protocol::RevisionComparisonRequest,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<
        project_protocol::RevisionComparisonResponse,
        crate::project::service::CommitHistoryError,
    > {
        crate::history::graph::compare_revisions(self, request, cancelled)
    }

    pub fn export_scene(
        &mut self,
        request: ProjectExportSceneRequest,
        destination: &Path,
    ) -> Result<ProjectSceneExportResponse, ProjectWriteError> {
        crate::project::exchange::export::export_scene(self, request, destination)
    }

    pub fn inspect_project(
        &self,
        project_root: &Path,
    ) -> Result<ProjectInspection, ProjectWriteError> {
        crate::project::service::inspection::inspect_project(project_root)
    }

    pub fn create_project(
        &mut self,
        parent: &Path,
        name: &str,
    ) -> Result<ProjectSummary, ProjectWriteError> {
        self.create_project_guarded(parent, name, |_| Ok(()))
    }

    /// Run the host's final authorization check immediately before directory creation.
    /// Existing path-based storage is not atomic against hostile directory substitution.
    pub fn create_project_guarded(
        &mut self,
        parent: &Path,
        name: &str,
        authorize: impl FnOnce(&Path) -> Result<(), ProjectWriteError>,
    ) -> Result<ProjectSummary, ProjectWriteError> {
        crate::project::catalog::registration::create_project(self, parent, name, authorize)
    }

    pub fn import_project(
        &mut self,
        project_root: &Path,
        expected: &ProjectInspection,
    ) -> Result<ProjectSummary, ProjectWriteError> {
        self.import_project_guarded(project_root, expected, |_| Ok(()))
    }

    /// Run the host's final authorization check after fresh inspection and before adoption.
    pub fn import_project_guarded(
        &mut self,
        project_root: &Path,
        expected: &ProjectInspection,
        authorize: impl FnOnce(&Path) -> Result<(), ProjectWriteError>,
    ) -> Result<ProjectSummary, ProjectWriteError> {
        crate::project::catalog::registration::import_project(
            self,
            project_root,
            expected,
            authorize,
        )
    }

    pub fn create_scene(
        &mut self,
        project_id: usd_project::ProjectId,
        target: project_protocol::ProjectWriteTarget,
        name: &str,
    ) -> Result<project_protocol::ProjectSceneWriteResponse, ProjectWriteError> {
        crate::project::scene::service::create_scene(self, project_id, target, name)
    }

    pub fn rename(
        &mut self,
        project_id: usd_project::ProjectId,
        target: project_protocol::ProjectWriteTarget,
        name: &str,
    ) -> Result<project_protocol::ProjectRenameResponse, ProjectWriteError> {
        super::rename::rename(self, project_id, target, name)
    }

    pub fn remove_project(
        &mut self,
        project_id: usd_project::ProjectId,
    ) -> Result<project_protocol::ProjectLifecycleResponse, ProjectWriteError> {
        if self.registry.get(project_id).is_none() {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProjectNotFound,
            });
        }
        self.registry
            .remove(project_id)
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ProjectRemoveFailed,
            })?;
        Ok(project_protocol::ProjectLifecycleResponse { project_id })
    }

    pub fn delete_project(
        &mut self,
        project_id: usd_project::ProjectId,
    ) -> Result<project_protocol::ProjectLifecycleResponse, ProjectWriteError> {
        let project_root = self.validated_delete_root(project_id)?;
        let parent = project_root.parent().ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProtectedProjectPath,
        })?;
        let name = project_root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProtectedProjectPath,
            })?;
        let registered_root = self
            .registry
            .get(project_id)
            .ok_or(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProjectNotFound,
            })?
            .repository_locator();
        if !self.wait_for_cache_idle(registered_root) {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            });
        }
        let tombstone = parent.join(format!(".{name}.usdhub-delete-{}", Uuid::new_v4()));
        let active_pins =
            crate::cache::retention::load_active_pins(&project_root).map_err(|_| {
                ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::Busy,
                }
            })?;
        if !active_pins.is_empty() {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            });
        }
        // Windows cannot rename the Project directory while its transaction
        // lock file is open. This check covers pins already admitted.
        fs::rename(&project_root, &tombstone).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ProjectDeleteFailed,
        })?;

        if self.registry.remove(project_id).is_err() {
            let _ = fs::rename(&tombstone, &project_root);
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ProjectDeleteFailed,
            });
        }
        if fs::remove_dir_all(&tombstone).is_err() {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ProjectDeleteCleanupFailed,
            });
        }
        Ok(project_protocol::ProjectLifecycleResponse { project_id })
    }

    pub fn adopt_scene(
        &mut self,
        project_id: usd_project::ProjectId,
        target: project_protocol::ProjectWriteTarget,
        source: &Path,
        inspection: &usd_project::CompositionInspection,
        name: String,
        operation_id: String,
        generation: u64,
        placement: project_protocol::PlacementSpec,
    ) -> Result<project_protocol::ProjectSceneAdoptionResponse, ProjectWriteError> {
        crate::project::scene::adoption::service::adopt_scene(
            self,
            project_id,
            target,
            source,
            inspection,
            name,
            operation_id,
            generation,
            placement,
        )
    }

    pub fn link_scene(
        &mut self,
        project_id: usd_project::ProjectId,
        target: project_protocol::ProjectWriteTarget,
        source: &Path,
        inspection: &usd_project::CompositionInspection,
        name: String,
        operation_id: String,
        generation: u64,
        placement: project_protocol::PlacementSpec,
    ) -> Result<project_protocol::ProjectSceneAdoptionResponse, ProjectWriteError> {
        crate::project::scene::adoption::service::link_scene(
            self,
            project_id,
            target,
            source,
            inspection,
            name,
            operation_id,
            generation,
            placement,
        )
    }

    pub fn sync_linked_scene(
        &mut self,
        project_id: usd_project::ProjectId,
        scene_id: usd_project::SceneId,
        operation_id: String,
        generation: u64,
    ) -> Result<project_protocol::ProjectSceneAdoptionResponse, ProjectWriteError> {
        crate::project::scene::adoption::service::sync_linked_scene(
            self,
            project_id,
            scene_id,
            operation_id,
            generation,
        )
    }

    pub fn prepare_bound_model(
        &self,
        preparation: &ProjectModelPreparationQueue,
        binding: project_protocol::ModelPreparationBinding,
        source: std::path::PathBuf,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        deadline: std::time::Instant,
    ) -> Result<project_protocol::ProjectModelPreparationResult, ProjectWriteError> {
        let context = crate::project::models::service::capture_context(self, &binding)?;
        Ok(preparation.prepare_bound(binding, source, cancelled, deadline, context))
    }

    pub fn publish_bound_model(
        &mut self,
        preparation: &ProjectModelPreparationQueue,
        binding: project_protocol::ModelPreparationBinding,
        source: &std::path::Path,
        placement: project_protocol::PlacementSpec,
    ) -> Result<project_protocol::ProjectModelWriteResponse, ProjectWriteError> {
        crate::project::models::service::publish_bound_model(
            self,
            preparation,
            binding,
            source,
            placement,
        )
    }

    pub fn reconcile_model_publication(
        &self,
        preparation: &ProjectModelPreparationQueue,
        binding: &project_protocol::ModelPreparationBinding,
    ) -> Result<project_protocol::ModelPublicationReconciliation, ProjectWriteError> {
        crate::project::models::service::reconcile_model_publication(self, preparation, binding)
    }

    pub fn publish_model(
        &mut self,
        preparation: &ProjectModelPreparationQueue,
        project_id: usd_project::ProjectId,
        target: project_protocol::ProjectWriteTarget,
        source: &std::path::Path,
        operation_id: String,
        generation: u64,
        placement: project_protocol::PlacementSpec,
    ) -> Result<project_protocol::ProjectModelWriteResponse, ProjectWriteError> {
        crate::project::models::service::publish_model(
            self,
            preparation,
            project_id,
            target,
            source,
            operation_id,
            generation,
            placement,
        )
    }

    pub fn delete_model(
        &mut self,
        request: project_protocol::ProjectDeleteModelRequest,
    ) -> Result<project_protocol::ProjectModelLifecycleResponse, ProjectWriteError> {
        super::deletion::delete_model(self, request)
    }

    pub fn plan_model_reimport(
        &self,
        request: project_protocol::ReimportPlanRequest,
        source: &Path,
    ) -> Result<project_protocol::ReimportPlan, ProjectWriteError> {
        crate::project::models::reimport::plan_model_reimport(self, request, source)
    }

    pub fn confirm_model_reimport(
        &mut self,
        request: project_protocol::ReimportConfirmRequest,
        source: &Path,
    ) -> Result<project_protocol::ReimportConfirmOutcome, ProjectWriteError> {
        crate::project::models::reimport::confirm_model_reimport(self, request, source)
    }

    pub fn inspect_generic_adoption(
        &self,
        request: project_protocol::GenericAdoptionInspectRequest,
    ) -> Result<project_protocol::GenericAdoptionInspection, ProjectWriteError> {
        crate::project::models::adoption::inspect_generic_adoption(self, request)
    }

    pub fn preview_generic_adoption(
        &self,
        request: project_protocol::GenericAdoptionPreviewRequest,
    ) -> Result<project_protocol::GenericAdoptionPreview, ProjectWriteError> {
        crate::project::models::adoption::preview_generic_adoption(self, request)
    }

    pub fn apply_generic_adoption(
        &mut self,
        request: project_protocol::GenericAdoptionApplyRequest,
    ) -> Result<project_protocol::GenericAdoptionApplyOutcome, ProjectWriteError> {
        crate::project::models::adoption::apply_generic_adoption(self, request)
    }

    pub fn preview_profile_migration(
        &self,
        request: project_protocol::ProfileMigrationPreviewRequest,
    ) -> Result<project_protocol::ProfileMigrationPreview, ProjectWriteError> {
        crate::project::models::profile_migration::preview_profile_migration(self, request)
    }

    pub fn apply_profile_migration(
        &mut self,
        request: project_protocol::ProfileMigrationApplyRequest,
    ) -> Result<project_protocol::ProfileMigrationApplyOutcome, ProjectWriteError> {
        crate::project::models::profile_migration::apply_profile_migration(self, request)
    }

    /// Inspect a Project's current working tree read-only for legacy wrappers
    /// or composed Scenes missing playback timeline metadata.
    pub fn inspect_timeline_repairs(
        &self,
        project_id: usd_project::ProjectId,
    ) -> Result<crate::project::scene::timeline::ProjectTimelineRepairPlan, ProjectWriteError> {
        let (entry, validated) =
            self.validated_project(project_id)
                .map_err(|error| ProjectWriteError::Failed {
                    code: match error {
                        project_protocol::ProjectReadError::NotFound { .. } => {
                            ProjectWriteErrorCode::ProjectNotFound
                        }
                        _ => ProjectWriteErrorCode::ManifestUnavailable,
                    },
                })?;
        crate::project::scene::timeline::inspect_project_timeline_repairs(
            entry.repository_locator(),
            validated.raw(),
        )
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })
    }

    /// Explicitly and transactionally repair legacy wrappers and composed
    /// Scenes in the Project's current working tree without rewriting history.
    pub fn repair_project_timelines(
        &mut self,
        project_id: usd_project::ProjectId,
    ) -> Result<crate::project::scene::timeline::ProjectTimelineRepairReport, ProjectWriteError>
    {
        let publisher = self.publication_coordinator.publisher(project_id);
        let _publication = publisher
            .lock()
            .expect("Project publication lock is not poisoned");
        let (entry, validated) =
            self.validated_project(project_id)
                .map_err(|error| ProjectWriteError::Failed {
                    code: match error {
                        project_protocol::ProjectReadError::NotFound { .. } => {
                            ProjectWriteErrorCode::ProjectNotFound
                        }
                        _ => ProjectWriteErrorCode::ManifestUnavailable,
                    },
                })?;
        let project_root = entry.repository_locator();
        let report = crate::project::scene::timeline::repair_project_timelines_atomic(
            project_root,
            validated.raw(),
        )
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::FilesystemFailure,
        })?;
        if !report.repaired_models.is_empty() || !report.repaired_scenes.is_empty() {
            let mut cache_targets = vec![crate::cache::ProjectCacheTarget::ProjectRoot];
            for model_id in &report.repaired_models {
                cache_targets.push(crate::cache::ProjectCacheTarget::Model {
                    id: model_id.to_string(),
                });
            }
            for scene_id in &report.repaired_scenes {
                cache_targets.push(crate::cache::ProjectCacheTarget::Scene {
                    id: scene_id.to_string(),
                });
            }
            match self
                .cache_warm
                .enqueue_targets_for_mutation(project_root, cache_targets)
            {
                Ok(true) => {}
                Ok(false) => {
                    log::warn!("timeline repair committed; cache warm admission unavailable")
                }
                Err(error) => {
                    log::warn!("timeline repair committed; cache warm admission failed: {error:#}")
                }
            }
        }
        Ok(report)
    }
}

impl ProjectApplicationService {
    fn validated_delete_root(
        &self,
        project_id: usd_project::ProjectId,
    ) -> Result<PathBuf, ProjectWriteError> {
        let entry = self
            .registry
            .get(project_id)
            .ok_or(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProjectNotFound,
            })?;
        let root = fs::canonicalize(entry.repository_locator()).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ProjectDeleteFailed,
            }
        })?;
        if !root.is_dir()
            || root == Path::new("/")
            || env::var_os("HOME")
                .is_some_and(|home| fs::canonicalize(home).is_ok_and(|home| home == root))
        {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProtectedProjectPath,
            });
        }
        let registry_path = fs::canonicalize(self.registry.registry_path()).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ProjectDeleteFailed,
            }
        })?;
        if root == registry_path
            || root == registry_path.parent().unwrap_or_else(|| Path::new("/"))
            || registry_path.starts_with(&root)
        {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProtectedProjectPath,
            });
        }
        usd_git::Repository::open(&root).map_err(|_| ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectDeleteFailed,
        })?;
        let manifest =
            ManifestStore::read_validated(&root).map_err(|_| ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProjectDeleteFailed,
            })?;
        if manifest.raw().project_id != project_id {
            return Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::ProjectDeleteFailed,
            });
        }
        Ok(root)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/lifecycle/service_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/lifecycle/import_tests.rs"]
mod import_tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/lifecycle/scene_placement_tests.rs"]
mod scene_placement_tests;
