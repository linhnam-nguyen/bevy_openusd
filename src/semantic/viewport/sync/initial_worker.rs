//! Two-phase cancellable background worker for clean file-backed initial
//! semantic extraction (Phase 1: fast BIM readiness; Phase 2: provenance-fenced
//! derived semantic index & Turso cache persistence).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Instant;

use anyhow::ensure;
use bevy::prelude::Resource;
use openusd::ar::SharedBuffer;
use openusd::usd::Stage;
use usd_bevy::LiveRevision;
use usd_model::{
    DerivedSemanticIndex, HashDigest, SemanticSnapshot, SnapshotSource, SourceDocumentScope,
};
use usd_project::{SceneId, SceneMemberId};
use usd_semantic::{
    DerivedExtractionInput, ProfileRegistry, SemanticConfig, SemanticExtractor,
    ValidatedEngineeringProfile, compute_derived_provenance,
};
use viewport_protocol::BimClassificationFieldCatalogue;

use super::derived;
use crate::bim::{BimReadIndex, BimReadService};
use crate::semantic::store::{
    DerivedIndexLoadSource, DerivedIndexProbeOutcome, PersistDerivedOutcome,
    SEMANTIC_CACHE_RELATIVE_PATH, compute_portable_stage_source_proof_hash,
    compute_portable_stage_source_proof_hash_from_stage, match_stage_engineering_profile,
    persist_rebuilt_derived_index_shared, probe_derived_index_cache,
    resolve_project_layer_source_scopes, resolve_project_prior_profile_hash,
};

/// Identity key fencing a background initial semantic job to a single clean
/// stage activation and semantic configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::semantic::viewport) struct InitialSemanticJobKey {
    pub(super) job_id: u64,
    pub(super) activation_generation: u64,
    pub(super) session_id: u64,
    pub(super) live_revision: LiveRevision,
    pub(super) config_hash: HashDigest,
}

/// Active background initial semantic job handle held by [`SemanticSyncState`].
///
/// Dropping or replacing the handle automatically flips the shared cancellation
/// flag so any in-flight worker thread aborts before publishing or persisting.
pub(in crate::semantic::viewport) struct ActiveInitialSemanticJob {
    pub(super) key: InitialSemanticJobKey,
    cancelled: Arc<AtomicBool>,
    pub(in crate::semantic::viewport) snapshot_installed: bool,
    pub(in crate::semantic::viewport) derived_installed: bool,
}

impl ActiveInitialSemanticJob {
    fn new(key: InitialSemanticJobKey, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            key,
            cancelled,
            snapshot_installed: false,
            derived_installed: false,
        }
    }

    pub(in crate::semantic::viewport) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(in crate::semantic::viewport) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(in crate::semantic::viewport) fn matches_stage(
        &self,
        activation_generation: u64,
        session_id: u64,
    ) -> bool {
        self.key.activation_generation == activation_generation && self.key.session_id == session_id
    }
}

impl Drop for ActiveInitialSemanticJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Owned, sendable inputs for one two-phase background initial semantic job.
pub(super) struct InitialSemanticWork {
    pub(super) key: InitialSemanticJobKey,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) opened_source_path: PathBuf,
    pub(super) sealed_files_for_digest_warm: Option<BTreeMap<PathBuf, SharedBuffer>>,
    pub(super) config: SemanticConfig,
    pub(super) project_root: Option<PathBuf>,
    pub(super) scene_id: Option<SceneId>,
    pub(super) source_scope: SourceDocumentScope,
    pub(super) fallback_member_ids: Vec<SceneMemberId>,
}

