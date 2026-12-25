//! Bounded worker boundary for Model preparation.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool, mpsc},
    time::{Duration, Instant},
};

use super::{
    cad::Cancellation,
    import::ModelImporterRegistry,
    prepared::{PreparationContext, PreparedImport},
};
use crate::project::exchange::progress::ProjectImportProgressStore;
use project_protocol::{
    LocalSelectionToken, ModelImporterCapabilities, ModelPreparationBinding, ProjectImportPhase,
    ProjectImportProgress, ProjectModelPreparationResult, ProjectWriteError, ProjectWriteErrorCode,
};

const PREPARATION_CAPACITY: usize = 4;
type PreparedKey = (String, u64);

struct PreparationJob {
    key: PreparedKey,
    source: PathBuf,
    binding: Option<ModelPreparationBinding>,
    context: Option<PreparationContext>,
    cancelled: Cancellation,
    reply: mpsc::Sender<ProjectModelPreparationResult>,
}

#[derive(Clone)]
pub(super) struct PublicationReceipt {
    pub binding: ModelPreparationBinding,
    pub context: PreparationContext,
    pub model_id: usd_project::ModelId,
    pub canonical_published: bool,
    pub cleanup_complete: bool,
    pub stage_handoff_submitted: bool,
    pub placement_id: Option<usd_project::SceneMemberId>,
    pub failure: Option<super::wrapper::TransactionFailure>,
}

struct PreparedState {
    receipts: HashMap<LocalSelectionToken, PublicationReceipt>,
    artifacts: HashMap<PreparedKey, PreparedImport>,
    pending: HashSet<PreparedKey>,
    order: VecDeque<PreparedKey>,
}

