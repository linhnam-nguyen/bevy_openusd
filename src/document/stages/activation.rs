use std::{collections::HashMap, fs, path::PathBuf, time::Instant};

use project_protocol::{
    ProjectActivationCommand, ProjectReadError, ProjectReadErrorCode, ProjectStageTarget,
};
use usd_project::ProjectId;

use crate::cache::{
    ProjectCacheIdentity, ProjectCacheTarget,
    contract::SceneCacheActivation,
    warming::{ProjectCachePreparation, ProjectCacheWarmQueue},
};
use crate::project::scene::authoring::scene_path;
use crate::project::service::ProjectApplicationService;

/// Result of the compile-time OpenUSD Stage thread-safety probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StageSendProbeOutcome {
    NotSend,
}

/// OpenUSD `Stage` is intentionally kept on the Bevy/main-world side of the
/// activation boundary. The probe below must continue to fail to compile if
/// the dependency ever changes its thread-safety contract.
///
/// ```compile_fail
/// fn requires_send<T: Send>() {}
/// requires_send::<openusd::usd::Stage>();
/// ```
pub(crate) const OPENUSD_STAGE_SEND_PROBE: StageSendProbeOutcome = StageSendProbeOutcome::NotSend;

/// Manifest-backed semantic labels for one resolved Project stage. This
/// neutral value crosses the library/binary boundary; the viewport converts
/// it into a Bevy resource at successful activation time.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectStagePresentationContext {
    pub root_path: Option<String>,
    pub root_name: Option<String>,
    pub target_names: HashMap<(String, String), String>,
}

/// Backend-only canonical stage target resolved from a Project identity.
///
/// This type never crosses the frontend or Project wire protocol. It exists
/// so the render host can hand the resolved path to the existing stage-open
/// lifecycle without teaching that lifecycle about registries or manifests.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectStageActivationTarget {
    pub project_id: ProjectId,
    pub target: ProjectStageTarget,
    pub project_root: PathBuf,
    pub path: PathBuf,
    pub(crate) archive_paths: Vec<PathBuf>,
    pub(crate) cache_identity: Option<ProjectCacheIdentity>,
    pub(crate) scene_cache: Option<SceneCacheActivation>,
    pub(crate) presentation: ProjectStagePresentationContext,
}

/// Stable Project-stage identity; resolved paths remain private to the host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveProjectStage {
    pub project_id: ProjectId,
    pub target: ProjectStageTarget,
    pub generation: u64,
}

/// Main-thread admission and completion authority for Project activations.
///
/// A preparation worker may finish an older request after a newer request was
/// admitted. The exact command remains the completion key, so such a result
/// can never replace the latest active Project stage.
#[derive(Clone, Debug, Default)]
pub struct ProjectActivationAuthority {
    latest_by_session: HashMap<String, ProjectActivationCommand>,
    active: Option<ActiveProjectStage>,
}

impl ProjectActivationAuthority {
    /// Records a newer valid request for a transport session.
    pub fn observe_request(
        &mut self,
        session_id: &str,
        command: &ProjectActivationCommand,
    ) -> bool {
        if session_id.trim().is_empty() || command.validate().is_err() {
            return false;
        }
        let is_newer = self
            .latest_by_session
            .get(session_id)
            .is_none_or(|latest| command.generation > latest.generation);
        if is_newer {
            self.latest_by_session
                .insert(session_id.to_owned(), command.clone());
        }
        is_newer
    }

    /// Checks the exact request that is currently allowed to commit.
    pub fn is_current(&self, session_id: &str, command: &ProjectActivationCommand) -> bool {
        self.latest_by_session
            .get(session_id)
            .is_some_and(|latest| latest == command)
    }

    /// Commits an activation only if it still belongs to the latest request.
    pub fn commit(&mut self, session_id: &str, command: &ProjectActivationCommand) -> bool {
        if !self.is_current(session_id, command) {
            return false;
        }
        self.active = Some(ActiveProjectStage {
            project_id: command.project_id,
            target: command.target.clone(),
            generation: command.generation,
        });
        true
    }

    pub fn active(&self) -> Option<&ActiveProjectStage> {
        self.active.as_ref()
    }
}

