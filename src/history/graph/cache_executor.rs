//! Panic-free Turso derived-cache executor usable from plain sync threads,
//! Tokio `spawn_blocking` workers, and nested `current_thread` runtimes.
//!
//! Neither `openusd::usd::Stage` nor `TursoSemanticStore` ever crosses a thread
//! boundary: USD extraction runs synchronously on the calling thread, while all
//! Turso async I/O runs inside either a local `current_thread` runtime (when
//! outside Tokio) or a dedicated session-scoped OS worker thread without an
//! inherited Tokio `EnterGuard`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;

use anyhow::{Result, bail, ensure};
use usd_diff::TypedDiffConfig;
use usd_model::{DerivedSemanticIndex, SemanticComparisonResult, SemanticIndexProvenance};

use crate::semantic::store::{
    DerivedIndexMissGuard, DerivedIndexProbeOutcome, get_or_compute_comparison_result,
    load_cached_comparison_by_key, persist_rebuilt_derived_index, probe_derived_index_cache,
};

enum ProbeStep {
    Hit(DerivedSemanticIndex),
    Miss,
    Fallback { reason: String },
}

enum CacheCommand {
    ProbeDerivedIndex {
        database_path: PathBuf,
        expected: SemanticIndexProvenance,
        reply: mpsc::SyncSender<ProbeStep>,
    },
    PersistDerivedIndex {
        database_path: PathBuf,
        expected: SemanticIndexProvenance,
        rebuilt: DerivedSemanticIndex,
        reply: mpsc::SyncSender<Result<DerivedSemanticIndex>>,
    },
    ClearPendingMiss,
    ComputeComparison {
        database_path: PathBuf,
        baseline: Arc<DerivedSemanticIndex>,
        target: Arc<DerivedSemanticIndex>,
        config: TypedDiffConfig,
        reply: mpsc::SyncSender<Result<SemanticComparisonResult>>,
    },
    LoadComparisonByKey {
        database_path: PathBuf,
        comparison_identity_key: String,
        reply: mpsc::SyncSender<Result<Option<SemanticComparisonResult>>>,
    },
}

/// Session-scoped async executor for rebuildable Turso semantic cache I/O.
pub(crate) struct TursoCacheExecutor {
    backend: ExecutorBackend,
}

enum ExecutorBackend {
    Direct {
        runtime: tokio::runtime::Runtime,
        pending_miss: Option<DerivedIndexMissGuard>,
    },
    Worker {
        tx: Option<mpsc::Sender<CacheCommand>>,
        handle: Option<thread::JoinHandle<()>>,
    },
}

impl TursoCacheExecutor {
    pub(crate) fn new() -> Option<Self> {
        if tokio::runtime::Handle::try_current().is_err() {
            return match build_current_thread_runtime() {
                Ok(runtime) => Some(Self {
                    backend: ExecutorBackend::Direct {
                        runtime,
                        pending_miss: None,
                    },
                }),
                Err(error) => {
                    log::warn!("[commit-graph] semantic cache runtime unavailable: {error}");
                    None
                }
            };
        }

        // Caller is inside a Tokio runtime context (such as Tauri's
        // `spawn_blocking` pool or an async worker). Spawn one private OS
        // thread without an inherited Tokio EnterGuard for the session.
        let (tx, rx) = mpsc::channel::<CacheCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
        let handle = match thread::Builder::new()
            .name("usdhub-turso-cache".to_owned())
            .spawn(move || run_cache_worker(rx, ready_tx))
        {
            Ok(handle) => handle,
            Err(error) => {
                log::warn!("[commit-graph] failed to spawn semantic cache worker thread: {error}");
                return None;
            }
        };

        if ready_rx.recv().unwrap_or(false) {
            Some(Self {
                backend: ExecutorBackend::Worker {
                    tx: Some(tx),
                    handle: Some(handle),
                },
            })
        } else {
            let _ = handle.join();
            None
        }
    }

