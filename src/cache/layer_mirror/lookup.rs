//! Read-side three-phase linearized binary mirror lookup and read-only
//! materialized stage opening.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use openusd::ar::SharedBuffer;
use openusd::usd::Stage;
use usd_bevy::LiveStage;
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource,
    QualifiedBinaryBacking, SourceFingerprint, layer_mirror_key,
};
use usd_model::HashDigest;

use super::policy::BinaryBackingProfile;
use super::records::eligible_relative_usda_path;
use super::{
    DEFAULT_LAYER_MIRROR_BUDGET, LayerMirrorBudget, LayerMirrorRecord, LayerMirrorStore,
    LookupPhaseObserver, MAX_LAYER_MIRROR_RECORD_BYTES, NoopLookupObserver,
};
use crate::cache::blobs::{
    BlobDigestMismatch, BlobSizeLimitExceeded, BlobStore, FilesystemBlobStore,
};
use crate::cache::read_bounded_file;
use crate::cache::retention::CachePinGuard;
use crate::cache::sync::{
    cache_invalidation_barrier, qualified_cache_root, qualify_cache_file, with_cache_lock,
};

/// Diagnostic outcome of a fast read-side binary mirror lookup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LayerMirrorLookupReport {
    pub(crate) matched_layers: BTreeSet<PathBuf>,
    pub(crate) fallback_reasons: BTreeMap<PathBuf, String>,
    pub(crate) invalidation_barrier_active: bool,
}

/// Result of looking up persisted binary mirrors for a sealed source closure.
#[derive(Debug)]
pub(crate) struct LayerMirrorLookupResult {
    pub(crate) backing: QualifiedBinaryBacking,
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
    /// Three-phase linearized read-side lookup that reserves matching mirrors
    /// under the Project cache lock, verifies authored equivalence outside the
    /// lock while holding a temporary [`CachePinGuard`], and rechecks the cache
    /// invalidation barrier under the lock before admitting owned backing.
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
    /// from this Project's `.usdhub/cache/` when available, reporting which
    /// layers were actually admitted, and falling back cleanly to canonical
    /// `.usda` opening on any capture, lookup, or open failure.
    pub(crate) fn open_materialized_stage(
        &self,
        materialized_root: &Path,
        stage_path: &Path,
    ) -> Result<(Stage, LayerMirrorLookupReport)> {
        let Some(profile) = self.qualification.active_profile() else {
            return Ok((
                LiveStage::open_authoritative(stage_path)?,
                LayerMirrorLookupReport::default(),
            ));
        };
        if !profile.allows_historical_materialized() {
            return Ok((
                LiveStage::open_authoritative(stage_path)?,
                LayerMirrorLookupReport::default(),
            ));
        }
        if !matches!(
            qualified_cache_root(self.layout().root(), false),
            Ok(Some(_))
        ) {
            return Ok((
                LiveStage::open_authoritative(stage_path)?,
                LayerMirrorLookupReport::default(),
            ));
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
                let (open_result, report) = match mirror_lookup {
                    Some(lookup) if !lookup.backing.is_empty() => {
                        let matched = lookup.report.matched_layers.len();
                        let fallbacks = lookup.report.fallback_reasons.len();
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
                        (result, lookup.report)
                    }
                    Some(mut lookup) => {
                        if lookup.report.invalidation_barrier_active {
                            log::debug!(
                                "[project-loading] materialized_layer_mirror_skipped_invalidation_barrier target={}",
                                stage_path.display()
                            );
                        }
                        lookup.report.matched_layers.clear();
                        (
                            LiveStage::open_prepared_authoritative(stage_path, source, None),
                            lookup.report,
                        )
                    }
                    None => (
                        LiveStage::open_prepared_authoritative(stage_path, source, None),
                        LayerMirrorLookupReport::default(),
                    ),
                };
                match open_result {
                    Ok(stage) => Some((stage, report)),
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
            Some(result) => Ok(result),
            None => Ok((
                LiveStage::open_authoritative(stage_path)?,
                LayerMirrorLookupReport::default(),
            )),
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
                report,
            });
        };
        if qualified_cache_root(self.layout().root(), false)?.is_none() {
            return Ok(LayerMirrorLookupResult {
                backing: QualifiedBinaryBacking::new(),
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
                    report,
                });
            }
            LookupPhaseOne::Pinned { candidates, pin } => (candidates, pin),
        };

        observer.after_phase_one(self.layout().root());

        // Phase 2: read bounded blobs into owned buffers and prove authored
        // equivalence strictly outside the Project cache lock while the pin
        // protects on-disk CAS blobs.
        let shared_store = self.shared_object_store()?;
        let mut backing = QualifiedBinaryBacking::new();
        for (path, source_bytes, record) in candidates {
            let blob_bytes = match read_verified_mirror_blob(&shared_store, &record) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    report
                        .fallback_reasons
                        .insert(path, "corrupt_or_missing_blob".to_owned());
                    continue;
                }
                Err(error) => {
                    log::debug!(
                        "skipping binary mirror read for {}: {error:#}",
                        path.display()
                    );
                    report
                        .fallback_reasons
                        .insert(path, "blob_read_error".to_owned());
                    continue;
                }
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

        // All admitted blobs are now owned in-memory `SharedBuffer`s; release
        // the temporary pin lease before Phase 3.
        drop(pin);

        // Phase 3: fence admission against any invalidation barrier committed
        // while verification ran outside the lock.
        let barrier_active = with_cache_lock(self.layout().root(), "layer-mirror-lookup", || {
            cache_invalidation_barrier(self.layout().root())
        })?;
        if barrier_active {
            report.matched_layers.clear();
            report.invalidation_barrier_active = true;
            return Ok(LayerMirrorLookupResult {
                backing: QualifiedBinaryBacking::new(),
                report,
            });
        }

        Ok(LayerMirrorLookupResult { backing, report })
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