impl PreparedState {
    fn new() -> Self {
        Self {
            receipts: HashMap::new(),
            artifacts: HashMap::new(),
            pending: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn extract(&mut self, predicate: impl Fn(&PreparedImport) -> bool) -> Vec<PreparedImport> {
        let keys: Vec<_> = self
            .artifacts
            .iter()
            .filter(|(_, artifact)| predicate(artifact))
            .map(|(key, _)| key.clone())
            .collect();
        keys.iter().filter_map(|key| self.take(key)).collect()
    }

    fn prune(&mut self) -> Vec<PreparedImport> {
        self.extract(|artifact| !artifact.usable())
    }

    fn reserve(&mut self, key: &PreparedKey) -> bool {
        !self.artifacts.contains_key(key) && self.pending.insert(key.clone())
    }

    fn insert(&mut self, key: PreparedKey, prepared: PreparedImport) -> Vec<PreparedImport> {
        let mut removed = self.prune();
        self.order.push_back(key.clone());
        if let Some(previous) = self.artifacts.insert(key, prepared) {
            removed.push(previous);
        }
        while self.order.len() > PREPARATION_CAPACITY {
            if let Some(expired) = self.order.pop_front() {
                if let Some(artifact) = self.artifacts.remove(&expired) {
                    removed.push(artifact);
                }
            }
        }
        removed
    }

    fn take(&mut self, key: &PreparedKey) -> Option<PreparedImport> {
        self.order.retain(|existing| existing != key);
        self.artifacts.remove(key)
    }
}

/// One bounded worker. Prepared CAD leases are owned until publication,
/// explicit cancellation, eviction, or expiry.
#[derive(Clone)]
pub struct ProjectModelPreparationQueue {
    sender: mpsc::SyncSender<PreparationJob>,
    prepared: Arc<Mutex<PreparedState>>,
    progress: ProjectImportProgressStore,
}

impl Default for ProjectModelPreparationQueue {
    fn default() -> Self {
        Self::with_progress(ProjectImportProgressStore::default())
    }
}

impl ProjectModelPreparationQueue {
    pub fn with_progress(progress: ProjectImportProgressStore) -> Self {
        let (sender, receiver) = mpsc::sync_channel(PREPARATION_CAPACITY);
        let prepared = Arc::new(Mutex::new(PreparedState::new()));
        let worker_prepared = Arc::clone(&prepared);
        let worker_progress = progress.clone();
        std::thread::Builder::new()
            .name("usdhub-model-preparation".into())
            .spawn(move || worker_loop(receiver, worker_prepared, worker_progress))
            .expect("Model preparation worker must start");
        Self {
            sender,
            prepared,
            progress,
        }
    }

    pub fn set_managed_cad_config_path(&self, path: Option<PathBuf>) {
        super::cad::set_managed_config_path(path);
    }

    pub fn importer_capabilities(&self) -> ModelImporterCapabilities {
        ModelImporterRegistry::default().capabilities()
    }

    /// Existing USD-only path, including composed Scene-to-Model adoption.
    pub fn prepare(
        &self,
        operation_id: String,
        generation: u64,
        source: PathBuf,
    ) -> ProjectModelPreparationResult {
        self.submit(
            (operation_id, generation),
            source,
            None,
            None,
            Cancellation::fresh(),
        )
    }

    /// Only the local host can create a bound preparation. The cancellation
    /// flag comes from its source capability, so early revocation also stops a
    /// delayed request before it can start a converter.
    pub(crate) fn prepare_bound(
        &self,
        binding: ModelPreparationBinding,
        source: PathBuf,
        cancelled: Arc<AtomicBool>,
        deadline: Instant,
        context: PreparationContext,
    ) -> ProjectModelPreparationResult {
        let key = (binding.operation_id.clone(), binding.generation);
        self.submit(
            key,
            source,
            Some(binding),
            Some(context),
            Cancellation::new(cancelled, deadline),
        )
    }

    fn submit(
        &self,
        key: PreparedKey,
        source: PathBuf,
        binding: Option<ModelPreparationBinding>,
        context: Option<PreparationContext>,
        cancelled: Cancellation,
    ) -> ProjectModelPreparationResult {
        let (reply, receiver) = mpsc::channel();
        let removed = self
            .prepared
            .lock()
            .expect("Model preparation state is not poisoned")
            .prune();
        drop(removed);
        let mut state = self
            .prepared
            .lock()
            .expect("Model preparation state is not poisoned");
        if key.0.is_empty() || key.0.len() > 256 || !state.reserve(&key) {
            return failure(&key, ProjectWriteErrorCode::Busy);
        }
        if cancelled.stopped() {
            state.pending.remove(&key);
            return failure(&key, ProjectWriteErrorCode::CadCancelled);
        }
        self.progress
            .publish(progress(&key, ProjectImportPhase::Queued));
        let job = PreparationJob {
            key: key.clone(),
            source,
            binding,
            context,
            cancelled,
            reply,
        };
        if self.sender.try_send(job).is_err() {
            state.pending.remove(&key);
            self.progress
                .publish(progress(&key, ProjectImportPhase::Failed));
            return failure(&key, ProjectWriteErrorCode::Busy);
        }
        drop(state);
        match receiver.recv() {
            Ok(result) => result,
            Err(_) => {
                if let Ok(mut state) = self.prepared.lock() {
                    state.pending.remove(&key);
                }
                self.progress
                    .publish(progress(&key, ProjectImportPhase::Failed));
                failure(&key, ProjectWriteErrorCode::FilesystemFailure)
            }
        }
    }

    pub fn discard_source(&self, token: &LocalSelectionToken) {
        let removed = self.prepared.lock().ok().map(|mut state| {
            state.extract(|artifact| artifact.belongs_to(token) || !artifact.usable())
        });
        drop(removed);
    }

    /// Every outstanding receipt holds workspace write admission until its
    /// definitive outcome is acknowledged. Registry IDs alone do not prove
    /// independent repository storage. Poisoned state must fail closed.
    pub fn recovery_pending(&self) -> Result<bool, ProjectWriteError> {
        let state = self
            .prepared
            .lock()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            })?;
        Ok(!state.receipts.is_empty())
    }

