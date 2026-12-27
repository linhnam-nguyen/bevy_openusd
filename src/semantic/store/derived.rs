//! Derived semantic index caching, portable source-proof hashing, profile
//! matching, and per-model project layer scoping.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::sdf::{FieldKey, LayerHandle, Path as SdfPath};
use openusd::usd::{PrimPredicate, Stage};
use openusd::vt::Value;
use usd_diff::TypedDiffConfig;
use usd_model::{
    DerivedSemanticIndex, HashDigest, SemanticComparisonResult, SemanticIndexProvenance,
    SourceDocumentScope,
};
use usd_project::{ProjectManifestV1, ProjectRoot};
use usd_semantic::{
    ProfileRegistry, ProfileRegistryError, ValidatedEngineeringProfile, normalize_layer_logical_id,
    normalize_portable_relative_path,
};

use super::SemanticStore;
use super::turso::{DerivedStoreOpenStatus, TursoSemanticStore, is_transient_or_access_error};
use crate::project::catalog::manifest_store::ManifestStore;

const MODEL_ROOT_SPEC_PATH: &str = "/ModelRoot";
const MODEL_ID_METADATA: &str = "usdhub:modelId";
const IMPORTS_MODELS_PREFIXES: [&str; 2] = ["imports/models/", ".usdhub/imports/models/"];

/// Source used to produce a [`DerivedSemanticIndex`] during cache-backed loading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DerivedIndexLoadSource {
    CachedTurso,
    RebuiltIntoTurso,
    CanonicalFallback { reason: String },
}

/// Result of loading or canonically rebuilding a provenance-fenced derived semantic index.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DerivedIndexLoadOutcome {
    pub(crate) index: DerivedSemanticIndex,
    pub(crate) source: DerivedIndexLoadSource,
}

/// Source used to produce a [`SemanticComparisonResult`] during cache-backed loading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ComparisonLoadSource {
    CachedTurso,
    ComputedIntoTurso,
    CanonicalFallback { reason: String },
}

/// Result of loading or canonically computing a derived semantic comparison.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ComparisonLoadOutcome {
    pub(crate) result: SemanticComparisonResult,
    pub(crate) source: ComparisonLoadSource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DerivedRepairMode {
    None,
    PurgeCorruptDerivedRows,
    RebuildCorruptFile,
}

/// Active Turso store handle and repair action returned by
/// [`probe_derived_index_cache`] on a cache miss.
pub(crate) struct DerivedIndexMissGuard {
    store: TursoSemanticStore,
    repair_mode: DerivedRepairMode,
}

/// Outcome of probing the derived Turso cache before synchronous or async
/// canonical USD extraction.
pub(crate) enum DerivedIndexProbeOutcome {
    Hit(DerivedSemanticIndex),
    Miss(DerivedIndexMissGuard),
    Fallback { reason: String },
}

/// Probes the rebuildable Turso cache for `expected`, classifying cache hits,
/// misses (with any required surgical purge or file rebuild), and transient
/// fallback conditions without running USD extraction.
pub(crate) async fn probe_derived_index_cache(
    database_path: &Path,
    expected: &SemanticIndexProvenance,
) -> DerivedIndexProbeOutcome {
    let store = match TursoSemanticStore::open_or_rebuild(database_path).await {
        Ok((store, status)) => {
            if status == DerivedStoreOpenStatus::RebuiltAfterCorruption {
                log::warn!(
                    "[semantic-store] rebuilt corrupt derived Turso store at {}",
                    database_path.display()
                );
            }
            store
        }
        Err(error) => {
            return DerivedIndexProbeOutcome::Fallback {
                reason: format!(
                    "opening derived Turso store at {} failed: {error:#}",
                    database_path.display()
                ),
            };
        }
    };

    let repair_mode = match store.get_derived_index(expected).await {
        Ok(Some(index)) => return DerivedIndexProbeOutcome::Hit(index),
        Ok(None) => DerivedRepairMode::None,
        Err(read_error) if is_transient_or_access_error(&read_error) => {
            return DerivedIndexProbeOutcome::Fallback {
                reason: format!(
                    "reading derived Turso cache at {} failed with transient/access error: {read_error:#}",
                    database_path.display()
                ),
            };
        }
        Err(read_error) => match store.verify_integrity().await {
            Ok(()) => {
                log::warn!(
                    "[semantic-store] derived Turso cache entry failed integrity verification at {}: {read_error:#}; surgically purging matching derived rows while preserving snapshots",
                    database_path.display()
                );
                DerivedRepairMode::PurgeCorruptDerivedRows
            }
            Err(integrity_error) if is_transient_or_access_error(&integrity_error) => {
                return DerivedIndexProbeOutcome::Fallback {
                    reason: format!(
                        "verifying derived Turso store integrity at {} failed with transient/access error: {integrity_error:#}",
                        database_path.display()
                    ),
                };
            }
            Err(integrity_error) => {
                log::warn!(
                    "[semantic-store] derived Turso database file failed integrity verification at {} (read={read_error:#}; integrity={integrity_error:#}); rebuilding corrupt database file",
                    database_path.display()
                );
                DerivedRepairMode::RebuildCorruptFile
            }
        },
    };

    DerivedIndexProbeOutcome::Miss(DerivedIndexMissGuard { store, repair_mode })
}

