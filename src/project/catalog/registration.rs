use std::{fs, path::Path};

use project_protocol::{
    ProjectInspection, ProjectInspectionClassification, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_project::{ProjectManifestV1, ProjectRoot, ProjectSummary};

use super::manifest_store::ManifestStore;
use crate::project::{
    service::{ProjectApplicationService, inspection},
    storage::{IgnoreChange, ProjectStorageLayout, install_managed_ignore},
};

pub(crate) fn create_project(
    service: &mut ProjectApplicationService,
    parent: &Path,
    name: &str,
    authorize: impl FnOnce(&Path) -> Result<(), ProjectWriteError>,
) -> Result<ProjectSummary, ProjectWriteError> {
    validate_project_name(name)?;
    if !parent.is_dir() {
        return Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::SelectionUnavailable,
        });
    }

    let project_root = parent.join(name);
    if project_root.exists() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ProjectAlreadyExists,
        });
    }

    let mut journal = CreateProjectJournal::default();
    authorize(&project_root)?;
    fs::create_dir(&project_root).map_err(|error| ProjectWriteError::Failed {
        code: if error.kind() == std::io::ErrorKind::AlreadyExists {
            ProjectWriteErrorCode::ProjectAlreadyExists
        } else {
            ProjectWriteErrorCode::FilesystemFailure
        },
    })?;
    journal.project_dir_created = true;

    let result = (|| {
        usd_git::Repository::init(&project_root).map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::RepositoryUnavailable,
        })?;
        let _ignore =
            install_managed_ignore(&project_root).map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            })?;

        let layout = ProjectStorageLayout::new(&project_root);
        layout
            .ensure_local_state_roots()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            })?;
        let project_id = usd_project::ProjectId::new_v4();
        let base_manifest =
            ProjectManifestV1::new(project_id, name, ProjectRoot::Empty, Vec::new(), Vec::new());
        crate::project::scene::root::ensure_protected_root_scene_atomic(
            &project_root,
            &base_manifest,
        )
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;

        let reopened =
            usd_git::Repository::open(&project_root).map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::RepositoryUnavailable,
            })?;
        use usd_git::GitRepository;
        if reopened
            .head()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::RepositoryUnavailable,
            })?
            .is_some()
        {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::RepositoryUnavailable,
            });
        }
        let validated = ManifestStore::read_validated(&project_root).map_err(|_| {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            }
        })?;
        let summary = inspection::project_summary(validated.raw(), &project_root)?;

        service
            .registry
            .register(project_id, &project_root, None)
            .map_err(|_| ProjectWriteError::RegistrationFailed {
                project_created: true,
            })?;
        journal.registry_entry_added = true;
        let _ = service.cache_warm.enqueue_project_targets(&project_root);
        Ok(summary)
    })();

    match result {
        Ok(summary) => Ok(summary),
        Err(error) => {
            if journal.registry_entry_added
                || matches!(error, ProjectWriteError::RegistrationFailed { .. })
            {
                return Err(error);
            }
            journal.rollback(&project_root);
            Err(error)
        }
    }
}

pub(crate) fn import_project(
    service: &mut ProjectApplicationService,
    project_root: &Path,
    expected: &ProjectInspection,
    authorize: impl FnOnce(&Path) -> Result<(), ProjectWriteError>,
) -> Result<ProjectSummary, ProjectWriteError> {
    let current = inspection::inspect_project(project_root)?;
    if current != *expected {
        return Err(ProjectWriteError::ConcurrentChange);
    }

    match current.classification {
        ProjectInspectionClassification::NativeUsdHub => {
            // read_validated can recover or migrate the repository and write its manifest.
            authorize(project_root)?;
            let manifest = ManifestStore::read_validated(project_root).map_err(|_| {
                ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::ManifestUnavailable,
                }
            })?;
            let layout = ProjectStorageLayout::new(project_root);
            let ignore = install_managed_ignore(project_root).map_err(|error| {
                let message = error.to_string();
                if message.contains("broad") {
                    ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::IgnoreConflict,
                    }
                } else {
                    ProjectWriteError::Failed {
                        code: ProjectWriteErrorCode::FilesystemFailure,
                    }
                }
            })?;
            if layout.ensure_local_state_roots().is_err() {
                restore_ignore(project_root, ignore);
                return Err(ProjectWriteError::Failed {
                    code: ProjectWriteErrorCode::FilesystemFailure,
                });
            }
            let manifest = crate::project::scene::root::ensure_protected_root_scene_atomic(
                project_root,
                manifest.raw(),
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            })?;
            if let Err(error) = crate::project::models::link::migrate_linked_source_provenance(
                project_root,
                &manifest,
            ) {
                log::warn!(
                    "Linked Scene provenance migration skipped for {}: {error:#}",
                    project_root.display()
                );
            }
            let application_id = service
                .registry
                .find_by_repository(project_root)
                .map(|entry| entry.project_id())
                .or_else(|| {
                    (service.registry.get(manifest.project_id).is_some())
                        .then(usd_project::ProjectId::new_v4)
                })
                .unwrap_or(manifest.project_id);
            let summary = inspection::project_summary_as(&manifest, project_root, application_id)?;
            let _ = service.cache_warm.enqueue_project_targets(project_root);
            service
                .registry
                .register_scoped(application_id, manifest.project_id, project_root, None)
                .map_err(|_| ProjectWriteError::RegistrationFailed {
                    project_created: true,
                })?;
            Ok(summary)
        }
        ProjectInspectionClassification::AdoptableGit => {
            adopt_git_project(service, project_root, &current, authorize)
        }
        ProjectInspectionClassification::Incompatible => Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::IncompatibleRepository,
        }),
    }
}