    pub fn ensure_write_admission(&self) -> Result<(), ProjectWriteError> {
        if self.recovery_pending()? {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            });
        }
        Ok(())
    }

    pub fn publication_matches(&self, binding: &ModelPreparationBinding) -> bool {
        self.prepared.lock().ok().is_some_and(|state| {
            state
                .artifacts
                .get(&(binding.operation_id.clone(), binding.generation))
                .is_some_and(|prepared| prepared.matches_binding(binding))
        })
    }

    pub(crate) fn take_matching(
        &self,
        operation_id: &str,
        generation: u64,
        binding: Option<&ModelPreparationBinding>,
        original: &std::path::Path,
        context: Option<&PreparationContext>,
    ) -> Option<PreparedImport> {
        let key = (operation_id.to_owned(), generation);
        let mut state = self.prepared.lock().ok()?;
        if !state
            .artifacts
            .get(&key)?
            .matches(binding, original, context)
        {
            return None;
        }
        state.take(&key)
    }

    // Non-host callers use the original USD-only API; no bound artifact can
    // be consumed by that route. Existing fixture tests inspect the queue.
    pub(crate) fn take_prepared(
        &self,
        operation_id: &str,
        generation: u64,
    ) -> Option<PreparedImport> {
        let mut state = self.prepared.lock().ok()?;
        let key = (operation_id.to_owned(), generation);
        if !state.artifacts.get(&key)?.is_unbound() {
            return None;
        }
        state.take(&key)
    }

    pub(super) fn begin_publication(
        &self,
        binding: &ModelPreparationBinding,
        context: PreparationContext,
        model_id: usd_project::ModelId,
    ) -> Result<(), ProjectWriteError> {
        let mut state = self
            .prepared
            .lock()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            })?;
        if !state.receipts.is_empty() {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            });
        }
        state.receipts.insert(
            binding.source.clone(),
            PublicationReceipt {
                binding: binding.clone(),
                context,
                model_id,
                canonical_published: false,
                cleanup_complete: false,
                stage_handoff_submitted: false,
                placement_id: None,
                failure: None,
            },
        );
        Ok(())
    }

    pub(super) fn mark_published(
        &self,
        binding: &ModelPreparationBinding,
        placement_id: Option<usd_project::SceneMemberId>,
        cleanup_complete: bool,
        stage_handoff_submitted: bool,
    ) {
        if let Ok(mut state) = self.prepared.lock() {
            if let Some(receipt) = state
                .receipts
                .get_mut(&binding.source)
                .filter(|receipt| &receipt.binding == binding)
            {
                receipt.canonical_published = true;
                receipt.placement_id = placement_id;
                receipt.cleanup_complete = cleanup_complete;
                receipt.stage_handoff_submitted = stage_handoff_submitted;
            }
        }
    }

    pub(super) fn mark_stage_handoff_submitted(
        &self,
        binding: &ModelPreparationBinding,
        stage_handoff_submitted: bool,
    ) {
        if let Ok(mut state) = self.prepared.lock() {
            if let Some(receipt) = state
                .receipts
                .get_mut(&binding.source)
                .filter(|receipt| &receipt.binding == binding && receipt.canonical_published)
            {
                receipt.stage_handoff_submitted = stage_handoff_submitted;
            }
        }
    }

    pub(super) fn mark_failed(
        &self,
        binding: &ModelPreparationBinding,
        failure: super::wrapper::TransactionFailure,
    ) {
        if let Ok(mut state) = self.prepared.lock() {
            if let Some(receipt) = state
                .receipts
                .get_mut(&binding.source)
                .filter(|receipt| &receipt.binding == binding && !receipt.canonical_published)
            {
                receipt.failure = Some(failure);
            }
        }
    }

    pub(super) fn receipt(
        &self,
        binding: &ModelPreparationBinding,
    ) -> Result<Option<PublicationReceipt>, ProjectWriteError> {
        let state = self
            .prepared
            .lock()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            })?;
        match state.receipts.get(&binding.source) {
            Some(receipt) if &receipt.binding == binding => Ok(Some(receipt.clone())),
            Some(_) => Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            }),
            None => Ok(None),
        }
    }

    pub fn acknowledge_publication(
        &self,
        binding: &ModelPreparationBinding,
    ) -> Result<(), ProjectWriteError> {
        use super::wrapper::TransactionFailure;
        let mut state = self
            .prepared
            .lock()
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::Busy,
            })?;
        match state.receipts.get(&binding.source) {
            // Acknowledgement is idempotent after a lost reply. The UI only
            // calls this after receiving a definitive result, never to unlock an unknown attempt.
            None => Ok(()),
            Some(receipt)
                if &receipt.binding == binding
                    && ((receipt.canonical_published && receipt.cleanup_complete)
                        || matches!(
                            receipt.failure,
                            Some(
                                TransactionFailure::RejectedBeforeMutation
                                    | TransactionFailure::RolledBack
                            )
                        )) =>
            {
                state.receipts.remove(&binding.source);
                Ok(())
            }
            Some(_) => Err(ProjectWriteError::Invalid {
                code: ProjectWriteErrorCode::InvalidSelection,
            }),
        }
    }
}