/// Applies any pending corruption repair and persists a provenance-verified
/// rebuilt [`DerivedSemanticIndex`] into the Turso store, falling back cleanly
/// to the canonical index if persistence fails.
pub(crate) async fn persist_rebuilt_derived_index(
    database_path: &Path,
    miss: DerivedIndexMissGuard,
    expected: &SemanticIndexProvenance,
    rebuilt: DerivedSemanticIndex,
) -> Result<DerivedIndexLoadOutcome> {
    ensure!(
        rebuilt.matches_provenance(expected),
        "rebuilt derived semantic index provenance does not match expected provenance"
    );

    let DerivedIndexMissGuard {
        mut store,
        repair_mode,
    } = miss;

    match repair_mode {
        DerivedRepairMode::None => {}
        DerivedRepairMode::PurgeCorruptDerivedRows => {
            if let Err(purge_error) = store.purge_derived_indices_for_provenance(expected).await {
                let reason = format!(
                    "purging corrupt derived semantic index rows at {} failed: {purge_error:#}",
                    database_path.display()
                );
                return Ok(DerivedIndexLoadOutcome {
                    index: rebuilt,
                    source: DerivedIndexLoadSource::CanonicalFallback { reason },
                });
            }
        }
        DerivedRepairMode::RebuildCorruptFile => {
            drop(store);
            match TursoSemanticStore::rebuild_corrupt_database(database_path).await {
                Ok(rebuilt_store) => {
                    store = rebuilt_store;
                }
                Err(rebuild_error) => {
                    let reason = format!(
                        "rebuilding corrupt derived Turso store at {} failed: {rebuild_error:#}",
                        database_path.display()
                    );
                    return Ok(DerivedIndexLoadOutcome {
                        index: rebuilt,
                        source: DerivedIndexLoadSource::CanonicalFallback { reason },
                    });
                }
            }
        }
    }

    match store.put_derived_index(&rebuilt).await {
        Ok(()) => Ok(DerivedIndexLoadOutcome {
            index: rebuilt,
            source: DerivedIndexLoadSource::RebuiltIntoTurso,
        }),
        Err(first_write_error) => {
            let is_conflict = first_write_error
                .to_string()
                .contains("conflicting payload");
            if !is_conflict
                && !is_transient_or_access_error(&first_write_error)
                && let Err(integrity_error) = store.verify_integrity().await
                && !is_transient_or_access_error(&integrity_error)
            {
                drop(store);
                if let Ok(mut fresh_store) =
                    TursoSemanticStore::rebuild_corrupt_database(database_path).await
                    && fresh_store.put_derived_index(&rebuilt).await.is_ok()
                {
                    return Ok(DerivedIndexLoadOutcome {
                        index: rebuilt,
                        source: DerivedIndexLoadSource::RebuiltIntoTurso,
                    });
                }
            }
            let reason = format!(
                "persisting rebuilt derived semantic index at {} failed: {first_write_error:#}",
                database_path.display()
            );
            Ok(DerivedIndexLoadOutcome {
                index: rebuilt,
                source: DerivedIndexLoadSource::CanonicalFallback { reason },
            })
        }
    }
}

