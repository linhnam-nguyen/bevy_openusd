//! Read-side three-phase linearized binary mirror lookup and generation-bound
//! Scene sidecar classification, publication, and cleanup.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use openusd::ar::SharedBuffer;
use openusd::usd::Stage;
use usd_bevy::LiveStage;
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource,
    QualifiedBinaryBacking, SourceFingerprint, layer_mirror_key,
};
use usd_model::HashDigest;
use usd_project::SceneId;
use uuid::Uuid;

use super::policy::BinaryBackingProfile;
use super::records::eligible_relative_usda_path;
use super::{
    DEFAULT_LAYER_MIRROR_BUDGET, LayerMirrorBudget, LayerMirrorRecord, LayerMirrorStore,
    LookupPhaseObserver, MAX_LAYER_MIRROR_RECORD_BYTES, MAX_SCENE_BINARY_MIRRORS_BYTES,
    NoopLookupObserver, SceneBinaryMirrorsRecord, SceneBinaryMirrorsState,
};
use crate::cache::blobs::{
    BlobDigestMismatch, BlobSizeLimitExceeded, BlobStore, FilesystemBlobStore,
};
use crate::cache::contract::SceneCacheDescriptorV3;
use crate::cache::gc::safe_remove_cache_file;
use crate::cache::read_bounded_file;
use crate::cache::retention::CachePinGuard;
use crate::cache::scene::store::SceneCacheStore;
use crate::cache::sync::{
    cache_invalidation_barrier, qualified_cache_root, qualify_cache_directory, qualify_cache_file,
    with_cache_lock, write_bytes_atomic_durable,
};

/// Diagnostic outcome of a fast read-side binary mirror lookup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LayerMirrorLookupReport {
    pub(crate) matched_layers: BTreeSet<PathBuf>,
    pub(crate) fallback_reasons: BTreeMap<PathBuf, String>,
    pub(crate) invalidation_barrier_active: bool,
}

/// Result of looking up persisted binary mirrors for a sealed source closure.
///
/// The returned `lease` must stay alive until the admitted [`QualifiedBinaryBacking`]
/// is consumed or dropped so concurrent GC cannot sweep leased blobs.
#[derive(Debug)]
pub(crate) struct LayerMirrorLookupResult {
    pub(crate) backing: QualifiedBinaryBacking,
    pub(crate) lease: Option<CachePinGuard>,
    pub(crate) report: LayerMirrorLookupReport,
}

enum PreparedLookupEntry {
    Fallback {
        path: PathBuf,
        reason: &'static str,
    },
    Candidate {
        path: PathBuf,
        bytes: SharedBuffer,
        canonical_blake3: HashDigest,
        mirror_key: HashDigest,
    },
}

enum LookupPhaseOne {
    Empty,
    Pinned {
        candidates: Vec<(PathBuf, SharedBuffer, LayerMirrorRecord)>,
        pin: CachePinGuard,
    },
}

impl LayerMirrorStore {
    /// Publish a Scene's binary mirror manifest only if `published` is still
    /// the current descriptor on disk under the Project cache lock.
    pub(crate) fn publish_scene_mirrors_if_current(
        &self,
        published: &SceneCacheDescriptorV3,
        record: &SceneBinaryMirrorsRecord,
    ) -> Result<bool> {
        record.validate()?;
        ensure!(
            record.scene_id == published.scene_id,
            "scene binary mirror scene_id mismatch"
        );
        ensure!(
            record.generation == published.generation,
            "scene binary mirror generation mismatch"
        );
        ensure!(
            published.revision_identity == Some(record.revision_identity),
            "scene binary mirror revision_identity mismatch"
        );

        with_cache_lock(self.layout().root(), "publish", || {
            let current =
                SceneCacheStore::new(self.layout().root()).load_descriptor(published.scene_id)?;
            if current.as_ref() != Some(published) {
                return Ok(false);
            }
            let scene_dir = self.layout().scene_cache_dir(published.scene_id);
            qualify_cache_directory(&scene_dir, true)?;
            let final_path = self
                .layout()
                .scene_cache_binary_mirrors_path(published.scene_id);
            let temp_path = scene_dir.join(format!(".binary-mirrors.{}.tmp", Uuid::new_v4()));
            let bytes = serde_json::to_vec_pretty(record)
                .context("serialize scene binary mirrors record")?;
            write_bytes_atomic_durable(&temp_path, &final_path, &bytes)?;
            Ok(true)
        })
    }