impl InitialSemanticWork {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Source classification carried by [`InitialSemanticEvent::DerivedReady`].
pub(super) enum InitialDerivedSource {
    CachedTurso,
    RebuiltPendingPersist,
    CanonicalFallback { reason: String },
}

/// Events published by the background initial semantic worker for main-thread
/// validation and installation inside `synchronize_live_stage`.
pub(super) enum InitialSemanticEvent {
    SnapshotReady {
        key: InitialSemanticJobKey,
        snapshot: Arc<SemanticSnapshot>,
        bim_index: Arc<BimReadIndex>,
        catalogue: BimClassificationFieldCatalogue,
        sealed_file_digests: Option<BTreeMap<PathBuf, String>>,
        extract_ms: f64,
    },
    SnapshotFailed {
        key: InitialSemanticJobKey,
        error: String,
    },
    DerivedReady {
        key: InitialSemanticJobKey,
        index: Arc<DerivedSemanticIndex>,
        cache_database_path: Option<PathBuf>,
        profile_registry: Option<Arc<ProfileRegistry>>,
        matched_profile: Option<Arc<ValidatedEngineeringProfile>>,
        load_source: InitialDerivedSource,
        extract_ms: f64,
    },
    DerivedPersisted {
        key: InitialSemanticJobKey,
        index_id: HashDigest,
        load_source: DerivedIndexLoadSource,
        persist_ms: f64,
    },
    DerivedFailed {
        key: InitialSemanticJobKey,
        error: String,
    },
}

impl InitialSemanticEvent {
    pub(super) fn key(&self) -> InitialSemanticJobKey {
        match self {
            Self::SnapshotReady { key, .. }
            | Self::SnapshotFailed { key, .. }
            | Self::DerivedReady { key, .. }
            | Self::DerivedPersisted { key, .. }
            | Self::DerivedFailed { key, .. } => *key,
        }
    }
}

#[derive(Default)]
struct InitialSemanticQueueState {
    pending: Option<InitialSemanticWork>,
    active_cancel: Option<Arc<AtomicBool>>,
    closed: bool,
}

struct InitialSemanticQueue {
    state: Mutex<InitialSemanticQueueState>,
    wake: Condvar,
}

impl InitialSemanticQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(InitialSemanticQueueState::default()),
            wake: Condvar::new(),
        }
    }

    fn submit(&self, work: InitialSemanticWork) {
        if let Ok(mut state) = self.state.lock() {
            if state.closed {
                work.cancelled.store(true, Ordering::Release);
                return;
            }
            if let Some(active) = state.active_cancel.as_ref() {
                active.store(true, Ordering::Release);
            }
            if let Some(previous) = state.pending.replace(work) {
                previous.cancelled.store(true, Ordering::Release);
            }
            self.wake.notify_one();
        }
    }

    fn cancel_active(&self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(active) = state.active_cancel.as_ref() {
                active.store(true, Ordering::Release);
            }
            if let Some(previous) = state.pending.take() {
                previous.cancelled.store(true, Ordering::Release);
            }
        }
    }

    fn pop(&self) -> Option<InitialSemanticWork> {
        let mut state = self.state.lock().ok()?;
        loop {
            if let Some(work) = state.pending.take() {
                if work.is_cancelled() {
                    continue;
                }
                state.active_cancel = Some(Arc::clone(&work.cancelled));
                return Some(work);
            }
            state.active_cancel = None;
            if state.closed {
                return None;
            }
            state = self.wake.wait(state).ok()?;
        }
    }

    fn clear_active_if_matches(&self, token: &Arc<AtomicBool>) {
        if let Ok(mut state) = self.state.lock()
            && state
                .active_cancel
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, token))
        {
            state.active_cancel = None;
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(active) = state.active_cancel.as_ref() {
                active.store(true, Ordering::Release);
            }
            if let Some(previous) = state.pending.take() {
                previous.cancelled.store(true, Ordering::Release);
            }
            state.closed = true;
            self.wake.notify_all();
        }
    }
}

/// Bevy resource owning the background worker thread that runs two-phase
/// initial semantic extraction off the main frame thread.
#[derive(Resource)]
pub(crate) struct InitialSemanticWorker {
    queue: Arc<InitialSemanticQueue>,
    results: Mutex<mpsc::Receiver<InitialSemanticEvent>>,
    next_job_id: AtomicU64,
}

impl Default for InitialSemanticWorker {
    fn default() -> Self {
        let queue = Arc::new(InitialSemanticQueue::new());
        let (sender, receiver) = mpsc::channel();
        let worker_queue = Arc::clone(&queue);
        thread::Builder::new()
            .name("usdview-initial-semantic-worker".to_owned())
            .spawn(move || worker_loop(worker_queue, sender))
            .expect("initial semantic worker thread should start");
        Self {
            queue,
            results: Mutex::new(receiver),
            next_job_id: AtomicU64::new(0),
        }
    }
}