/// Loads a provenance-fenced [`DerivedSemanticIndex`] from the rebuildable Turso
/// cache or rebuilds it from canonical USD on miss, corruption, or unavailability.
///
/// Canonical USD never fails solely because the derived Turso cache is missing,
/// corrupted, or unavailable on disk. Provenance mismatches returned by `rebuild`
/// fail closed. When a derived index row is corrupted inside an otherwise healthy
/// database file, only matching derived rows are purged so historical `snapshots`
/// remain untouched.
pub(crate) async fn get_or_rebuild_derived_index<F, Fut>(
    database_path: &Path,
    expected: &SemanticIndexProvenance,
    rebuild: F,
) -> Result<DerivedIndexLoadOutcome>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<DerivedSemanticIndex>>,
{
    match probe_derived_index_cache(database_path, expected).await {
        DerivedIndexProbeOutcome::Hit(index) => Ok(DerivedIndexLoadOutcome {
            index,
            source: DerivedIndexLoadSource::CachedTurso,
        }),
        DerivedIndexProbeOutcome::Fallback { reason } => {
            let rebuilt = rebuild_and_verify_provenance(expected, rebuild).await?;
            Ok(DerivedIndexLoadOutcome {
                index: rebuilt,
                source: DerivedIndexLoadSource::CanonicalFallback { reason },
            })
        }
        DerivedIndexProbeOutcome::Miss(miss) => {
            let rebuilt = rebuild_and_verify_provenance(expected, rebuild).await?;
            persist_rebuilt_derived_index(database_path, miss, expected, rebuilt).await
        }
    }
}

async fn rebuild_and_verify_provenance<F, Fut>(
    expected: &SemanticIndexProvenance,
    rebuild: F,
) -> Result<DerivedSemanticIndex>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<DerivedSemanticIndex>>,
{
    let rebuilt = rebuild().await?;
    ensure!(
        rebuilt.matches_provenance(expected),
        "rebuilt derived semantic index provenance does not match expected provenance"
    );
    Ok(rebuilt)
}

/// Surgically purges stale derived semantic indices and comparisons belonging
/// to `profile_id` whose recorded profile hash differs from `active_profile_hash`,
/// leaving canonical snapshots, other profiles, and geometry caches untouched.
///
/// Returns `(deleted_derived_indices, deleted_derived_comparisons)` and succeeds
/// with `(0, 0)` without creating a file when `database_path` does not exist.
pub(super) async fn purge_stale_profile_derived_entries(
    database_path: &Path,
    profile_id: &str,
    active_profile_hash: HashDigest,
) -> Result<(usize, usize)> {
    if !database_path.is_file() {
        return Ok((0, 0));
    }
    let mut store = TursoSemanticStore::open(database_path).await?;
    store
        .purge_stale_profile_derived_entries(profile_id, active_profile_hash)
        .await
}

/// Synchronous wrapper around [`purge_stale_profile_derived_entries`] safe to
/// call from both synchronous services and threads inside an existing Tokio runtime.
pub(crate) fn purge_stale_profile_derived_entries_blocking(
    database_path: &Path,
    profile_id: &str,
    active_profile_hash: HashDigest,
) -> Result<(usize, usize)> {
    if !database_path.is_file() {
        return Ok((0, 0));
    }
    let run_purge = |db_path: &Path, id: &str, hash: HashDigest| -> Result<(usize, usize)> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("building current-thread runtime for stale profile cache purge")?;
        runtime.block_on(purge_stale_profile_derived_entries(db_path, id, hash))
    };

    if tokio::runtime::Handle::try_current().is_err() {
        return run_purge(database_path, profile_id, active_profile_hash);
    }

    let owned_path = database_path.to_path_buf();
    let owned_id = profile_id.to_owned();
    std::thread::spawn(move || run_purge(&owned_path, &owned_id, active_profile_hash))
        .join()
        .map_err(|_| anyhow::anyhow!("stale profile cache purge worker thread panicked"))?
}

/// Resolves the previously recorded engineering profile hash for `stage_root`
/// from its `project.json` manifest (if present) for reconciliation against
/// `active_profile`.
pub(crate) fn resolve_project_prior_profile_hash(
    stage_root: &Path,
    active_profile: Option<&ValidatedEngineeringProfile>,
) -> Option<HashDigest> {
    let active_profile = active_profile?;
    let manifest = ManifestStore::read_validated(stage_root).ok()?;
    resolve_manifest_prior_profile_hash(manifest.raw(), active_profile)
}