impl ProjectApplicationService {
    /// Resolve the canonical stage file for a registered Project stage target.
    ///
    /// Registry identity and manifest/root membership are validated before a
    /// path is returned. Empty Projects intentionally return `None` because
    /// they have no stage to open.
    pub fn resolve_stage_activation(
        &self,
        project_id: ProjectId,
        target: ProjectStageTarget,
    ) -> Result<Option<ProjectStageActivationTarget>, ProjectReadError> {
        let target_started = Instant::now();
        let (entry, manifest) = self.validated_project(project_id)?;
        let project_root = fs::canonicalize(entry.repository_locator())
            .map_err(|_| invalid_project_data(project_id))?;
        let path = match &target {
            ProjectStageTarget::ProjectRoot(root) => {
                if &manifest.raw().root != root {
                    return Err(invalid_project_data(project_id));
                }
                match root {
                    usd_project::ProjectRoot::Empty => return Ok(None),
                    usd_project::ProjectRoot::Scene(scene_id) => {
                        scene_path(entry.repository_locator(), *scene_id)
                    }
                    usd_project::ProjectRoot::Model(model_id) => {
                        crate::project::models::wrapper::model_wrapper_path(
                            entry.repository_locator(),
                            *model_id,
                        )
                    }
                }
            }
            ProjectStageTarget::Scene(scene_id) => {
                if manifest.scene(*scene_id).is_none() {
                    return Err(invalid_project_data(project_id));
                }
                scene_path(entry.repository_locator(), *scene_id)
            }
            ProjectStageTarget::Model(model_id) => {
                if manifest.model(*model_id).is_none() {
                    return Err(invalid_project_data(project_id));
                }
                crate::project::models::wrapper::model_wrapper_path(
                    entry.repository_locator(),
                    *model_id,
                )
            }
        };
        let path = fs::canonicalize(&path).map_err(|_| invalid_project_data(project_id))?;
        if !path.is_file() {
            return Err(invalid_project_data(project_id));
        }

        let archive_started = Instant::now();
        let archive_paths = crate::project::assets::package_discovery::for_target(
            &project_root,
            manifest.raw(),
            &target,
            &path,
        )
        .unwrap_or_else(|error| {
            log::warn!(
                "Project activation archive discovery failed for {}: {error:#}",
                path.display()
            );
            Vec::new()
        });
        log::debug!(
            "[project-loading] archive_discovery_ms={:.3} packages={} target={}",
            archive_started.elapsed().as_secs_f64() * 1_000.0,
            archive_paths.len(),
            path.display()
        );
        log::debug!(
            "[project-loading] target_resolution_ms={:.3} target={}",
            target_started.elapsed().as_secs_f64() * 1_000.0,
            path.display()
        );
        let presentation = presentation_context(&manifest, &target);
        Ok(Some(ProjectStageActivationTarget {
            project_id,
            target,
            project_root,
            path,
            archive_paths,
            cache_identity: None,
            scene_cache: None,
            presentation,
        }))
    }

    /// Probe the resolved target's derived cache without delaying Stage activation.
    pub(crate) fn prepare_cache_for_activation_with_source(
        &self,
        target: &ProjectStageActivationTarget,
        qualified_source: &mut Option<crate::cache::identity::QualifiedSceneSource>,
    ) -> (
        ProjectCachePreparation,
        Option<ProjectCacheIdentity>,
        Option<SceneCacheActivation>,
        Option<crate::cache::retention::CachePinGuard>,
    ) {
        *qualified_source = None;
        let scene_id = match target.target {
            ProjectStageTarget::Scene(scene_id)
            | ProjectStageTarget::ProjectRoot(usd_project::ProjectRoot::Scene(scene_id)) => {
                Some(scene_id)
            }
            _ => None,
        };
        if let Some(scene_id) = scene_id {
            let store = crate::cache::SceneCacheStore::new(&target.project_root);
            let activation =
                match store.load_activation_pinned_with_source(scene_id, qualified_source) {
                    Ok(activation) => activation,
                    Err(error) => {
                        log::warn!(
                            "Scene cache metadata probe failed for {scene_id} in {}: {error:#}",
                            target.project_root.display()
                        );
                        None
                    }
                };
            let state = activation
                .as_ref()
                .map_or(ProjectCachePreparation::FallbackRequired, |_| {
                    ProjectCachePreparation::Ready
                });
            let (activation, pin) = activation.unzip();
            return (state, None, activation, pin);
        }
        let cache_target = match target.target {
            ProjectStageTarget::ProjectRoot(_) => ProjectCacheTarget::ProjectRoot,
            ProjectStageTarget::Scene(scene_id) => ProjectCacheTarget::Scene {
                id: scene_id.to_string(),
            },
            ProjectStageTarget::Model(model_id) => ProjectCacheTarget::Model {
                id: model_id.to_string(),
            },
        };
        let identity_started = Instant::now();
        let identity = match ProjectCacheIdentity::for_project(
            &target.project_root,
            cache_target,
            viewport_protocol::RuntimeProfile::NativeMedium,
            crate::cache::hydration::default_project_cache_config_hash(),
        ) {
            Ok(identity) => identity,
            Err(error) => {
                log::warn!(
                    "Project cache activation identity could not be established for {}: {error:#}",
                    target.project_root.display()
                );
                return (ProjectCachePreparation::FallbackRequired, None, None, None);
            }
        };
        log::debug!(
            "[project-loading] cache_identity_ms={:.3} target={}",
            identity_started.elapsed().as_secs_f64() * 1_000.0,
            identity.target.key()
        );
        let probe_started = Instant::now();
        let state = ProjectCacheWarmQueue::probe_for_activation(
            &crate::cache::ProjectCacheStore::new(&target.project_root),
            &identity,
        );
        log::debug!(
            "[project-loading] cache_descriptor_probe_ms={:.3} state={state:?} target={}",
            probe_started.elapsed().as_secs_f64() * 1_000.0,
            identity.target.key()
        );
        (state, Some(identity), None, None)
    }
}