fn adopt_git_project(
    service: &mut ProjectApplicationService,
    project_root: &Path,
    inspection: &ProjectInspection,
    authorize: impl FnOnce(&Path) -> Result<(), ProjectWriteError>,
) -> Result<ProjectSummary, ProjectWriteError> {
    let layout = ProjectStorageLayout::new(project_root);
    let had_manifest = layout.readable_manifest_path().is_file();
    let had_scenes = layout.scenes_dir().exists();
    let had_cache = layout.cache_dir().exists();
    let had_recovery = layout.recovery_dir().exists();
    authorize(project_root)?;
    let ignore = install_managed_ignore(project_root).map_err(|error| {
        if error.to_string().contains("broad") {
            ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::IgnoreConflict,
            }
        } else {
            ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            }
        }
    })?;
    let project_id = usd_project::ProjectId::new_v4();
    let base_manifest = ProjectManifestV1::new(
        project_id,
        &inspection.display_name,
        ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    let mut created_root_scene = None;
    let result = (|| {
        layout
            .ensure_local_state_roots()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::FilesystemFailure,
            })?;
        let migrated_manifest = crate::project::scene::root::ensure_protected_root_scene_atomic(
            project_root,
            &base_manifest,
        )
        .map_err(|_| ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::ManifestUnavailable,
        })?;
        if let ProjectRoot::Scene(scene_id) = migrated_manifest.root {
            if let Some(scene) = migrated_manifest
                .scenes
                .iter()
                .find(|scene| scene.id == scene_id)
            {
                created_root_scene = Some(layout.canonical_root_scene_path(&scene.storage_key));
            }
        }
        let validated =
            ManifestStore::read_validated(project_root).map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ManifestUnavailable,
            })?;
        let summary = inspection::project_summary(validated.raw(), project_root)?;
        service
            .registry
            .register(project_id, project_root, None)
            .map_err(|_| ProjectWriteError::RegistrationFailed {
                project_created: true,
            })?;
        let _ = service.cache_warm.enqueue_project_targets(project_root);
        Ok(summary)
    })();

    if result.is_err() && !matches!(&result, Err(ProjectWriteError::RegistrationFailed { .. })) {
        if !had_manifest {
            let _ = fs::remove_file(layout.manifest_path());
        }
        if let Some(root_scene_path) = created_root_scene {
            let _ = fs::remove_file(root_scene_path);
        }
        if !had_scenes {
            let _ = fs::remove_dir(layout.scenes_dir());
        }
        if !had_cache {
            let _ = fs::remove_dir(layout.cache_dir());
        }
        if !had_recovery {
            let _ = fs::remove_dir(layout.recovery_dir());
        }
        if ignore.changed {
            restore_ignore(project_root, ignore);
        }
    }
    result
}

fn validate_project_name(name: &str) -> Result<(), ProjectWriteError> {
    if project_protocol::validate_project_name(name).is_err() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::InvalidProjectName,
        });
    }
    Ok(())
}

fn restore_ignore(project_root: &Path, change: IgnoreChange) {
    let _ = crate::project::storage::restore_gitignore(project_root, &change);
}

#[derive(Default)]
struct CreateProjectJournal {
    project_dir_created: bool,
    registry_entry_added: bool,
}

impl CreateProjectJournal {
    fn rollback(&self, project_root: &Path) {
        if self.project_dir_created && !self.registry_entry_added {
            let _ = fs::remove_dir_all(project_root);
        }
    }
}