fn resolve_manifest_prior_profile_hash(
    manifest: &ProjectManifestV1,
    active_profile: &ValidatedEngineeringProfile,
) -> Option<HashDigest> {
    let active_id = active_profile.profile().profile_id.as_str();
    let active_hash = active_profile.profile_hash();

    if let ProjectRoot::Model(model_id) = manifest.root
        && let Some(model) = manifest.models.iter().find(|entry| entry.id == model_id)
        && let Some(prov) = model.engineering_profile.as_ref()
        && let Ok(digest) = HashDigest::from_hex(&prov.profile_hash)
    {
        return Some(digest);
    }

    let mut matching_same_id: Vec<HashDigest> = Vec::new();
    let mut all_distinct_hashes: BTreeSet<HashDigest> = BTreeSet::new();
    for model in &manifest.models {
        let Some(prov) = model.engineering_profile.as_ref() else {
            continue;
        };
        let Ok(digest) = HashDigest::from_hex(&prov.profile_hash) else {
            continue;
        };
        all_distinct_hashes.insert(digest);
        if prov.profile_id == active_id {
            matching_same_id.push(digest);
        }
    }

    if let Some(upgraded) = matching_same_id
        .iter()
        .copied()
        .find(|digest| *digest != active_hash)
    {
        return Some(upgraded);
    }
    if let Some(first) = matching_same_id.first().copied() {
        return Some(first);
    }
    if all_distinct_hashes.len() == 1 {
        return all_distinct_hashes.into_iter().next();
    }
    None
}

/// Loads a previously persisted [`SemanticComparisonResult`] from the derived
/// Turso cache using its canonical comparison identity key string.
///
/// Fails closed on any schema, recipe-version, or canonical-key mismatch and
/// returns `Ok(None)` without mutating disk when the cache file or entry does
/// not exist.
pub(crate) async fn load_cached_comparison_by_key(
    database_path: &Path,
    comparison_identity_key: &str,
) -> Result<Option<SemanticComparisonResult>> {
    if !database_path.is_file() {
        return Ok(None);
    }
    let store = TursoSemanticStore::open(database_path).await?;
    store
        .get_comparison_result_by_key(comparison_identity_key)
        .await
}