    pub(super) fn get_or_extract_derived_index<F>(
        &mut self,
        database_path: &Path,
        expected: &SemanticIndexProvenance,
        extract_local: F,
    ) -> Result<DerivedSemanticIndex>
    where
        F: FnOnce() -> Result<DerivedSemanticIndex>,
    {
        match self.probe_derived_index(database_path, expected) {
            ProbeStep::Hit(index) => Ok(index),
            ProbeStep::Fallback { reason } => {
                log::warn!("[commit-graph] derived semantic index cache fallback: {reason}");
                let rebuilt = extract_local()?;
                ensure!(
                    rebuilt.matches_provenance(expected),
                    "rebuilt derived semantic index provenance does not match expected provenance"
                );
                Ok(rebuilt)
            }
            ProbeStep::Miss => {
                let rebuilt = match extract_local() {
                    Ok(index) => index,
                    Err(error) => {
                        self.clear_pending_miss();
                        return Err(error);
                    }
                };
                if !rebuilt.matches_provenance(expected) {
                    self.clear_pending_miss();
                    bail!(
                        "rebuilt derived semantic index provenance does not match expected provenance"
                    );
                }
                self.persist_derived_index(database_path, expected, rebuilt)
            }
        }
    }

    pub(super) fn compute_or_load_comparison(
        &mut self,
        database_path: &Path,
        baseline: &Arc<DerivedSemanticIndex>,
        target: &Arc<DerivedSemanticIndex>,
        config: &TypedDiffConfig,
    ) -> Result<SemanticComparisonResult> {
        match &mut self.backend {
            ExecutorBackend::Direct {
                runtime,
                pending_miss,
            } => {
                *pending_miss = None;
                runtime
                    .block_on(get_or_compute_comparison_result(
                        database_path,
                        baseline,
                        target,
                        config,
                    ))
                    .map(|outcome| outcome.result)
            }
            ExecutorBackend::Worker { tx, .. } => {
                let Some(sender) = tx.as_ref() else {
                    return usd_diff::compare_derived_indices(baseline, target, config)
                        .map_err(anyhow::Error::from);
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if sender
                    .send(CacheCommand::ComputeComparison {
                        database_path: database_path.to_path_buf(),
                        baseline: Arc::clone(baseline),
                        target: Arc::clone(target),
                        config: config.clone(),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return usd_diff::compare_derived_indices(baseline, target, config)
                        .map_err(anyhow::Error::from);
                }
                match reply_rx.recv() {
                    Ok(result) => result,
                    Err(_) => usd_diff::compare_derived_indices(baseline, target, config)
                        .map_err(anyhow::Error::from),
                }
            }
        }
    }

    pub(crate) fn load_cached_comparison_by_key(
        &mut self,
        database_path: &Path,
        comparison_identity_key: &str,
    ) -> Result<Option<SemanticComparisonResult>> {
        match &mut self.backend {
            ExecutorBackend::Direct {
                runtime,
                pending_miss,
            } => {
                *pending_miss = None;
                runtime.block_on(load_cached_comparison_by_key(
                    database_path,
                    comparison_identity_key,
                ))
            }
            ExecutorBackend::Worker { tx, .. } => {
                let Some(sender) = tx.as_ref() else {
                    bail!("semantic cache worker channel is closed");
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if sender
                    .send(CacheCommand::LoadComparisonByKey {
                        database_path: database_path.to_path_buf(),
                        comparison_identity_key: comparison_identity_key.to_owned(),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    bail!("semantic cache worker exited before comparison lookup");
                }
                match reply_rx.recv() {
                    Ok(result) => result,
                    Err(_) => bail!("semantic cache worker dropped comparison lookup reply"),
                }
            }
        }
    }

    fn probe_derived_index(
        &mut self,
        database_path: &Path,
        expected: &SemanticIndexProvenance,
    ) -> ProbeStep {
        match &mut self.backend {
            ExecutorBackend::Direct {
                runtime,
                pending_miss,
            } => {
                *pending_miss = None;
                match runtime.block_on(probe_derived_index_cache(database_path, expected)) {
                    DerivedIndexProbeOutcome::Hit(index) => ProbeStep::Hit(index),
                    DerivedIndexProbeOutcome::Miss(miss) => {
                        *pending_miss = Some(miss);
                        ProbeStep::Miss
                    }
                    DerivedIndexProbeOutcome::Fallback { reason } => ProbeStep::Fallback { reason },
                }
            }
            ExecutorBackend::Worker { tx, .. } => {
                let Some(sender) = tx.as_ref() else {
                    return ProbeStep::Fallback {
                        reason: "semantic cache worker channel is closed".to_owned(),
                    };
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if sender
                    .send(CacheCommand::ProbeDerivedIndex {
                        database_path: database_path.to_path_buf(),
                        expected: expected.clone(),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return ProbeStep::Fallback {
                        reason: "semantic cache worker exited before probe".to_owned(),
                    };
                }
                reply_rx.recv().unwrap_or_else(|_| ProbeStep::Fallback {
                    reason: "semantic cache worker dropped probe reply".to_owned(),
                })
            }
        }
    }

    fn persist_derived_index(
        &mut self,
        database_path: &Path,
        expected: &SemanticIndexProvenance,
        rebuilt: DerivedSemanticIndex,
    ) -> Result<DerivedSemanticIndex> {
        match &mut self.backend {
            ExecutorBackend::Direct {
                runtime,
                pending_miss,
            } => {
                let Some(miss) = pending_miss.take() else {
                    return Ok(rebuilt);
                };
                runtime
                    .block_on(persist_rebuilt_derived_index(
                        database_path,
                        miss,
                        expected,
                        rebuilt,
                    ))
                    .map(|outcome| outcome.index)
            }
            ExecutorBackend::Worker { tx, .. } => {
                let Some(sender) = tx.as_ref() else {
                    return Ok(rebuilt);
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                let fallback_index = rebuilt.clone();
                if sender
                    .send(CacheCommand::PersistDerivedIndex {
                        database_path: database_path.to_path_buf(),
                        expected: expected.clone(),
                        rebuilt,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Ok(fallback_index);
                }
                reply_rx.recv().unwrap_or(Ok(fallback_index))
            }
        }
    }

    fn clear_pending_miss(&mut self) {
        match &mut self.backend {
            ExecutorBackend::Direct { pending_miss, .. } => {
                *pending_miss = None;
            }
            ExecutorBackend::Worker { tx, .. } => {
                if let Some(sender) = tx.as_ref() {
                    let _ = sender.send(CacheCommand::ClearPendingMiss);
                }
            }
        }
    }
}

impl Drop for TursoCacheExecutor {
    fn drop(&mut self) {
        if let ExecutorBackend::Worker { tx, handle } = &mut self.backend {
            drop(tx.take());
            if let Some(join_handle) = handle.take() {
                let _ = join_handle.join();
            }
        }
    }
}

fn build_current_thread_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn run_cache_worker(rx: mpsc::Receiver<CacheCommand>, ready_tx: mpsc::SyncSender<bool>) {
    let Ok(runtime) = build_current_thread_runtime() else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    let mut pending_miss: Option<DerivedIndexMissGuard> = None;
    for command in rx {
        match command {
            CacheCommand::ProbeDerivedIndex {
                database_path,
                expected,
                reply,
            } => {
                pending_miss = None;
                let step = match runtime
                    .block_on(probe_derived_index_cache(&database_path, &expected))
                {
                    DerivedIndexProbeOutcome::Hit(index) => ProbeStep::Hit(index),
                    DerivedIndexProbeOutcome::Miss(miss) => {
                        pending_miss = Some(miss);
                        ProbeStep::Miss
                    }
                    DerivedIndexProbeOutcome::Fallback { reason } => ProbeStep::Fallback { reason },
                };
                let _ = reply.send(step);
            }
            CacheCommand::PersistDerivedIndex {
                database_path,
                expected,
                rebuilt,
                reply,
            } => {
                let result = if let Some(miss) = pending_miss.take() {
                    runtime
                        .block_on(persist_rebuilt_derived_index(
                            &database_path,
                            miss,
                            &expected,
                            rebuilt,
                        ))
                        .map(|outcome| outcome.index)
                } else {
                    Ok(rebuilt)
                };
                let _ = reply.send(result);
            }
            CacheCommand::ClearPendingMiss => {
                pending_miss = None;
            }
            CacheCommand::ComputeComparison {
                database_path,
                baseline,
                target,
                config,
                reply,
            } => {
                pending_miss = None;
                let result = runtime
                    .block_on(get_or_compute_comparison_result(
                        &database_path,
                        &baseline,
                        &target,
                        &config,
                    ))
                    .map(|outcome| outcome.result);
                let _ = reply.send(result);
            }
            CacheCommand::LoadComparisonByKey {
                database_path,
                comparison_identity_key,
                reply,
            } => {
                pending_miss = None;
                let result = runtime.block_on(load_cached_comparison_by_key(
                    &database_path,
                    &comparison_identity_key,
                ));
                let _ = reply.send(result);
            }
        }
    }
}
