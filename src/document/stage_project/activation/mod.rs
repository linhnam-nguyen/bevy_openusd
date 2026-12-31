//! Render-host Project activation boundary.
//!
//! Transport code submits stable Project identity. This module is the only
//! place where that identity is resolved through the Project application
//! service and handed to the existing LiveStage stage-open lifecycle.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
};

use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::prelude::{App, Resource, Update};
use viewport_streaming::ProjectActivationRequest;

use crate::cache::warming::ProjectCacheWarmQueue;
use crate::project::service::ProjectActivationAuthority;
use crate::project::service::ProjectApplicationService;

use crate::viewport::rendering::offscreen::cache_presentation;
use crate::viewport::rendering::residency::activation_preview::PreparedCachePreview;
mod flow;
mod queue;
mod support;

use queue::{ActivationCancellation, LatestActivationQueue};

const PROJECT_REGISTRY_PATH_ENV: &str = "USDHUB_PROJECT_WORKSPACE_REGISTRY";
/// Host-owned locator for the machine-local Project registry.
#[derive(Resource)]
pub(super) struct ProjectStageActivationRuntime {
    preparation: ProjectActivationPreparation,
    _cache_warm: ProjectCacheWarmQueue,
}

#[derive(Resource, Default)]
pub(super) struct ProjectActivationAuthorityRuntime(ProjectActivationAuthority);

/// Canonical loaded target identity used by the local renderer handoff.
pub(crate) fn active_project_stage(
    world: &bevy::prelude::World,
) -> Option<crate::project::service::ActiveProjectStage> {
    world
        .get_resource::<ProjectActivationAuthorityRuntime>()?
        .0
        .active()
        .cloned()
}

struct ProjectActivationPreparation {
    requests: Arc<LatestActivationQueue>,
    receiver: Mutex<Receiver<PreparedActivationUpdate>>,
    cancellation: Arc<ActivationCancellation>,
}

struct PreparedProjectActivation {
    request: ProjectActivationRequest,
    target: Result<Option<PreparedTarget>, String>,
}

enum PreparedActivationUpdate {
    Target(PreparedProjectActivation),
    Metadata {
        request: ProjectActivationRequest,
        read_model: crate::viewport::stage::CandidateReadModel,
    },
}

type SourceResult = Result<usd_bevy::live::PreparedDocumentSource, String>;
type PendingSource = Mutex<Receiver<SourceResult>>;

struct SourcePreparationJob {
    request: ProjectActivationRequest,
    path: PathBuf,
    reply: SyncSender<SourceResult>,
}

struct PreparedTarget {
    target: crate::project::service::ProjectStageActivationTarget,
    preview: Option<PreparedCachePreview>,
    _cache_pin: Option<crate::cache::retention::CachePinGuard>,
    source: Option<PendingSource>,
}

/// Cache-first activation continuation. The bootstrap is committed in one
/// update, then the canonical Stage is opened in a later update so Bevy gets
/// a render opportunity before the potentially blocking OpenUSD boundary.
#[derive(Resource)]
pub(super) struct PendingCanonicalStageActivation {
    pub(super) request: ProjectActivationRequest,
    pub(super) target: crate::project::service::ProjectStageActivationTarget,
    pub(super) wait_for_next_update: bool,
    pub(super) warm: bool,
    pub(super) _cache_pin: Option<crate::cache::retention::CachePinGuard>,
    seed_preview: Option<PreparedCachePreview>,
    source: Option<PendingSource>,
}

impl Drop for ProjectStageActivationRuntime {
    fn drop(&mut self) {
        self.preparation.requests.close();
        self._cache_warm.shutdown_without_waiting();
    }
}

impl Drop for ProjectActivationPreparation {
    fn drop(&mut self) {
        self.requests.close();
    }
}

