//! Public Project API and application boundary.
//!
//! This is the only backend entry point needed by the native host. It
//! resolves a stable ProjectId through the private workspace registry and
//! returns owned, Git-neutral protocol DTOs.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use project_protocol::{
    ProjectReadCommand, ProjectReadError, ProjectReadErrorCode, ProjectReadReply,
    ProjectReadRequest, ProjectReadResponse,
};
use usd_project::ProjectId;

pub use crate::cache::warming::ProjectCacheWarmQueue;
use crate::project::catalog::{
    catalogue::{list_projects, unavailable_reason},
    manifest_store::ManifestStore,
    workspace_registry::{WorkspaceProjectEntry, WorkspaceRegistry},
};

use self::error::project_read_error_code;
use crate::document::runtime::authority::NoopProjectRuntimeAuthority;

#[cfg(test)]
#[path = "../../../tests/unit/project/service/test_support.rs"]
pub(super) mod test_support;

/// Read-only Project application service owned by the backend boundary.
pub struct ProjectApplicationService {
    pub(crate) registry: WorkspaceRegistry,
    pub(crate) publication_coordinator: ProjectPublicationCoordinator,
    pub(crate) stage_mutations: ProjectStageMutationQueue,
    pub(crate) progress: ProjectImportProgressStore,
    pub(crate) cache_warm: ProjectCacheWarmQueue,
}

/// Shared admission state for non-idempotent publication mutations.
///
/// The host may construct a fresh application service for each command, so
/// this coordinator must outlive an individual request. The map lock is held
/// only while resolving a Project-specific lock; publication work is serialized
/// by the returned lock and never by one global Project mutex.
#[derive(Clone)]
pub struct ProjectPublicationCoordinator {
    publishers: Arc<Mutex<HashMap<ProjectId, Arc<Mutex<()>>>>>,
    runtime_authority: Arc<dyn ProjectRuntimeAuthority>,
}

impl ProjectPublicationCoordinator {
    pub fn with_runtime_authority(runtime_authority: Arc<dyn ProjectRuntimeAuthority>) -> Self {
        Self {
            publishers: Arc::new(Mutex::new(HashMap::new())),
            runtime_authority,
        }
    }

    pub fn with_runtime_authority_queue() -> Self {
        Self::with_runtime_authority(Arc::new(ProjectRuntimeAuthorityQueue::default()))
    }