fn presentation_context(
    manifest: &usd_project::ValidatedProjectManifest,
    target: &ProjectStageTarget,
) -> ProjectStagePresentationContext {
    let root_path = match target {
        ProjectStageTarget::Model(_)
        | ProjectStageTarget::ProjectRoot(usd_project::ProjectRoot::Model(_)) => "/ModelRoot",
        _ => "/SceneRoot",
    };
    let mut context = ProjectStagePresentationContext {
        root_path: Some(root_path.to_owned()),
        root_name: None,
        target_names: Default::default(),
    };
    for scene in manifest.scenes() {
        context.target_names.insert(
            ("scene".to_owned(), scene.id.to_string()),
            scene.display_name.clone(),
        );
    }
    for model in manifest.models() {
        context.target_names.insert(
            ("model".to_owned(), model.id.to_string()),
            model.display_name.clone(),
        );
    }
    context.root_name = match target {
        ProjectStageTarget::ProjectRoot(_) => Some(manifest.raw().name.clone()),
        ProjectStageTarget::Scene(scene_id) => manifest
            .scene(*scene_id)
            .map(|entry| entry.display_name.clone()),
        ProjectStageTarget::Model(model_id) => manifest
            .model(*model_id)
            .map(|entry| entry.display_name.clone()),
    };
    context
}

fn invalid_project_data(project_id: ProjectId) -> ProjectReadError {
    ProjectReadError::Unavailable {
        project_id,
        code: ProjectReadErrorCode::InvalidProjectData,
    }
}

/// Production candidate for the Project stage/session boundary.
///
/// The candidate owns one opened and composition-validated OpenUSD Stage. The
/// Bevy lifecycle remains the sole producer of stage-derived hierarchy and
/// semantic/BIM resources after installation.
pub struct ProjectStageActivation {
    document: usd_bevy::LiveStage,
}

impl ProjectStageActivation {
    pub fn open(
        command: &ProjectActivationCommand,
        target: ProjectStageActivationTarget,
    ) -> Result<Self, String> {
        Self::open_with_prepared_source(
            command,
            target,
            None,
            &crate::cache::layer_mirror::active_binary_backing_qualification(),
        )
    }