impl Drop for InitialSemanticWorker {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl InitialSemanticWorker {
    pub(super) fn submit(&self, mut work: InitialSemanticWork) -> ActiveInitialSemanticJob {
        let job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed) + 1;
        work.key.job_id = job_id;
        let key = work.key;
        let cancelled = Arc::clone(&work.cancelled);
        self.queue.submit(work);
        ActiveInitialSemanticJob::new(key, cancelled)
    }

    pub(crate) fn cancel_active(&self) {
        self.queue.cancel_active();
    }

    pub(super) fn drain_events(&self) -> Vec<InitialSemanticEvent> {
        let Ok(receiver) = self.results.lock() else {
            return Vec::new();
        };
        receiver.try_iter().collect()
    }
}

fn worker_loop(queue: Arc<InitialSemanticQueue>, results: mpsc::Sender<InitialSemanticEvent>) {
    while let Some(work) = queue.pop() {
        let token = Arc::clone(&work.cancelled);
        run_initial_semantic_work(work, &results);
        queue.clear_active_if_matches(&token);
    }
}

fn run_initial_semantic_work(
    mut work: InitialSemanticWork,
    results: &mpsc::Sender<InitialSemanticEvent>,
) {
    if work.is_cancelled() {
        return;
    }

    // Phase 1: fast BIM readiness (stage open + SemanticSnapshot + BimReadIndex + catalogue).
    let phase1_started = Instant::now();
    let stage_path_str = work.opened_source_path.to_string_lossy().into_owned();
    let stage = match Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&stage_path_str)
    {
        Ok(stage) => stage,
        Err(error) => {
            if !work.is_cancelled() {
                let _ = results.send(InitialSemanticEvent::SnapshotFailed {
                    key: work.key,
                    error: format!("{error:#}"),
                });
            }
            return;
        }
    };

    if work.is_cancelled() {
        return;
    }

    let extractor = SemanticExtractor::new(work.config.clone());
    let source = SnapshotSource::Working {
        session: "viewport-working".to_owned(),
        live_revision: work.key.live_revision.0,
    };
    let snapshot = match extractor.extract(&stage, source) {
        Ok(snapshot) => Arc::new(snapshot),
        Err(error) => {
            if !work.is_cancelled() {
                let _ = results.send(InitialSemanticEvent::SnapshotFailed {
                    key: work.key,
                    error: format!("{error:#}"),
                });
            }
            return;
        }
    };

    if work.is_cancelled() {
        return;
    }

    let bim_index = Arc::new(BimReadIndex::build(snapshot.as_ref()));
    if work.is_cancelled() {
        return;
    }

    let catalogue = BimReadService::with_index(snapshot.as_ref(), Arc::clone(&bim_index))
        .classification_field_catalogue(work.key.live_revision.0);
    if work.is_cancelled() {
        return;
    }

    let sealed_file_digests = work.sealed_files_for_digest_warm.take().map(|files| {
        files
            .into_iter()
            .map(|(path, bytes)| (path, blake3::hash(bytes.as_ref()).to_hex().to_string()))
            .collect()
    });
    if work.is_cancelled() {
        return;
    }

    let phase1_ms = phase1_started.elapsed().as_secs_f64() * 1000.0;
    if results
        .send(InitialSemanticEvent::SnapshotReady {
            key: work.key,
            snapshot,
            bim_index,
            catalogue,
            sealed_file_digests,
            extract_ms: phase1_ms,
        })
        .is_err()
    {
        return;
    }

    // Phase 2: provenance-fenced derived semantic index & Turso cache lookup/persistence.
    if work.is_cancelled() {
        return;
    }
    let phase2_started = Instant::now();
    let key = work.key;
    let cancelled = Arc::clone(&work.cancelled);
    if let Err(error) = run_phase2_derived_index(work, stage, &extractor, results, phase2_started)
        && !cancelled.load(Ordering::Acquire)
    {
        let _ = results.send(InitialSemanticEvent::DerivedFailed {
            key,
            error: format!("{error:#}"),
        });
    }
}