/// Loads a cached [`SemanticComparisonResult`] from the rebuildable Turso store
/// or computes it via [`usd_diff::compare_derived_indices`] on miss, corruption,
/// or unavailability.
///
/// Compatibility between `baseline` and `target` is validated first via
/// [`usd_diff::comparison_identity`] and fails closed before touching the cache
/// or falling back. When a comparison row is corrupted inside an otherwise
/// healthy database file, only that comparison row is surgically purged so
/// `snapshots` and `derived_indices` remain untouched.
pub(crate) async fn get_or_compute_comparison_result(
    database_path: &Path,
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
) -> Result<ComparisonLoadOutcome> {
    let expected_identity = usd_diff::comparison_identity(baseline, target, config)
        .context("validating derived comparison compatibility")?;

    let mut store = match TursoSemanticStore::open_or_rebuild(database_path).await {
        Ok((store, status)) => {
            if status == DerivedStoreOpenStatus::RebuiltAfterCorruption {
                log::warn!(
                    "[semantic-store] rebuilt corrupt derived Turso store at {}",
                    database_path.display()
                );
            }
            store
        }
        Err(error) => {
            let reason = format!(
                "opening derived Turso store at {} failed: {error:#}",
                database_path.display()
            );
            let computed = usd_diff::compare_derived_indices(baseline, target, config)
                .context("computing canonical derived comparison")?;
            return Ok(ComparisonLoadOutcome {
                result: computed,
                source: ComparisonLoadSource::CanonicalFallback { reason },
            });
        }
    };

    let repair_mode = match store.get_comparison_result(&expected_identity).await {
        Ok(Some(result)) => {
            return Ok(ComparisonLoadOutcome {
                result,
                source: ComparisonLoadSource::CachedTurso,
            });
        }
        Ok(None) => DerivedRepairMode::None,
        Err(read_error) if is_transient_or_access_error(&read_error) => {
            let reason = format!(
                "reading derived comparison cache at {} failed with transient/access error: {read_error:#}",
                database_path.display()
            );
            let computed = usd_diff::compare_derived_indices(baseline, target, config)
                .context("computing canonical derived comparison")?;
            return Ok(ComparisonLoadOutcome {
                result: computed,
                source: ComparisonLoadSource::CanonicalFallback { reason },
            });
        }
        Err(read_error) => match store.verify_integrity().await {
            Ok(()) => {
                log::warn!(
                    "[semantic-store] derived comparison cache entry failed integrity verification at {}: {read_error:#}; surgically purging matching comparison row while preserving snapshots and derived indices",
                    database_path.display()
                );
                DerivedRepairMode::PurgeCorruptDerivedRows
            }
            Err(integrity_error) if is_transient_or_access_error(&integrity_error) => {
                let reason = format!(
                    "verifying derived Turso store integrity at {} failed with transient/access error: {integrity_error:#}",
                    database_path.display()
                );
                let computed = usd_diff::compare_derived_indices(baseline, target, config)
                    .context("computing canonical derived comparison")?;
                return Ok(ComparisonLoadOutcome {
                    result: computed,
                    source: ComparisonLoadSource::CanonicalFallback { reason },
                });
            }
            Err(integrity_error) => {
                log::warn!(
                    "[semantic-store] derived Turso database file failed integrity verification at {} (read={read_error:#}; integrity={integrity_error:#}); rebuilding corrupt database file",
                    database_path.display()
                );
                DerivedRepairMode::RebuildCorruptFile
            }
        },
    };

    let computed = usd_diff::compare_derived_indices(baseline, target, config)
        .context("computing canonical derived comparison")?;
    ensure!(
        computed.matches_identity(&expected_identity),
        "computed derived comparison identity does not match expected identity"
    );

    match repair_mode {
        DerivedRepairMode::None => {}
        DerivedRepairMode::PurgeCorruptDerivedRows => {
            if let Err(purge_error) = store
                .purge_comparison_results_for_identity(&expected_identity)
                .await
            {
                let reason = format!(
                    "purging corrupt derived comparison rows at {} failed: {purge_error:#}",
                    database_path.display()
                );
                return Ok(ComparisonLoadOutcome {
                    result: computed,
                    source: ComparisonLoadSource::CanonicalFallback { reason },
                });
            }
        }
        DerivedRepairMode::RebuildCorruptFile => {
            drop(store);
            match TursoSemanticStore::rebuild_corrupt_database(database_path).await {
                Ok(rebuilt_store) => {
                    store = rebuilt_store;
                }
                Err(rebuild_error) => {
                    let reason = format!(
                        "rebuilding corrupt derived Turso store at {} failed: {rebuild_error:#}",
                        database_path.display()
                    );
                    return Ok(ComparisonLoadOutcome {
                        result: computed,
                        source: ComparisonLoadSource::CanonicalFallback { reason },
                    });
                }
            }
        }
    }

    match store.put_comparison_result(&computed).await {
        Ok(()) => Ok(ComparisonLoadOutcome {
            result: computed,
            source: ComparisonLoadSource::ComputedIntoTurso,
        }),
        Err(first_write_error) => {
            let is_conflict = first_write_error
                .to_string()
                .contains("conflicting payload");
            if !is_conflict
                && !is_transient_or_access_error(&first_write_error)
                && let Err(integrity_error) = store.verify_integrity().await
                && !is_transient_or_access_error(&integrity_error)
            {
                drop(store);
                if let Ok(mut fresh_store) =
                    TursoSemanticStore::rebuild_corrupt_database(database_path).await
                    && fresh_store.put_comparison_result(&computed).await.is_ok()
                {
                    return Ok(ComparisonLoadOutcome {
                        result: computed,
                        source: ComparisonLoadSource::ComputedIntoTurso,
                    });
                }
            }
            let reason = format!(
                "persisting computed derived comparison at {} failed: {first_write_error:#}",
                database_path.display()
            );
            Ok(ComparisonLoadOutcome {
                result: computed,
                source: ComparisonLoadSource::CanonicalFallback { reason },
            })
        }
    }
}