fn progress(key: &PreparedKey, phase: ProjectImportPhase) -> ProjectImportProgress {
    ProjectImportProgress {
        operation_id: key.0.clone(),
        generation: key.1,
        phase,
    }
}

fn failure(key: &PreparedKey, code: ProjectWriteErrorCode) -> ProjectModelPreparationResult {
    ProjectModelPreparationResult {
        operation_id: key.0.clone(),
        generation: key.1,
        progress: progress(key, ProjectImportPhase::Failed),
        inspection: Err(ProjectWriteError::Failed { code }),
    }
}

fn worker_loop(
    receiver: mpsc::Receiver<PreparationJob>,
    prepared: Arc<Mutex<PreparedState>>,
    store: ProjectImportProgressStore,
) {
    let registry = ModelImporterRegistry::default();
    loop {
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(job) => prepare_job(&registry, job, &prepared, &store),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let removed = prepared.lock().ok().map(|mut state| state.prune());
                drop(removed);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn prepare_job(
    registry: &ModelImporterRegistry,
    job: PreparationJob,
    prepared: &Mutex<PreparedState>,
    store: &ProjectImportProgressStore,
) {
    let PreparationJob {
        key,
        source,
        binding,
        context,
        cancelled,
        reply,
    } = job;
    store.publish(progress(&key, ProjectImportPhase::Inspecting));
    let result = if cancelled.stopped() {
        Err(ProjectWriteError::Failed {
            code: ProjectWriteErrorCode::CadCancelled,
        })
    } else {
        registry.prepare_source(
            source,
            binding.is_some(),
            &cancelled,
            || store.publish(progress(&key, ProjectImportPhase::Preparing)),
            || store.publish(progress(&key, ProjectImportPhase::Validating)),
        )
    };
    let mut removed = Vec::new();
    let inspection = result.and_then(|mut artifact| {
        artifact.bind(binding, context, cancelled);
        if !artifact.usable() {
            return Err(ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::CadCancelled,
            });
        }
        let inspection = artifact.model.inspection.composition.clone();
        let mut state = prepared
            .lock()
            .expect("Model preparation state is not poisoned");
        removed = state.insert(key.clone(), artifact);
        Ok(inspection)
    });
    prepared
        .lock()
        .expect("Model preparation state is not poisoned")
        .pending
        .remove(&key);
    drop(removed);
    let phase = if inspection.is_ok() {
        ProjectImportPhase::Preparing
    } else {
        ProjectImportPhase::Failed
    };
    store.publish(progress(&key, phase));
    if reply
        .send(ProjectModelPreparationResult {
            operation_id: key.0.clone(),
            generation: key.1,
            progress: progress(&key, phase),
            inspection,
        })
        .is_err()
    {
        let removed = prepared.lock().ok().and_then(|mut state| state.take(&key));
        drop(removed);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/models/preparation_binding_tests.rs"]
mod binding_tests;

#[cfg(test)]
#[path = "../../../tests/unit/project/models/preparation_tests.rs"]
mod tests;