fn run_phase2_derived_index(
    work: InitialSemanticWork,
    stage: Stage,
    extractor: &SemanticExtractor,
    results: &mpsc::Sender<InitialSemanticEvent>,
    phase2_started: Instant,
) -> anyhow::Result<()> {
    let profile_registry = match ProfileRegistry::load_latest_installed() {
        Ok(registry) => Some(Arc::new(registry)),
        Err(error) => {
            bevy::log::warn!(
                target: "semantic_sync",
                "[semantic-sync] engineering profile registry unavailable; continuing with generic derived extraction: {error}"
            );
            None
        }
    };
    if work.is_cancelled() {
        return Ok(());
    }

    let matched_profile = profile_registry
        .as_deref()
        .and_then(|registry| match_stage_engineering_profile(&stage, registry))
        .cloned()
        .map(Arc::new);
    if work.is_cancelled() {
        return Ok(());
    }

    let source_proof_hash = compute_portable_stage_source_proof_hash_from_stage(
        &stage,
        &work.opened_source_path,
        work.project_root.as_deref(),
        None,
    )
    .or_else(|_| {
        compute_portable_stage_source_proof_hash(
            &work.opened_source_path,
            work.project_root.as_deref(),
        )
    })
    .unwrap_or_else(|_| {
        derived::hash_all_participating_layers(
            &stage,
            work.project_root.as_deref(),
            work.key.live_revision,
            false,
            None,
        )
    });
    if work.is_cancelled() {
        return Ok(());
    }

    let revision_id = if let Some(scene_id) = work.scene_id {
        format!("clean:scene:{scene_id}")
    } else {
        "clean:document".to_owned()
    };
    let prior_profile_hash = work
        .project_root
        .as_deref()
        .and_then(|root| resolve_project_prior_profile_hash(root, matched_profile.as_deref()));

    let mut input = DerivedExtractionInput {
        source_scope: work.source_scope.clone(),
        source_proof_hash,
        revision_id,
        is_dirty_working: false,
        profile: matched_profile.as_deref(),
        prior_profile_hash,
        logical_root_dir: work.project_root.clone(),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let expected_provenance = compute_derived_provenance(&input, &work.config);
    if work.is_cancelled() {
        return Ok(());
    }

    let cache_database_path = work
        .project_root
        .as_deref()
        .map(|root| root.join(SEMANTIC_CACHE_RELATIVE_PATH));

    let Some(project_root) = work.project_root.as_deref() else {
        populate_phase2_lazy_inputs(&stage, None, &work, &mut input);
        if work.is_cancelled() {
            return Ok(());
        }
        let index = extractor.extract_derived_index(&stage, &input)?;
        drop(stage);
        if work.is_cancelled() {
            return Ok(());
        }
        let _ = results.send(InitialSemanticEvent::DerivedReady {
            key: work.key,
            index: Arc::new(index),
            cache_database_path: None,
            profile_registry,
            matched_profile,
            load_source: InitialDerivedSource::CanonicalFallback {
                reason: "no project root available for derived Turso cache".to_owned(),
            },
            extract_ms: phase2_started.elapsed().as_secs_f64() * 1000.0,
        });
        return Ok(());
    };

    let database_path = cache_database_path
        .as_deref()
        .expect("cache_database_path exists when project_root is Some");

    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        populate_phase2_lazy_inputs(&stage, Some(project_root), &work, &mut input);
        if work.is_cancelled() {
            return Ok(());
        }
        let index = extractor.extract_derived_index(&stage, &input)?;
        drop(stage);
        if work.is_cancelled() {
            return Ok(());
        }
        let _ = results.send(InitialSemanticEvent::DerivedReady {
            key: work.key,
            index: Arc::new(index),
            cache_database_path,
            profile_registry,
            matched_profile,
            load_source: InitialDerivedSource::CanonicalFallback {
                reason: "failed to construct tokio runtime for derived Turso cache".to_owned(),
            },
            extract_ms: phase2_started.elapsed().as_secs_f64() * 1000.0,
        });
        return Ok(());
    };

    // Check cancellation before probing Turso.
    if work.is_cancelled() {
        return Ok(());
    }
    let probe = runtime.block_on(probe_derived_index_cache(
        database_path,
        &expected_provenance,
    ));

    // Check cancellation before extraction.
    if work.is_cancelled() {
        return Ok(());
    }

    match probe {
        DerivedIndexProbeOutcome::Hit(index) => {
            drop(stage);
            if !work.is_cancelled() {
                let _ = results.send(InitialSemanticEvent::DerivedReady {
                    key: work.key,
                    index: Arc::new(index),
                    cache_database_path,
                    profile_registry,
                    matched_profile,
                    load_source: InitialDerivedSource::CachedTurso,
                    extract_ms: phase2_started.elapsed().as_secs_f64() * 1000.0,
                });
            }
        }
        DerivedIndexProbeOutcome::Miss(miss_guard) => {
            populate_phase2_lazy_inputs(&stage, Some(project_root), &work, &mut input);
            if work.is_cancelled() {
                drop(stage);
                drop(miss_guard);
                return Ok(());
            }
            let rebuilt = extractor.extract_derived_index(&stage, &input)?;
            // Release the worker's composed Stage immediately before Turso
            // persistence so Stage memory does not overlap database writes.
            drop(stage);
            ensure!(
                rebuilt.matches_provenance(&expected_provenance),
                "rebuilt derived semantic index provenance does not match expected provenance"
            );
            if work.is_cancelled() {
                drop(miss_guard);
                return Ok(());
            }

            // Share a single Arc between main-thread readiness and background
            // persistence rather than cloning the full DerivedSemanticIndex.
            let shared_rebuilt = Arc::new(rebuilt);
            let index_id = shared_rebuilt.index_id;
            if results
                .send(InitialSemanticEvent::DerivedReady {
                    key: work.key,
                    index: Arc::clone(&shared_rebuilt),
                    cache_database_path: cache_database_path.clone(),
                    profile_registry,
                    matched_profile,
                    load_source: InitialDerivedSource::RebuiltPendingPersist,
                    extract_ms: phase2_started.elapsed().as_secs_f64() * 1000.0,
                })
                .is_err()
            {
                drop(shared_rebuilt);
                drop(miss_guard);
                return Ok(());
            }

            if work.is_cancelled() {
                drop(shared_rebuilt);
                drop(miss_guard);
                return Ok(());
            }
            let persist_started = Instant::now();
            let persist_outcome = runtime.block_on(persist_rebuilt_derived_index_shared(
                database_path,
                miss_guard,
                &expected_provenance,
                &shared_rebuilt,
                Some(work.cancelled.as_ref()),
            ));
            // Release the worker's Arc handle BEFORE notifying the main thread
            // so deferred transform updates immediately regain unique ownership.
            drop(shared_rebuilt);

            let load_source = match persist_outcome {
                Ok(PersistDerivedOutcome::Persisted(source)) => source,
                Ok(PersistDerivedOutcome::Cancelled) => return Ok(()),
                Err(error) => {
                    if work.is_cancelled() {
                        return Ok(());
                    }
                    DerivedIndexLoadSource::CanonicalFallback {
                        reason: format!("background derived persistence failed: {error:#}"),
                    }
                }
            };
            if work.is_cancelled() {
                return Ok(());
            }
            let _ = results.send(InitialSemanticEvent::DerivedPersisted {
                key: work.key,
                index_id,
                load_source,
                persist_ms: persist_started.elapsed().as_secs_f64() * 1000.0,
            });
        }
        DerivedIndexProbeOutcome::Fallback { reason } => {
            populate_phase2_lazy_inputs(&stage, Some(project_root), &work, &mut input);
            if work.is_cancelled() {
                return Ok(());
            }
            let rebuilt = extractor.extract_derived_index(&stage, &input)?;
            drop(stage);
            if !work.is_cancelled() {
                let _ = results.send(InitialSemanticEvent::DerivedReady {
                    key: work.key,
                    index: Arc::new(rebuilt),
                    cache_database_path,
                    profile_registry,
                    matched_profile,
                    load_source: InitialDerivedSource::CanonicalFallback { reason },
                    extract_ms: phase2_started.elapsed().as_secs_f64() * 1000.0,
                });
            }
        }
    }

    Ok(())
}

fn populate_phase2_lazy_inputs(
    stage: &Stage,
    project_root: Option<&std::path::Path>,
    work: &InitialSemanticWork,
    input: &mut DerivedExtractionInput<'_>,
) {
    input.layer_source_scopes = resolve_project_layer_source_scopes(stage, project_root);
    input.scene_member_paths = derived::collect_scene_member_paths_for_stage(
        stage,
        work.scene_id,
        &work.fallback_member_ids,
    );
}