    /// Classify a Scene's persisted binary mirror manifest relative to an
    /// expected descriptor generation and revision.
    ///
    /// Returns [`SceneBinaryMirrorsState::Obsolete`] only for a validated
    /// strictly older generation. Corrupt, aliased, future-generation, or
    /// conflicting same-generation sidecars return an error so callers fail
    /// conservatively.
    pub(super) fn classify_scene_binary_mirrors(
        &self,
        scene_id: SceneId,
        expected_generation: u64,
        expected_revision: Option<HashDigest>,
    ) -> Result<SceneBinaryMirrorsState> {
        let path = self.layout().scene_cache_binary_mirrors_path(scene_id);
        if !qualify_cache_file(&path, false)? {
            return Ok(SceneBinaryMirrorsState::Absent);
        }
        let bytes = read_bounded_file(&path, MAX_SCENE_BINARY_MIRRORS_BYTES)
            .with_context(|| format!("read scene binary mirrors {}", path.display()))?;
        let record: SceneBinaryMirrorsRecord = serde_json::from_slice(&bytes)
            .with_context(|| format!("decode scene binary mirrors {}", path.display()))?;
        record.validate()?;
        ensure!(
            record.scene_id == scene_id,
            "scene binary mirrors scene_id mismatch for {scene_id}"
        );
        if record.generation > expected_generation {
            bail!(
                "future scene binary mirrors generation {} for {scene_id} (expected {expected_generation})",
                record.generation
            );
        }
        if record.generation < expected_generation {
            return Ok(SceneBinaryMirrorsState::Obsolete);
        }
        ensure!(
            Some(record.revision_identity) == expected_revision,
            "conflicting same-generation scene binary mirrors revision for {scene_id}"
        );
        Ok(SceneBinaryMirrorsState::Current(record))
    }

    /// Remove a validated strictly obsolete `binary-mirrors.json` sidecar only
    /// if `published` is still the current descriptor on disk under the Project
    /// cache lock. Never removes absent, current, corrupt, future, or aliased
    /// files.
    pub(crate) fn clear_obsolete_scene_mirrors_if_current(
        &self,
        published: &SceneCacheDescriptorV3,
    ) -> Result<bool> {
        with_cache_lock(self.layout().root(), "publish", || {
            let current =
                SceneCacheStore::new(self.layout().root()).load_descriptor(published.scene_id)?;
            if current.as_ref() != Some(published) {
                return Ok(false);
            }
            match self.classify_scene_binary_mirrors(
                published.scene_id,
                published.generation,
                published.revision_identity,
            )? {
                SceneBinaryMirrorsState::Obsolete => {
                    let canonical_cache_root = qualified_cache_root(self.layout().root(), false)?
                        .context("missing qualified cache root")?;
                    let path = self
                        .layout()
                        .scene_cache_binary_mirrors_path(published.scene_id);
                    safe_remove_cache_file(&canonical_cache_root, &path)?;
                    Ok(true)
                }
                SceneBinaryMirrorsState::Absent | SceneBinaryMirrorsState::Current(_) => Ok(false),
            }
        })
    }

    /// Three-phase linearized read-side lookup that reserves matching mirrors
    /// under the Project cache lock, verifies authored equivalence outside the
    /// lock while holding a live [`CachePinGuard`], and rechecks the cache
    /// invalidation barrier under the lock before admitting any backing.
    pub(crate) fn lookup_binary_backing_for_source(
        &self,
        source_files: &HashMap<PathBuf, SharedBuffer>,
        source_proof: &SourceFingerprint,
    ) -> Result<LayerMirrorLookupResult> {
        self.lookup_binary_backing_for_source_in_root(
            self.layout().root(),
            source_files,
            source_proof,
        )
    }

    /// Three-phase linearized read-side lookup for an isolated source tree
    /// (such as a materialized historical Git commit) reusing persisted
    /// content-addressed mirrors from this Project's `.usdhub/cache/`.
    ///
    /// Canonicalizes `source_root` and restricts eligibility to `.usda` layers
    /// strictly inside `source_root`, rejecting path escapes, symlink escapes,
    /// package-relative paths, and `.git`/`.usdhub` entries.
    pub(super) fn lookup_binary_backing_for_source_in_root(
        &self,
        source_root: &Path,
        source_files: &HashMap<PathBuf, SharedBuffer>,
        source_proof: &SourceFingerprint,
    ) -> Result<LayerMirrorLookupResult> {
        self.lookup_binary_backing_for_source_with_budget_and_observer(
            source_root,
            source_files,
            source_proof,
            DEFAULT_LAYER_MIRROR_BUDGET,
            &NoopLookupObserver,
        )
    }