/// Resolves a unique matching engineering profile for `stage` from `registry`.
///
/// Forces reachable referenced, payload, and instance-proxy layers to load
/// before scanning all participating layers in one unified sorted loop.
/// Unmatched stages stay generic (`None`). Single-layer ambiguity, cross-layer
/// profile conflicts, and profiles without `capabilities.engineering_identity`
/// fail closed to `None`.
pub(crate) fn match_stage_engineering_profile<'a>(
    stage: &Stage,
    registry: &'a ProfileRegistry,
) -> Option<&'a ValidatedEngineeringProfile> {
    if let Err(error) = stage.traverse(PrimPredicate::DEFAULT.with_instance_proxies(true), |_| {}) {
        log::warn!(
            "[semantic-store] stage traverse failed during engineering profile matching: {error:#}"
        );
    }

    let mut layer_ids = stage.layer_identifiers();
    layer_ids.push(stage.root_layer().identifier().to_owned());
    layer_ids.sort();
    layer_ids.dedup();

    let mut unique_match: Option<&'a ValidatedEngineeringProfile> = None;
    for identifier in layer_ids {
        let Ok(Some(handle)) = stage.layer(&identifier) else {
            continue;
        };
        match match_layer_handle_profile(&handle, registry) {
            Err(error) => {
                log::warn!(
                    "[semantic-store] ambiguous engineering profile match on layer '{}': {error}; falling back to generic extraction",
                    handle.identifier()
                );
                return None;
            }
            Ok(Some(matched)) if matched.supports_engineering_identity() => match unique_match {
                None => unique_match = Some(matched),
                Some(existing) if existing.profile().profile_id == matched.profile().profile_id => {
                }
                Some(existing) => {
                    log::warn!(
                        "[semantic-store] multiple engineering profiles matched stage layers ('{}' and '{}'); falling back to generic extraction",
                        existing.profile().profile_id,
                        matched.profile().profile_id
                    );
                    return None;
                }
            },
            Ok(Some(matched)) => {
                log::debug!(
                    "[semantic-store] skipping engineering profile '{}' on layer '{}' because engineering_identity capability is disabled",
                    matched.profile().profile_id,
                    handle.identifier()
                );
            }
            Ok(None) => {}
        }
    }
    unique_match
}

fn match_layer_handle_profile<'a>(
    layer: &LayerHandle,
    registry: &'a ProfileRegistry,
) -> std::result::Result<Option<&'a ValidatedEngineeringProfile>, ProfileRegistryError> {
    let Some(creator) = read_layer_handle_creator(layer) else {
        return Ok(None);
    };
    let source_path = layer.resolved_path().unwrap_or_else(|| layer.identifier());
    let extension = Path::new(source_path)
        .extension()
        .and_then(|ext| ext.to_str());
    registry.match_layer_creator(Some(&creator), extension)
}

fn read_layer_handle_creator(layer: &LayerHandle) -> Option<String> {
    let guard = layer.try_borrow().ok()?;
    let value = guard
        .data()
        .try_field(&SdfPath::abs_root(), FieldKey::CustomLayerData.as_str())
        .ok()??;
    let Value::Dictionary(dict) = value.as_ref() else {
        return None;
    };
    match dict.get("creator") {
        Some(Value::String(creator)) => Some(creator.clone()),
        Some(Value::Token(creator)) => Some(creator.as_str().to_owned()),
        _ => None,
    }
}