impl ProjectStageActivationRuntime {
    pub(super) fn from_environment() -> Self {
        let registry_path = std::env::var_os(PROJECT_REGISTRY_PATH_ENV).map(PathBuf::from);
        if registry_path.is_none() {
            bevy::log::warn!(
                "[project-activation] {PROJECT_REGISTRY_PATH_ENV} is not configured; Project stage activation is unavailable"
            );
        }
        Self::with_registry_path(registry_path)
    }

    fn with_registry_path(registry_path: Option<PathBuf>) -> Self {
        let requests = Arc::new(LatestActivationQueue::new());
        let (prepared, receiver) = sync_channel(2);
        let cancellation = Arc::new(ActivationCancellation::default());
        let cache_warm = ProjectCacheWarmQueue::default();
        let worker_requests = Arc::clone(&requests);
        let worker_cancellation = Arc::clone(&cancellation);
        let worker_cache_warm = cache_warm.clone();
        let source_cancellation = Arc::clone(&cancellation);
        let (source_sender, source_receiver) = sync_channel::<SourcePreparationJob>(1);
        std::thread::Builder::new()
            .name("project-activation-source".to_owned())
            .spawn(move || {
                while let Ok(job) = source_receiver.recv() {
                    if !source_cancellation.is_current(&job.request) {
                        continue;
                    }
                    let result = usd_bevy::live::PreparedDocumentSource::capture(&job.path)
                        .map_err(|error| format!("capture activated USD source: {error:#}"));
                    if source_cancellation.is_current(&job.request) {
                        let _ = job.reply.try_send(result);
                    }
                }
            })
            .expect("Project source preparation worker must start");
        std::thread::Builder::new()
            .name("project-activation-preparation".to_owned())
            .spawn(move || {
                while let Some(queued) = worker_requests.take() {
                    let queue_wait_ms = queued.enqueued_at.elapsed().as_secs_f64() * 1_000.0;
                    let request = queued.request;
                    bevy::log::debug!(
                        "[project-loading] activation_queue_wait_ms={queue_wait_ms:.3} request={}",
                        request.command.request_id
                    );
                    let mut qualified_source = None;
                    let target = resolve_project_activation_with_cache(
                        registry_path.as_deref(),
                        &request,
                        &worker_cache_warm,
                        &worker_cancellation,
                        queued.prepare_preview,
                        Some(&source_sender),
                        &mut qualified_source,
                    );
                    let metadata_target = target
                        .as_ref()
                        .ok()
                        .and_then(Option::as_ref)
                        .map(|prepared| prepared.target.clone());
                    if prepared
                        .send(PreparedActivationUpdate::Target(
                            PreparedProjectActivation {
                                request: request.clone(),
                                target,
                            },
                        ))
                        .is_err()
                    {
                        break;
                    }
                    // Optional logical/BIM data must never delay delivery of
                    // an eligible geometry target. Late results carry the same
                    // request and have no authority over a retired candidate.
                    if let Some(target) = metadata_target
                        && worker_cancellation.is_current(&request)
                        && let Some(read_model) =
                            crate::viewport::stage::CandidateReadModel::prepare_with_source(
                                &target,
                                request.command.generation,
                                queued.semantic_config,
                                qualified_source.as_ref(),
                            )
                        && worker_cancellation.is_current(&request)
                        && prepared
                            .send(PreparedActivationUpdate::Metadata {
                                request,
                                read_model,
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("Project activation preparation worker must start");

        Self {
            preparation: ProjectActivationPreparation {
                requests,
                receiver: Mutex::new(receiver),
                cancellation,
            },
            _cache_warm: cache_warm,
        }
    }

    fn submit(
        &self,
        request: ProjectActivationRequest,
        prepare_preview: bool,
        semantic_config: usd_semantic::SemanticConfig,
    ) -> Option<ProjectActivationRequest> {
        self.preparation.cancellation.supersede(&request);
        self.preparation
            .requests
            .replace(request, prepare_preview, semantic_config)
    }

    fn take_prepared(&self) -> Option<PreparedActivationUpdate> {
        let receiver = self
            .preparation
            .receiver
            .lock()
            .expect("Project activation preparation receiver is not poisoned");
        match receiver.try_recv() {
            Ok(prepared) => Some(prepared),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }
}

fn resolve_project_activation(
    registry_path: Option<&Path>,
    request: &ProjectActivationRequest,
) -> Result<Option<crate::project::service::ProjectStageActivationTarget>, String> {
    let cache_warm = ProjectCacheWarmQueue::default();
    let cancellation = ActivationCancellation::default();
    cancellation.supersede(request);
    resolve_project_activation_with_cache(
        registry_path,
        request,
        &cache_warm,
        &cancellation,
        false,
        None,
        &mut None,
    )
    .map(|target| target.map(|prepared| prepared.target))
}

fn resolve_project_activation_with_cache(
    registry_path: Option<&Path>,
    request: &ProjectActivationRequest,
    cache_warm: &ProjectCacheWarmQueue,
    cancellation: &ActivationCancellation,
    prepare_preview: bool,
    source_sender: Option<&SyncSender<SourcePreparationJob>>,
    qualified_source: &mut Option<crate::cache::identity::QualifiedSceneSource>,
) -> Result<Option<PreparedTarget>, String> {
    *qualified_source = None;
    let Some(registry_path) = registry_path else {
        return Err("Project activation registry is unavailable".to_owned());
    };
    if !cancellation.is_current(request) {
        return Err("stale Project activation preparation was superseded".to_owned());
    }
    let service = ProjectApplicationService::open_with_cache_warm(
        registry_path.to_path_buf(),
        cache_warm.clone(),
    )
    .map_err(|error| format!("Project activation service is unavailable: {error}"))?;
    service.prepare_project_root_for_activation(request.command.project_id);
    let target = service
        .resolve_stage_activation(request.command.project_id, request.command.target.clone())
        .map_err(|error| format!("Project stage activation was rejected: {error}"))?;
    if !cancellation.is_current(request) {
        return Err("stale Project activation preparation was superseded".to_owned());
    }
    let Some(mut target) = target else {
        return Ok(None);
    };
    // Begin source discovery at exactly the cache-qualification boundary.
    // On saturation the existing main-world source open remains the fallback.
    let source = source_sender.and_then(|sender| {
        let (reply, receiver) = sync_channel(1);
        sender
            .try_send(SourcePreparationJob {
                request: request.clone(),
                path: target.path.clone(),
                reply,
            })
            .ok()
            .map(|_| Mutex::new(receiver))
    });
    let (cache_preparation, identity, scene_cache, mut pin) =
        service.prepare_cache_for_activation_with_source(&target, qualified_source);
    target.cache_identity = identity;
    target.scene_cache = scene_cache;
    match cache_preparation {
        crate::cache::warming::ProjectCachePreparation::Ready => {}
        crate::cache::warming::ProjectCachePreparation::Empty => {
            bevy::log::debug!("[project-cache] activation target is empty")
        }
        crate::cache::warming::ProjectCachePreparation::FallbackRequired => {
            bevy::log::debug!(
                "[project-cache] activation cache unavailable; canonical source fallback remains active"
            );
            // Recovery is queued after foreground projection and presentation.
            // Avoid competing with the fallback source open and mesh extraction.
        }
    }
    let preview = if let Some(cache) = target.scene_cache.as_ref() {
        match PreparedCachePreview::prepare(&target.project_root, cache, &mut pin, prepare_preview)
        {
            Ok(preview) => preview,
            Err(error) => {
                bevy::log::debug!("[project-cache] warm preview fallback: {error:#}");
                None
            }
        }
    } else {
        None
    };
    if !cancellation.is_current(request) {
        return Err("stale Project activation preparation was superseded".to_owned());
    }
    Ok(Some(PreparedTarget {
        target,
        preview,
        _cache_pin: pin,
        source,
    }))
}

// Only activation-triggered recovery is deferred; existing independent cache
// jobs continue to follow their own scheduling and retention rules.
#[allow(clippy::too_many_arguments)]
fn recover_cache_after_projection(
    runtime: bevy::prelude::Res<ProjectStageActivationRuntime>,
    stage: Option<bevy::prelude::NonSend<usd_bevy::LiveStage>>,
    info: Option<bevy::prelude::Res<crate::viewport::stage::StageInfo>>,
    projection: Option<bevy::prelude::Res<usd_bevy::ProgressiveProjectionState>>,
    owner: Option<bevy::prelude::Res<crate::viewport::stage::SceneCacheOwnershipContext>>,
    presentation: Option<bevy::prelude::Res<crate::viewport::stage::SceneCachePresentation>>,
    input_lock: Option<bevy::prelude::Res<crate::viewport::stage::StageActivationInputLock>>,
    semantic_sync: Option<bevy::prelude::Res<crate::semantic::viewport::SemanticSyncState>>,
    initial_worker: Option<bevy::prelude::Res<crate::semantic::viewport::InitialSemanticWorker>>,
    mut observed: bevy::prelude::Local<Option<(u64, u64)>>,
) {
    let (Some(stage), Some(info), Some(projection), Some(owner)) = (stage, info, projection, owner)
    else {
        return;
    };
    let identity = (info.activation_generation, stage.session_id());
    if input_lock.is_some()
        || identity.0 == 0
        || *observed == Some(identity)
        || projection.session_id() != Some(identity.1)
        || !projection.native_instance_dependencies_ready()
        || info.initial_gpu_projection.as_ref().is_some_and(|status| {
            !matches!(status, viewport_protocol::InitialGpuProjection::Complete)
        })
        || semantic_sync.as_deref().is_some_and(|state| {
            state.is_background_initial_semantic_busy(
                identity.0,
                identity.1,
                &stage,
                initial_worker.is_some(),
            )
        })
    {
        return;
    }
    *observed = Some(identity);
    if presentation
        .as_ref()
        .is_some_and(|cache| cache.scene_id == owner.scene_id)
    {
        return;
    }
    bevy::log::info!(
        "[project-loading] scene_cache_recovery_queued scene={}",
        owner.scene_id
    );
    runtime
        ._cache_warm
        .recover_activated_scene(&owner.project_root, owner.scene_id);
}

pub(super) fn install(app: &mut App) {
    cache_presentation::install(app);
    crate::viewport::rendering::offscreen::projection_readback::install(app);
    let activation_runtime = match app
        .world()
        .get_resource::<crate::app::hosts::owner::HostProjectRegistry>()
    {
        Some(registry) => {
            ProjectStageActivationRuntime::with_registry_path(Some(registry.0.clone()))
        }
        None => ProjectStageActivationRuntime::from_environment(),
    };
    app.insert_resource(activation_runtime)
        .insert_resource(ProjectActivationAuthorityRuntime::default())
        .add_systems(
            Update,
            flow::process_project_activations
                .before(usd_bevy::LiveStageSet::Project)
                .before(crate::viewport::stage::spawn_when_ready),
        )
        .add_systems(
            Update,
            flow::continue_deferred_stage_activation
                .after(flow::process_project_activations)
                .before(usd_bevy::LiveStageSet::Project)
                .before(crate::api::ViewportBridgeSet::ApplyCommands),
        )
        .add_systems(
            Update,
            recover_cache_after_projection.after(usd_bevy::LiveStageSet::Presentation),
        );
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/stage/project/activation/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/stage/project/activation/cache_tests.rs"]
mod cache_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/stage/project/activation/production_tests.rs"]
pub(crate) mod production_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/stage/project/activation/test_support.rs"]
pub(super) mod test_support;