    pub fn publisher(&self, project_id: ProjectId) -> Arc<Mutex<()>> {
        self.publishers
            .lock()
            .expect("Project publication coordinator is not poisoned")
            .entry(project_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub(crate) fn runtime_authority_arc(&self) -> Arc<dyn ProjectRuntimeAuthority> {
        self.runtime_authority.clone()
    }
}

impl Default for ProjectPublicationCoordinator {
    fn default() -> Self {
        Self::with_runtime_authority(Arc::new(NoopProjectRuntimeAuthority))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/versioning/branch_projection_tests.rs"]
mod branch_projection_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/versioning/branch_tests.rs"]
mod branch_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/versioning/commit/service_tests.rs"]
mod commit_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/lifecycle/deletion/deletion_tests.rs"]
mod deletion_tests;
mod error;
#[cfg(test)]
#[path = "../../../tests/unit/project/exchange/export_portability_tests.rs"]
mod export_portability_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/exchange/export_tests.rs"]
mod export_tests;
pub(crate) mod inspection;
mod read;
#[cfg(test)]
#[path = "../../../tests/unit/project/runtime/authority/queue_tests.rs"]
mod runtime_authority_queue_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/runtime/authority/tests.rs"]
mod runtime_authority_tests;
#[cfg(test)]
#[path = "../../../tests/unit/project/scene/adoption/service_error_tests.rs"]
mod scene_adoption_error_tests;
use self::read::project_list_item;
pub(crate) use self::read::{project_tree, repository_summary};
pub use crate::document::runtime::authority::{
    ProjectRuntimeAuthority, ProjectRuntimeAuthorityQueue, ProjectRuntimeSnapshot,
};
pub use crate::document::stages::activation::{
    ActiveProjectStage, ProjectActivationAuthority, ProjectStageActivation,
    ProjectStageActivationTarget, ProjectStagePresentationContext,
};
pub use crate::document::stages::mutation::{ProjectStageMutation, ProjectStageMutationQueue};
pub use crate::project::exchange::progress::ProjectImportProgressStore;
pub use crate::project::models::preparation::ProjectModelPreparationQueue;
pub use crate::project::scene::inspection_queue::ProjectSceneInspectionQueue;
impl ProjectApplicationService {
    /// Check local cache work before a caller disposes the Project directory.
    pub(crate) fn wait_for_cache_idle(&self, project_root: &std::path::Path) -> bool {
        self.cache_warm
            .wait_for_project_quiescence(project_root, Duration::from_secs(120))
    }

    /// Open the host-owned workspace registry without exposing its locator.
    pub fn open(registry_path: impl Into<PathBuf>) -> Result<Self, ProjectReadError> {
        Self::open_with_publication_coordinator(
            registry_path,
            ProjectPublicationCoordinator::default(),
        )
    }

    /// Open the service with host-owned shared publication admission state.
    pub fn open_with_publication_coordinator(
        registry_path: impl Into<PathBuf>,
        publication_coordinator: ProjectPublicationCoordinator,
    ) -> Result<Self, ProjectReadError> {
        Self::open_with_project_state(
            registry_path,
            publication_coordinator,
            ProjectStageMutationQueue::default(),
        )
    }

    /// Open the service with all host-owned shared Project state.
    pub fn open_with_project_state(
        registry_path: impl Into<PathBuf>,
        publication_coordinator: ProjectPublicationCoordinator,
        stage_mutations: ProjectStageMutationQueue,
    ) -> Result<Self, ProjectReadError> {
        Self::open_with_project_state_and_progress(
            registry_path,
            publication_coordinator,
            stage_mutations,
            ProjectImportProgressStore::default(),
        )
    }

    /// Open the service with all host-owned shared Project state, including
    /// the progress status observed by the native host.
    pub fn open_with_project_state_and_progress(
        registry_path: impl Into<PathBuf>,
        publication_coordinator: ProjectPublicationCoordinator,
        stage_mutations: ProjectStageMutationQueue,
        progress: ProjectImportProgressStore,
    ) -> Result<Self, ProjectReadError> {
        Self::open_with_project_state_and_progress_and_cache_warm(
            registry_path,
            publication_coordinator,
            stage_mutations,
            progress,
            ProjectCacheWarmQueue::new(
                crate::cache::layer_mirror::active_binary_backing_qualification(),
            ),
        )
    }

    /// Open with a host-owned cache warmer. Render-host activation uses this
    /// variant so a request-scoped service never owns the last worker handle.
    pub(crate) fn open_with_cache_warm(
        registry_path: impl Into<PathBuf>,
        cache_warm: ProjectCacheWarmQueue,
    ) -> Result<Self, ProjectReadError> {
        Self::open_with_project_state_and_progress_and_cache_warm(
            registry_path,
            ProjectPublicationCoordinator::default(),
            ProjectStageMutationQueue::default(),
            ProjectImportProgressStore::default(),
            cache_warm,
        )
    }

    pub fn open_with_project_state_and_progress_and_cache_warm(
        registry_path: impl Into<PathBuf>,
        publication_coordinator: ProjectPublicationCoordinator,
        stage_mutations: ProjectStageMutationQueue,
        progress: ProjectImportProgressStore,
        cache_warm: ProjectCacheWarmQueue,
    ) -> Result<Self, ProjectReadError> {
        let registry = WorkspaceRegistry::load(registry_path).map_err(|_| {
            ProjectReadError::HostUnavailable {
                code: ProjectReadErrorCode::RegistryUnavailable,
            }
        })?;
        Ok(Self {
            registry,
            publication_coordinator,
            stage_mutations,
            progress,
            cache_warm,
        })
    }

    /// Recover registered caches from a host background worker.
    pub fn recover_workspace_caches(&self) {
        for entry in self.registry.entries() {
            let root = entry.repository_locator();
            if !root.is_dir() {
                continue;
            }
            match crate::cache::sync::cache_invalidation_barrier(root) {
                Ok(true) => {
                    if let Err(error) = self.cache_warm.enqueue_project_targets_for_mutation(root) {
                        log::warn!(
                            "Project cache reconciliation deferred for {}: {error:#}",
                            root.display()
                        );
                    }
                }
                Ok(false) => {
                    self.cache_warm.recover_pending_intents(root);
                }
                Err(error) => log::warn!(
                    "Project cache recovery unavailable for {}: {error:#}",
                    root.display()
                ),
            }
            // Retry deferred maintenance on each registered Project at startup.
            self.cache_warm.schedule_cache_maintenance(root);
        }
    }

    /// Prepare a legacy root only when the renderer explicitly activates it.
    pub(crate) fn prepare_project_root_for_activation(&self, project_id: ProjectId) {
        if let Ok((entry, manifest)) = self.validated_project(project_id) {
            migrate_project_root(entry.repository_locator(), manifest.raw());
        }
    }

    /// Open with a shared LiveStage handoff queue and default publication
    /// admission. This is useful for hosts that already own stage activation.
    pub fn open_with_stage_mutation_queue(
        registry_path: impl Into<PathBuf>,
        stage_mutations: ProjectStageMutationQueue,
    ) -> Result<Self, ProjectReadError> {
        Self::open_with_project_state(
            registry_path,
            ProjectPublicationCoordinator::default(),
            stage_mutations,
        )
    }

    /// Execute one versioned read command and return a typed reply envelope.
    pub fn execute(&self, command: ProjectReadCommand) -> ProjectReadReply {
        self.execute_read(command, false)
    }

    /// Inspection only: never migrate or recover storage implicitly. Used
    /// under the native write permit while a Model publication receipt exists.
    pub fn execute_canonical_read(&self, command: ProjectReadCommand) -> ProjectReadReply {
        self.execute_read(command, true)
    }

    fn execute_read(&self, command: ProjectReadCommand, canonical_only: bool) -> ProjectReadReply {
        match command.validate() {
            Ok(()) => match self.read_with_manifest_policy(&command.request, canonical_only) {
                Ok(response) => ProjectReadReply::success(response),
                Err(error) => ProjectReadReply::failure(error),
            },
            Err(error) => ProjectReadReply::failure(error),
        }
    }

    fn read_with_manifest_policy(
        &self,
        request: &ProjectReadRequest,
        canonical_only: bool,
    ) -> Result<ProjectReadResponse, ProjectReadError> {
        match request {
            ProjectReadRequest::ListProjects => {
                let items = if canonical_only {
                    crate::project::catalog::catalogue::list_projects_canonical(&self.registry)
                } else {
                    list_projects(&self.registry)
                };
                Ok(ProjectReadResponse::Projects(
                    items.into_iter().map(project_list_item).collect(),
                ))
            }
            ProjectReadRequest::GetProjectTree(project_id) => {
                let (entry, manifest) =
                    self.validated_project_with_manifest_policy(*project_id, canonical_only)?;
                let (nodes, counts) = project_tree(entry.repository_locator(), &manifest)?;
                Ok(ProjectReadResponse::ProjectTree {
                    project_id: *project_id,
                    nodes,
                    counts,
                })
            }
            ProjectReadRequest::GetProjectRepositorySummary(project_id) => {
                let (entry, _) =
                    self.validated_project_with_manifest_policy(*project_id, canonical_only)?;
                Ok(ProjectReadResponse::RepositorySummary {
                    project_id: *project_id,
                    repository: repository_summary(*project_id, entry.repository_locator())?,
                })
            }
        }
    }

    pub(crate) fn validated_project(
        &self,
        project_id: ProjectId,
    ) -> Result<
        (
            &WorkspaceProjectEntry,
            usd_project::ValidatedProjectManifest,
        ),
        ProjectReadError,
    > {
        self.validated_project_with_manifest_policy(project_id, false)
    }

    fn validated_project_with_manifest_policy(
        &self,
        project_id: ProjectId,
        canonical_only: bool,
    ) -> Result<
        (
            &WorkspaceProjectEntry,
            usd_project::ValidatedProjectManifest,
        ),
        ProjectReadError,
    > {
        let entry = self
            .registry
            .get(project_id)
            .ok_or(ProjectReadError::NotFound { project_id })?;
        let manifest = if canonical_only {
            ManifestStore::read_current_canonical(entry.repository_locator())
        } else {
            ManifestStore::read_validated(entry.repository_locator())
        }
        .map_err(|_| ProjectReadError::Unavailable {
            project_id,
            code: project_read_error_code(unavailable_reason(entry)),
        })?;
        if manifest.raw().project_id != entry.content_project_id() {
            return Err(ProjectReadError::Unavailable {
                project_id,
                code: ProjectReadErrorCode::RegistryIdentityMismatch,
            });
        }
        Ok((entry, manifest))
    }
}

fn migrate_project_root(project_root: &std::path::Path, manifest: &usd_project::ProjectManifestV1) {
    if let Err(error) =
        crate::project::models::link::migrate_linked_source_provenance(project_root, manifest)
    {
        log::warn!(
            "Linked Scene provenance migration skipped for {}: {error:#}",
            project_root.display()
        );
    }
    if let Err(error) =
        crate::project::scene::root::ensure_protected_root_scene_atomic(project_root, manifest)
    {
        log::warn!(
            "Project Root Scene migration skipped for {}: {error:#}",
            project_root.display()
        );
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/service/repository_summary_tests.rs"]
mod repository_summary_tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/service/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/service/end_to_end_tests.rs"]
mod end_to_end_tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/service/projects_lifecycle_matrix/mod.rs"]
mod projects_lifecycle_matrix;

#[cfg(test)]
#[path = "../../../tests/unit/project/service/canonical_cache_recovery_tests.rs"]
mod canonical_cache_recovery_tests;
