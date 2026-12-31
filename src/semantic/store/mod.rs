//! Persistent BIM semantic snapshots, queries, Turso storage, and synchronization.

mod derived;
mod migration;
mod schema;
pub(crate) mod sync;
mod turso;

use std::future::Future;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use usd_git::GitRepository;
use usd_model::{
    DerivedSemanticIndex, EntityKey, EntitySnapshot, SemanticIndexProvenance, SemanticSnapshot,
    SnapshotId, SnapshotSource,
};
use usd_semantic::{SemanticConfig, SemanticExtractor};

pub(crate) use crate::semantic::query::{SemanticQuery, SemanticQueryResult};
pub(crate) use derived::{
    ComparisonLoadSource, DerivedIndexLoadSource, DerivedIndexMissGuard, DerivedIndexProbeOutcome,
    PersistDerivedOutcome, compute_portable_stage_source_proof_hash,
    compute_portable_stage_source_proof_hash_from_stage, get_or_compute_comparison_result,
    get_or_rebuild_derived_index, load_cached_comparison_by_key, match_stage_engineering_profile,
    normalize_sealed_path_key, persist_rebuilt_derived_index, persist_rebuilt_derived_index_shared,
    probe_derived_index_cache, purge_stale_profile_derived_entries_blocking,
    resolve_project_layer_source_scopes, resolve_project_prior_profile_hash,
};
pub(crate) use turso::{DerivedStoreOpenStatus, PutDerivedOutcome, TursoSemanticStore};

#[cfg(test)]
#[path = "../../../tests/unit/project/semantic_store/test_support.rs"]
pub(crate) mod test_support;

/// Relative path inside a Project root for the rebuildable derived semantic Turso database.
pub(crate) const SEMANTIC_CACHE_RELATIVE_PATH: &str = ".usdhub/cache/semantic-snapshots.db";

/// Storage contract for committed semantic snapshots and derived semantic indices.
#[allow(async_fn_in_trait)]
pub(crate) trait SemanticStore {
    async fn put_snapshot(&mut self, snapshot: &SemanticSnapshot) -> Result<()>;
    async fn get_snapshot(&self, id: &SnapshotId) -> Result<Option<SemanticSnapshot>>;
    async fn get_entity(
        &self,
        snapshot: &SnapshotId,
        key: &EntityKey,
    ) -> Result<Option<EntitySnapshot>>;
    async fn get_commit_snapshot(&self, git_oid: &str) -> Result<Option<SemanticSnapshot>>;
    async fn query(
        &self,
        snapshot: &SnapshotId,
        request: &SemanticQuery,
    ) -> Result<SemanticQueryResult>;
    async fn put_derived_index(
        &mut self,
        _index: &DerivedSemanticIndex,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<PutDerivedOutcome> {
        bail!("derived semantic index storage is not supported by this SemanticStore")
    }
    async fn get_derived_index(
        &self,
        _expected: &SemanticIndexProvenance,
    ) -> Result<Option<DerivedSemanticIndex>> {
        Ok(None)
    }
}

/// Load a cached commit snapshot, regenerating and persisting it on a miss.
pub(crate) async fn get_or_regenerate_commit_snapshot<F, Fut>(
    store: &mut impl SemanticStore,
    git_oid: &str,
    regenerate: F,
) -> Result<SemanticSnapshot>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<SemanticSnapshot>>,
{
    if let Some(snapshot) = store.get_commit_snapshot(git_oid).await? {
        return Ok(snapshot);
    }

    let snapshot = regenerate().await?;
    match &snapshot.source {
        SnapshotSource::GitCommit { oid } if oid == git_oid => {}
        SnapshotSource::GitCommit { oid } => {
            bail!("regenerated snapshot belongs to Git commit {oid}, expected {git_oid}")
        }
        SnapshotSource::Working { .. } => {
            bail!("regenerated snapshot is working state, expected committed snapshot")
        }
    }
    store.put_snapshot(&snapshot).await?;
    Ok(snapshot)
}

/// Materialize one Git revision and regenerate its complete semantic snapshot.
///
/// The caller supplies the relative path of the root USD stage because a Git
/// tree may contain more than one independent stage. Referenced layers remain
/// available below the materialized root.
pub(crate) fn regenerate_git_snapshot(
    repository_path: &Path,
    revision: &usd_git::RevisionId,
    destination: &Path,
    stage_relative_path: &Path,
    config: SemanticConfig,
) -> Result<SemanticSnapshot> {
    let repository = usd_git::Repository::open(repository_path).with_context(|| {
        format!(
            "opening USD Git repository at {}",
            repository_path.display()
        )
    })?;
    let materialized = repository
        .materialize_revision(revision, destination)
        .with_context(|| format!("materializing Git revision {revision}"))?;
    let stage_path = materialized.root.join(stage_relative_path);
    if !stage_path.is_file() {
        anyhow::bail!(
            "materialized USD stage does not exist: {}",
            stage_path.display()
        );
    }
    let project_root = repository.work_dir().unwrap_or(repository_path);
    let (stage, lookup_report) = crate::cache::layer_mirror::LayerMirrorStore::new(project_root)
        .open_materialized_stage(&materialized.root, &stage_path)
        .with_context(|| format!("opening materialized USD stage {}", stage_path.display()))?;
    if log::log_enabled!(log::Level::Debug) {
        log::debug!(
            "[semantic-snapshot] materialized stage opened revision={revision} matched_mirrors={} fallbacks={} barrier={}",
            lookup_report.matched_layers.len(),
            lookup_report.fallback_reasons.len(),
            lookup_report.invalidation_barrier_active,
        );
    }
    SemanticExtractor::new(config)
        .extract(
            &stage,
            SnapshotSource::GitCommit {
                oid: revision.to_string(),
            },
        )
        .with_context(|| format!("extracting semantic snapshot for Git revision {revision}"))
}

#[cfg(test)]
#[path = "../../../tests/unit/project/semantic_store/semantic_store_tests.rs"]
mod tests;