    /// Open an authoritative read-only stage for an isolated materialized tree
    /// (such as a historical Git revision), reusing verified binary mirrors
    /// from this Project's `.usdhub/cache/` when available and falling back
    /// cleanly to canonical `.usda` opening on any capture, lookup, or open
    /// failure.
    pub(crate) fn open_materialized_stage(
        &self,
        materialized_root: &Path,
        stage_path: &Path,
    ) -> Result<Stage> {
        let Some(profile) = self.qualification.active_profile() else {
            return LiveStage::open_authoritative(stage_path);
        };
        if !profile.allows_historical_materialized() {
            return LiveStage::open_authoritative(stage_path);
        }
        if !matches!(
            qualified_cache_root(self.layout().root(), false),
            Ok(Some(_))
        ) {
            return LiveStage::open_authoritative(stage_path);
        }
        let prepared_stage = PreparedDocumentSource::capture(stage_path)
            .map_err(|error| {
                log::debug!(
                    "[project-loading] materialized_prepared_source_capture_fallback target={} error={error:#}",
                    stage_path.display()
                );
            })
            .ok()
            .and_then(|source| {
                let mirror_lookup = source
                    .source_fingerprint()
                    .and_then(|fingerprint| {
                        self.lookup_binary_backing_for_source_in_root(
                            materialized_root,
                            source.source_files(),
                            &fingerprint,
                        )
                    })
                    .map_err(|error| {
                        log::debug!(
                            "[project-loading] materialized_layer_mirror_lookup_fallback target={} error={error:#}",
                            stage_path.display()
                        );
                    })
                    .ok();
                let open_result = match mirror_lookup {
                    Some(lookup) if !lookup.backing.is_empty() => {
                        let matched = lookup.report.matched_layers.len();
                        let fallbacks = lookup.report.fallback_reasons.len();
                        let _mirror_lease = lookup.lease;
                        let result = LiveStage::open_prepared_authoritative(
                            stage_path,
                            source,
                            Some(lookup.backing),
                        );
                        if result.is_ok() {
                            log::debug!(
                                "[project-loading] materialized_layer_mirror_backing_applied target={} matched={matched} fallbacks={fallbacks}",
                                stage_path.display()
                            );
                        }
                        result
                    }
                    Some(lookup) => {
                        if lookup.report.invalidation_barrier_active {
                            log::debug!(
                                "[project-loading] materialized_layer_mirror_skipped_invalidation_barrier target={}",
                                stage_path.display()
                            );
                        }
                        LiveStage::open_prepared_authoritative(stage_path, source, None)
                    }
                    None => LiveStage::open_prepared_authoritative(stage_path, source, None),
                };
                match open_result {
                    Ok(stage) => Some(stage),
                    Err(error) => {
                        log::debug!(
                            "[project-loading] materialized_prepared_stage_fallback target={} error={error:#}",
                            stage_path.display()
                        );
                        None
                    }
                }
            });
        match prepared_stage {
            Some(stage) => Ok(stage),
            None => LiveStage::open_authoritative(stage_path),
        }
    }