/// Resolves per-layer [`SourceDocumentScope`] overrides (`model:<model_id>`)
/// for every Model wrapper layer and its owned import/dependency layers in
/// `stage`, keyed by deterministic logical layer IDs produced by
/// [`normalize_layer_logical_id`].
pub(crate) fn resolve_project_layer_source_scopes(
    stage: &Stage,
    logical_root_dir: Option<&Path>,
) -> BTreeMap<String, SourceDocumentScope> {
    if let Err(error) = stage.traverse(PrimPredicate::DEFAULT.with_instance_proxies(true), |_| {}) {
        log::warn!(
            "[semantic-store] stage traverse failed while resolving project layer source scopes: {error:#}"
        );
    }

    let root_layer = stage.root_layer();
    let mut handles_by_raw: BTreeMap<String, LayerHandle> = BTreeMap::new();
    let mut register = |handle: LayerHandle| {
        let raw = handle.identifier().to_owned();
        handles_by_raw.entry(raw).or_insert(handle);
    };
    register(root_layer.clone());

    for identifier in stage.layer_stack() {
        if let Ok(Some(handle)) = stage.layer(&identifier) {
            register(handle);
        }
    }
    for identifier in stage.layer_identifiers() {
        if let Ok(Some(handle)) = stage.layer(&identifier) {
            register(handle);
        }
    }

    let mut pending: Vec<LayerHandle> = handles_by_raw.values().cloned().collect();
    while let Some(layer) = pending.pop() {
        for dependency in read_layer_dependency_asset_paths(&layer) {
            let resolved = layer
                .absolute_path(&dependency)
                .unwrap_or_else(|_| dependency.clone());
            let found = stage
                .layer(&resolved)
                .ok()
                .flatten()
                .or_else(|| stage.layer(&dependency).ok().flatten());
            if let Some(handle) = found {
                let raw = handle.identifier().to_owned();
                if let std::collections::btree_map::Entry::Vacant(slot) = handles_by_raw.entry(raw)
                {
                    slot.insert(handle.clone());
                    pending.push(handle);
                }
            }
        }
    }

    let root_raw = root_layer.identifier().to_owned();
    let root_anchor_dir = root_layer_anchor_dir(&root_layer);

    let mut candidates: Vec<(String, String, LayerHandle)> = handles_by_raw
        .into_iter()
        .map(|(raw, handle)| {
            let base_id = normalize_layer_logical_id(
                &handle,
                raw == root_raw,
                logical_root_dir,
                root_anchor_dir.as_deref(),
            );
            (base_id, raw, handle)
        })
        .collect();
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    let mut used_ids: BTreeSet<String> = BTreeSet::new();
    let mut logical_id_by_raw: BTreeMap<String, String> = BTreeMap::new();
    let mut handle_by_raw: BTreeMap<String, LayerHandle> = BTreeMap::new();
    for (base_id, raw, handle) in candidates {
        let logical_id = disambiguate_logical_id(&base_id, &mut used_ids);
        logical_id_by_raw.insert(raw.clone(), logical_id);
        handle_by_raw.insert(raw, handle);
    }

    let mut model_id_by_raw: BTreeMap<String, String> = BTreeMap::new();
    let mut explicit_model_roots: Vec<(String, String)> = Vec::new();
    for (raw, handle) in &handle_by_raw {
        let logical_id = logical_id_by_raw
            .get(raw)
            .map(String::as_str)
            .unwrap_or_default();
        if let Some(model_id) =
            read_model_wrapper_id(handle).or_else(|| extract_model_id_from_logical_path(logical_id))
        {
            model_id_by_raw.insert(raw.clone(), model_id.clone());
            explicit_model_roots.push((raw.clone(), model_id));
        }
    }

    // Propagate each Model wrapper's model ID transitively through its owned
    // sublayers, references, and payloads without crossing into another Model.
    let mut queue: Vec<(String, String)> = explicit_model_roots;
    while let Some((raw, model_id)) = queue.pop() {
        let Some(handle) = handle_by_raw.get(&raw) else {
            continue;
        };
        for dependency in read_layer_dependency_asset_paths(handle) {
            let resolved = handle
                .absolute_path(&dependency)
                .unwrap_or_else(|_| dependency.clone());
            let found = stage
                .layer(&resolved)
                .ok()
                .flatten()
                .or_else(|| stage.layer(&dependency).ok().flatten());
            let Some(child_handle) = found else {
                continue;
            };
            let child_raw = child_handle.identifier().to_owned();
            if !model_id_by_raw.contains_key(&child_raw) {
                model_id_by_raw.insert(child_raw.clone(), model_id.clone());
                queue.push((child_raw, model_id.clone()));
            }
        }
    }

    let mut scopes = BTreeMap::new();
    for (raw, model_id) in model_id_by_raw {
        if let Some(logical_id) = logical_id_by_raw.get(&raw)
            && let Ok(scope) = SourceDocumentScope::try_new(format!("model:{model_id}"))
        {
            scopes.insert(logical_id.clone(), scope);
        }
    }
    scopes
}