    pub(crate) fn open_with_prepared_source(
        command: &ProjectActivationCommand,
        target: ProjectStageActivationTarget,
        source: Option<usd_bevy::live::PreparedDocumentSource>,
        qualification: &crate::cache::layer_mirror::BinaryBackingQualification,
    ) -> Result<Self, String> {
        if target.project_id != command.project_id || target.target != command.target {
            return Err("activation target does not match its command".to_owned());
        }
        let stage_started = Instant::now();
        use usd_git::GitRepository;
        let mapping_eligible = usd_git::Repository::open(&target.project_root)
            .ok()
            .and_then(|repository| repository.working_tree_status().ok())
            .is_some_and(|status| !status.dirty);
        let mapping_root = mapping_eligible.then_some(target.project_root.as_path());
        let worktree_state = if mapping_eligible {
            crate::cache::layer_mirror::WorktreeState::Clean
        } else {
            crate::cache::layer_mirror::WorktreeState::Dirty
        };
        let active_profile = qualification.active_profile();
        let mirror_profile =
            active_profile.filter(|profile| profile.allows_worktree_state(worktree_state));
        if mirror_profile.is_none() {
            let reason = if let Some(disable_reason) = qualification.disable_reason() {
                format!("{disable_reason:?}")
            } else if active_profile.is_some() {
                "dirty_worktree_disallowed".to_owned()
            } else {
                "environment_mismatch".to_owned()
            };
            log::debug!(
                "[project-loading] layer_mirror_disabled target={} reason={reason}",
                target.path.display(),
            );
        }
        // Original-file memory mapping requires a clean Git working tree,
        // whereas derived binary mirrors are verified against exact saved
        // canonical bytes and use immutable owned buffers in dirty worktrees.
        let cache_present = mirror_profile.is_some()
            && matches!(
                crate::cache::sync::qualified_cache_root(&target.project_root, false),
                Ok(Some(_))
            );
        let effective_source = source.or_else(|| {
            cache_present
                .then(|| usd_bevy::live::PreparedDocumentSource::capture(&target.path).ok())
                .flatten()
        });
        let prepared = effective_source.and_then(|source| {
            let mirror_lookup = if cache_present {
                source
                    .source_fingerprint()
                    .and_then(|fingerprint| {
                        crate::cache::layer_mirror::LayerMirrorStore::with_qualification(
                            &target.project_root,
                            qualification.clone(),
                        )
                        .lookup_binary_backing_for_source(source.source_files(), &fingerprint)
                    })
                    .map_err(|error| {
                        log::debug!(
                            "[project-loading] layer_mirror_lookup_fallback target={} error={error:#}",
                            target.path.display()
                        );
                    })
                    .ok()
            } else {
                None
            };
            let open_result = match mirror_lookup {
                Some(lookup) if !lookup.backing.is_empty() => {
                    let matched = lookup.report.matched_layers.len();
                    let fallbacks = lookup.report.fallback_reasons.len();
                    let _mirror_lease = lookup.lease;
                    let result = usd_bevy::LiveStage::open_prepared_document_with_binary_backing(
                        &target.path,
                        source,
                        mapping_root,
                        lookup.backing,
                    );
                    if let Ok(document) = &result {
                        let mapped_canonical = document
                            .binary_backing_admission()
                            .map_or(0, |admission| admission.canonical.mapped.len());
                        log::debug!(
                            "[project-loading] layer_mirror_backing_applied target={} matched={matched} mapped_canonical={mapped_canonical} fallbacks={fallbacks}",
                            target.path.display()
                        );
                    }
                    result
                }
                Some(lookup) => {
                    if lookup.report.invalidation_barrier_active {
                        log::debug!(
                            "[project-loading] layer_mirror_skipped_invalidation_barrier target={}",
                            target.path.display()
                        );
                    }
                    usd_bevy::LiveStage::open_prepared_document(&target.path, source, mapping_root)
                }
                None => {
                    usd_bevy::LiveStage::open_prepared_document(&target.path, source, mapping_root)
                }
            };
            match open_result {
                Ok(document) => {
                    log::info!("[project-loading] prepared_source_reused target={}", target.path.display());
                    Some(document)
                }
                Err(error) => {
                    log::info!("[project-loading] prepared_source_rejected target={} error={error:#}", target.path.display());
                    None
                }
            }
        });
        if prepared.is_none() {
            log::info!(
                "[project-loading] prepared_source_fallback target={}",
                target.path.display()
            );
        }
        let document = match prepared {
            Some(document) => Ok(document),
            None if mapping_eligible => {
                usd_bevy::LiveStage::open_project_document(&target.path, &target.project_root)
            }
            None => usd_bevy::LiveStage::open_document(&target.path),
        }
        .map_err(|error| format!("open activated Stage: {error:#}"))?;
        log::debug!(
            "[project-loading] stage_open_ms={:.3} target={}",
            stage_started.elapsed().as_secs_f64() * 1_000.0,
            target.path.display()
        );
        Ok(Self { document })
    }

    pub fn into_stage(self) -> openusd::usd::Stage {
        self.document.stage.clone()
    }

    pub(crate) fn into_live_stage(self) -> usd_bevy::LiveStage {
        self.document
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/stages/activation_authority_tests.rs"]
mod authority_tests;