    pub(super) fn lookup_binary_backing_for_source_with_budget_and_observer<
        O: LookupPhaseObserver,
    >(
        &self,
        source_root: &Path,
        source_files: &HashMap<PathBuf, SharedBuffer>,
        source_proof: &SourceFingerprint,
        budget: LayerMirrorBudget,
        observer: &O,
    ) -> Result<LayerMirrorLookupResult> {
        let mut report = LayerMirrorLookupReport::default();
        let Some(profile) = self.qualification.active_profile() else {
            return Ok(LayerMirrorLookupResult {
                backing: QualifiedBinaryBacking::new(),
                lease: None,
                report,
            });
        };
        if qualified_cache_root(self.layout().root(), false)?.is_none() {
            return Ok(LayerMirrorLookupResult {
                backing: QualifiedBinaryBacking::new(),
                lease: None,
                report,
            });
        }
        let canonical_source_root = fs::canonicalize(source_root)
            .with_context(|| format!("canonicalize source root {}", source_root.display()))?;

        let mut eligible = BTreeMap::<String, (PathBuf, PathBuf, SharedBuffer)>::new();
        for (path, bytes) in source_files {
            if let Some((canonical_path, relative)) =
                eligible_relative_usda_path(&canonical_source_root, path)
            {
                eligible
                    .entry(relative)
                    .and_modify(|existing| {
                        if path < &existing.0 {
                            *existing = (path.clone(), canonical_path.clone(), bytes.clone());
                        }
                    })
                    .or_insert_with(|| (path.clone(), canonical_path, bytes.clone()));
            }
        }

        // Precompute source-size bounds, proof verification, BLAKE3 hashes, and
        // mirror keys strictly outside the Project cache lock.
        let prepared_entries = prepare_lookup_entries(
            eligible,
            source_proof.file_digests(),
            profile,
            budget.max_source_bytes,
        );

        // Phase 1: check barrier authoritatively first, then apply shared
        // deterministic budgets and acquire a live pin lease under the lock.
        let phase_one = with_cache_lock(self.layout().root(), "layer-mirror-lookup", || {
            if cache_invalidation_barrier(self.layout().root())? {
                report.invalidation_barrier_active = true;
                return Ok(LookupPhaseOne::Empty);
            }
            if qualified_cache_root(self.layout().root(), false)?.is_none() {
                return Ok(LookupPhaseOne::Empty);
            }

            let mut candidates = Vec::<(PathBuf, SharedBuffer, LayerMirrorRecord)>::new();
            let mut blob_ids = BTreeSet::new();
            let mut reserved_bytes = 0u64;

            for entry in prepared_entries {
                let (path, bytes, canonical_blake3, mirror_key) = match entry {
                    PreparedLookupEntry::Fallback { path, reason } => {
                        report.fallback_reasons.insert(path, reason.to_owned());
                        continue;
                    }
                    PreparedLookupEntry::Candidate {
                        path,
                        bytes,
                        canonical_blake3,
                        mirror_key,
                    } => (path, bytes, canonical_blake3, mirror_key),
                };

                let record_path = self.mirror_record_path(mirror_key);
                let exists = match qualify_cache_file(&record_path, false) {
                    Ok(exists) => exists,
                    Err(_) => {
                        report
                            .fallback_reasons
                            .insert(path, "corrupt_mirror_record".to_owned());
                        continue;
                    }
                };
                if !exists {
                    report
                        .fallback_reasons
                        .insert(path, "mirror_missing".to_owned());
                    continue;
                }
                let record = match read_bounded_file(&record_path, MAX_LAYER_MIRROR_RECORD_BYTES)
                    .and_then(|raw| {
                        let parsed: LayerMirrorRecord = serde_json::from_slice(&raw)?;
                        parsed.validate()?;
                        Ok(parsed)
                    }) {
                    Ok(record) => record,
                    Err(_) => {
                        report
                            .fallback_reasons
                            .insert(path, "corrupt_mirror_record".to_owned());
                        continue;
                    }
                };
                if record.recipe_id != BINARY_BACKING_RECIPE_ID
                    || record.context_id != LAYER_MIRROR_CONTEXT_ID
                {
                    report
                        .fallback_reasons
                        .insert(path, "incompatible_recipe".to_owned());
                    continue;
                }
                if record.mirror_key != mirror_key || record.canonical_blake3 != canonical_blake3 {
                    report
                        .fallback_reasons
                        .insert(path, "corrupt_mirror_record".to_owned());
                    continue;
                }
                if candidates.len() >= budget.max_layers {
                    report
                        .fallback_reasons
                        .insert(path, "layer_count_budget_exceeded".to_owned());
                    continue;
                }
                if record.byte_size > budget.max_artifact_bytes as u64
                    || reserved_bytes
                        .checked_add(record.byte_size)
                        .is_none_or(|total| total > budget.max_total_artifact_bytes)
                {
                    report
                        .fallback_reasons
                        .insert(path, "artifact_byte_budget_exceeded".to_owned());
                    continue;
                }

                reserved_bytes += record.byte_size;
                blob_ids.insert(record.blob_id.clone());
                candidates.push((path, bytes, record));
            }

            if candidates.is_empty() {
                return Ok(LookupPhaseOne::Empty);
            }

            let pin = CachePinGuard::acquire(
                self.layout().root(),
                Vec::new(),
                blob_ids.into_iter().collect(),
            )?;
            Ok(LookupPhaseOne::Pinned { candidates, pin })
        })?;

        let (candidates, pin) = match phase_one {
            LookupPhaseOne::Empty => {
                return Ok(LayerMirrorLookupResult {
                    backing: QualifiedBinaryBacking::new(),
                    lease: None,
                    report,
                });
            }
            LookupPhaseOne::Pinned { candidates, pin } => (candidates, pin),
        };

        observer.after_phase_one(self.layout().root());

        // Phase 2: read bounded blobs and prove authored equivalence strictly
        // outside the Project cache lock while the pin lease protects blobs.
        let shared_store = self.shared_object_store()?;
        let mut backing = QualifiedBinaryBacking::new();
        for (path, source_bytes, record) in candidates {
            let Some(blob_bytes) = read_verified_mirror_blob(&shared_store, &record)? else {
                report
                    .fallback_reasons
                    .insert(path, "corrupt_or_missing_blob".to_owned());
                continue;
            };
            match backing.qualify_candidate_layer(
                &path,
                source_bytes.as_ref(),
                SharedBuffer::new(blob_bytes),
            ) {
                Ok(()) => {
                    report.matched_layers.insert(path);
                }
                Err(_) => {
                    report
                        .fallback_reasons
                        .insert(path, "authored_equivalence_not_proven".to_owned());
                }
            }
        }

        // Phase 3: fence admission against any invalidation barrier committed
        // while verification ran outside the lock.
        let barrier_active = with_cache_lock(self.layout().root(), "layer-mirror-lookup", || {
            cache_invalidation_barrier(self.layout().root())
        })?;
        if barrier_active {
            drop(pin);
            report.matched_layers.clear();
            report.invalidation_barrier_active = true;
            return Ok(LayerMirrorLookupResult {
                backing: QualifiedBinaryBacking::new(),
                lease: None,
                report,
            });
        }

        let lease = if backing.is_empty() { None } else { Some(pin) };
        Ok(LayerMirrorLookupResult {
            backing,
            lease,
            report,
        })
    }
}