fn root_layer_anchor_dir(root_layer: &LayerHandle) -> Option<PathBuf> {
    if root_layer.is_anonymous() {
        return None;
    }
    let raw = root_layer
        .resolved_path()
        .unwrap_or_else(|| root_layer.identifier());
    Path::new(raw)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn disambiguate_logical_id(base: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix: u32 = 2;
    loop {
        let candidate = format!("{base}#{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn read_model_wrapper_id(layer: &LayerHandle) -> Option<String> {
    let guard = layer.try_borrow().ok()?;
    let model_root = SdfPath::new(MODEL_ROOT_SPEC_PATH).ok()?;
    let value = guard
        .data()
        .try_field(&model_root, FieldKey::CustomData.as_str())
        .ok()??;
    let Value::Dictionary(dict) = value.as_ref() else {
        return None;
    };
    let raw = match dict.get(MODEL_ID_METADATA) {
        Some(Value::String(id)) => id.trim(),
        Some(Value::Token(id)) => id.as_str().trim(),
        _ => return None,
    };
    (!raw.is_empty() && !raw.chars().any(char::is_control)).then(|| raw.to_owned())
}

fn extract_model_id_from_logical_path(logical_id: &str) -> Option<String> {
    for prefix in IMPORTS_MODELS_PREFIXES {
        if let Some(rest) = logical_id.strip_prefix(prefix)
            && let Some((model_id, _)) = rest.split_once('/')
            && !model_id.is_empty()
            && !model_id.chars().any(char::is_control)
        {
            return Some(model_id.to_owned());
        }
    }
    None
}

fn read_layer_dependency_asset_paths(layer: &LayerHandle) -> Vec<String> {
    let Ok(guard) = layer.try_borrow() else {
        return Vec::new();
    };
    let data = guard.data();
    let mut assets = Vec::new();

    if let Ok(Some(value)) = data.try_field(&SdfPath::abs_root(), FieldKey::SubLayers.as_str()) {
        match value.as_ref() {
            Value::StringVec(items) => assets.extend(items.iter().cloned()),
            Value::StringListOp(op) => assets.extend(op.flatten()),
            Value::AssetPathVec(items) => {
                assets.extend(items.iter().map(|item| item.as_str().to_owned()))
            }
            _ => {}
        }
    }

    let mut spec_paths = data.spec_paths();
    spec_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    for path in spec_paths {
        if let Ok(Some(value)) = data.try_field(&path, FieldKey::References.as_str())
            && let Value::ReferenceListOp(op) = value.as_ref()
        {
            for reference in op.flatten() {
                if !reference.asset_path.is_empty() {
                    assets.push(reference.asset_path);
                }
            }
        }
        if let Ok(Some(value)) = data.try_field(&path, FieldKey::Payload.as_str()) {
            match value.as_ref() {
                Value::PayloadListOp(op) => {
                    for payload in op.flatten() {
                        if !payload.asset_path.is_empty() {
                            assets.push(payload.asset_path);
                        }
                    }
                }
                Value::Payload(payload) => {
                    if !payload.asset_path.is_empty() {
                        assets.push(payload.asset_path.clone());
                    }
                }
                _ => {}
            }
        }
    }

    assets
}

/// Computes a deterministic, checkout- and staging-independent BLAKE3 proof
/// hash over the complete transitive USD dependency closure of `stage_path`.
///
/// Unlike legacy localization fingerprints that hash absolute parent paths for
/// sibling directories outside `stage_path.parent()`, every closure entry is
/// keyed by [`normalize_portable_relative_path`] so identical multi-directory
/// Project trees hash identically across worktrees, commit staging tempdirs,
/// and independent checkouts.
pub(crate) fn compute_portable_stage_source_proof_hash(
    stage_path: &Path,
    logical_root_dir: Option<&Path>,
) -> Result<HashDigest> {
    let (root_asset, closure_entries) =
        crate::project::assets::closure::source_closure_files(stage_path).with_context(|| {
            format!("discovering portable closure for {}", stage_path.display())
        })?;
    let root_anchor = root_asset.parent();
    let mut normalized: Vec<(String, PathBuf)> = closure_entries
        .into_iter()
        .map(|(physical_path, _)| {
            let portable_key =
                normalize_portable_relative_path(&physical_path, logical_root_dir, root_anchor);
            (portable_key, physical_path)
        })
        .collect();
    normalized.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    normalized.dedup_by(|left, right| left.0 == right.0);

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"USDHub portable derived source closure v1\0");
    for (portable_key, physical_path) in normalized {
        let bytes = fs::read(&physical_path).with_context(|| {
            format!(
                "reading portable source closure file {}",
                physical_path.display()
            )
        })?;
        hasher.update(&(portable_key.len() as u64).to_le_bytes());
        hasher.update(portable_key.as_bytes());
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(HashDigest::new(*hasher.finalize().as_bytes()))
}