fn prepare_lookup_entries(
    eligible: BTreeMap<String, (PathBuf, PathBuf, SharedBuffer)>,
    proof_files: &BTreeMap<PathBuf, String>,
    profile: &BinaryBackingProfile,
    max_source_bytes: usize,
) -> Vec<PreparedLookupEntry> {
    let mut prepared = Vec::with_capacity(eligible.len());
    for (_relative, (path, canonical_path, bytes)) in eligible {
        if !profile.admits_layer_size(bytes.as_ref().len()) {
            prepared.push(PreparedLookupEntry::Fallback {
                path,
                reason: "layer_below_min_source_bytes",
            });
            continue;
        }
        if bytes.as_ref().len() > max_source_bytes {
            prepared.push(PreparedLookupEntry::Fallback {
                path,
                reason: "source_budget_exceeded",
            });
            continue;
        }
        let expected_hex = proof_files
            .get(&path)
            .or_else(|| proof_files.get(&canonical_path));
        let Some(expected_hex) = expected_hex else {
            prepared.push(PreparedLookupEntry::Fallback {
                path,
                reason: "source_proof_mismatch",
            });
            continue;
        };
        let canonical_blake3 = HashDigest::new(*blake3::hash(bytes.as_ref()).as_bytes());
        if !expected_hex.eq_ignore_ascii_case(&canonical_blake3.to_hex()) {
            prepared.push(PreparedLookupEntry::Fallback {
                path,
                reason: "source_proof_mismatch",
            });
            continue;
        }
        let mirror_key = HashDigest::new(layer_mirror_key(
            *canonical_blake3.as_bytes(),
            BINARY_BACKING_RECIPE_ID,
            LAYER_MIRROR_CONTEXT_ID,
        ));
        prepared.push(PreparedLookupEntry::Candidate {
            path,
            bytes,
            canonical_blake3,
            mirror_key,
        });
    }
    prepared
}

fn read_verified_mirror_blob(
    shared_store: &FilesystemBlobStore,
    record: &LayerMirrorRecord,
) -> Result<Option<Vec<u8>>> {
    let bytes = match shared_store.get_bounded(&record.blob_id, record.byte_size as usize) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if is_repairable_blob_error(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if bytes.len() as u64 != record.byte_size || !bytes.starts_with(openusd::usdc::MAGIC) {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn is_repairable_blob_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<BlobDigestMismatch>().is_some()
        || error.downcast_ref::<BlobSizeLimitExceeded>().is_some()
}
