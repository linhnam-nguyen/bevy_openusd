//! Bounded per-layer binary mirror warming, reservation, verification, and
//! compare-and-publish state machine.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::ar::SharedBuffer;
use usd_bevy::live::{
    BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, QualifiedBinaryBacking, layer_mirror_key,
};
use usd_model::{BlobId, HashDigest};
use usd_project::SceneId;
use uuid::Uuid;

use super::records::{eligible_relative_usda_path, entry_from_record};
use super::{
    DEFAULT_LAYER_MIRROR_BUDGET, LAYER_MIRROR_RECORD_SCHEMA_VERSION, LayerMirrorBudget,
    LayerMirrorRecord, LayerMirrorStore, MAX_LAYER_MIRROR_RECORD_BYTES, NoopWarmObserver,
    SCENE_BINARY_MIRRORS_SCHEMA_VERSION, SceneBinaryMirrorsRecord, WarmLayerObserver,
};
use crate::cache::blobs::{
    BlobDigestMismatch, BlobSizeLimitExceeded, BlobStore, BoundedBlobVerifyOutcome,
    FilesystemBlobStore,
};
use crate::cache::identity::CacheRevisionIdentity;
use crate::cache::read_bounded_file;
use crate::cache::retention::CachePinGuard;
use crate::cache::sync::{
    qualify_cache_directory, qualify_cache_file, unix_now_secs, with_cache_lock,
    write_bytes_atomic_durable,
};

const MAX_MIRROR_PUBLISH_RETRIES: usize = 4;

/// Summary metrics reported after warming per-layer binary mirrors.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LayerMirrorWarmStats {
    pub(crate) eligible_layers: usize,
    pub(crate) generated_layers: usize,
    pub(crate) reused_layers: usize,
    pub(crate) skipped_layers: usize,
    pub(crate) total_artifact_bytes: u64,
}

/// Output of warming binary mirrors for a sealed stage before publication.
///
/// Retains per-layer [`CachePinGuard`] leases continuously from reservation
/// until the caller finishes publishing or drops this value.
#[derive(Debug)]
pub(crate) struct PreparedSceneBinaryMirrors {
    pub(crate) record: SceneBinaryMirrorsRecord,
    pub(crate) blob_ids: Vec<BlobId>,
    pub(crate) stats: LayerMirrorWarmStats,
    _pins: Vec<CachePinGuard>,
}

impl PreparedSceneBinaryMirrors {
    pub(crate) fn pin_ids(&self) -> Vec<&str> {
        self._pins.iter().map(CachePinGuard::pin_id).collect()
    }
}

struct WarmLayerInput<'a> {
    path: &'a Path,
    source_bytes: &'a [u8],
    mirror_key: HashDigest,
    canonical_blake3: HashDigest,
}

struct EncodedMirrorCandidate<'a> {
    layer_path: &'a Path,
    mirror_key: HashDigest,
    canonical_blake3: HashDigest,
    usdc_bytes: &'a [u8],
    artifact_hex: &'a str,
    artifact_size: u64,
    verify_cap_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ObservedMappingState {
    Absent,
    InvalidMetadata {
        raw_digest: [u8; 32],
    },
    MissingOrCorruptPayload {
        raw_digest: [u8; 32],
    },
    DigestVerifiedInvalidPayload {
        raw_digest: [u8; 32],
        blob_id: BlobId,
        byte_size: u64,
    },
}

enum MirrorPayloadVerifyOutcome {
    Equivalent,
    MissingOrCorruptBlob,
    SizeLimitOrOperational,
    DigestVerifiedInvalid { blob_id: BlobId, byte_size: u64 },
}

enum InspectedMapping {
    Absent,
    InvalidMetadata {
        raw_digest: [u8; 32],
    },
    ValidMetadataMissingBlob {
        record: LayerMirrorRecord,
        raw_digest: [u8; 32],
    },
    ValidCandidate {
        record: LayerMirrorRecord,
        raw_digest: [u8; 32],
    },
    OverBudget,
    OperationalSkip,
}

enum StepAResult {
    Reserved {
        record: LayerMirrorRecord,
        pin: CachePinGuard,
        raw_digest: [u8; 32],
    },
    Absent,
    InvalidMetadata {
        raw_digest: [u8; 32],
    },
    ValidMetadataMissingBlob {
        raw_digest: [u8; 32],
    },
    OverBudget,
    OperationalSkip,
}

enum PublishAttempt {
    Generated {
        record: LayerMirrorRecord,
        pin: CachePinGuard,
    },
    VerifyWinner {
        record: LayerMirrorRecord,
        pin: CachePinGuard,
        raw_digest: [u8; 32],
    },
    Retry(ObservedMappingState),
    Skip,
}

enum PublishOutcome {
    Generated {
        record: LayerMirrorRecord,
        pin: CachePinGuard,
    },
    Reused {
        record: LayerMirrorRecord,
        pin: CachePinGuard,
    },
    Skipped,
}

impl LayerMirrorStore {
    /// Warm persistent binary mirrors for eligible owned `.usda` layers in a
    /// sealed `LiveStage`. Encoding and qualification run outside the Project
    /// cache lock and drop each temporary backing before proceeding to the next
    /// layer so peak memory remains bounded by a single layer.
    pub(crate) fn warm_mirrors_for_sealed_stage(
        &self,
        scene_id: SceneId,
        generation: u64,
        revision_identity: &CacheRevisionIdentity,
        live: &usd_bevy::LiveStage,
    ) -> Result<PreparedSceneBinaryMirrors> {
        self.warm_mirrors_for_sealed_stage_with_budget_and_observer(
            scene_id,
            generation,
            revision_identity,
            live,
            DEFAULT_LAYER_MIRROR_BUDGET,
            &NoopWarmObserver,
        )
    }

    pub(super) fn warm_mirrors_for_sealed_stage_with_budget_and_observer<O: WarmLayerObserver>(
        &self,
        scene_id: SceneId,
        generation: u64,
        revision_identity: &CacheRevisionIdentity,
        live: &usd_bevy::LiveStage,
        budget: LayerMirrorBudget,
        observer: &O,
    ) -> Result<PreparedSceneBinaryMirrors> {
        let Some(profile) = self.qualification.active_profile() else {
            return empty_prepared_mirrors(scene_id, generation, revision_identity);
        };
        if live.opened_source_proof().is_err() {
            return empty_prepared_mirrors(scene_id, generation, revision_identity);
        }
        let Some(source_files) = live.opened_source_files() else {
            return empty_prepared_mirrors(scene_id, generation, revision_identity);
        };
        let canonical_root = fs::canonicalize(self.layout().root()).with_context(|| {
            format!(
                "canonicalize Project root {}",
                self.layout().root().display()
            )
        })?;

        let mut eligible = BTreeMap::<String, (PathBuf, SharedBuffer)>::new();
        for (path, bytes) in source_files {
            if let Some((canonical_path, relative)) =
                eligible_relative_usda_path(&canonical_root, &path)
            {
                eligible.entry(relative).or_insert((canonical_path, bytes));
            }
        }

        let mut stats = LayerMirrorWarmStats {
            eligible_layers: eligible.len(),
            ..LayerMirrorWarmStats::default()
        };
        let mut layers = BTreeMap::new();
        let mut blob_ids = BTreeSet::new();
        let mut reserved_pins = Vec::new();
        let shared_store = self.shared_object_store()?;

        for (relative, (layer_path, bytes)) in eligible {
            if !profile.admits_layer_size(bytes.as_ref().len())
                || layers.len() >= budget.max_layers
                || bytes.as_ref().len() > budget.max_source_bytes
            {
                stats.skipped_layers += 1;
                continue;
            }
            let Some(remaining_total_bytes) = budget
                .max_total_artifact_bytes
                .checked_sub(stats.total_artifact_bytes)
            else {
                stats.skipped_layers += 1;
                continue;
            };
            let remaining_cap = usize::try_from(remaining_total_bytes).unwrap_or(usize::MAX);
            let warm_verify_cap = budget.max_artifact_bytes.min(remaining_cap);
            if warm_verify_cap == 0 {
                stats.skipped_layers += 1;
                continue;
            }
            let canonical_blake3 = HashDigest::new(*blake3::hash(bytes.as_ref()).as_bytes());
            let mirror_key = HashDigest::new(layer_mirror_key(
                *canonical_blake3.as_bytes(),
                BINARY_BACKING_RECIPE_ID,
                LAYER_MIRROR_CONTEXT_ID,
            ));

            // Step A: reserve any matching existing mirror under the lock before
            // reading and strictly qualifying its payload outside the lock.
            let step_a = with_cache_lock(self.layout().root(), "layer-mirror", || {
                self.reserve_existing_mirror(
                    mirror_key,
                    canonical_blake3,
                    stats.total_artifact_bytes,
                    budget,
                )
            })?;
            let observed = match step_a {
                StepAResult::Reserved {
                    record,
                    pin,
                    raw_digest,
                } => match verify_reserved_mirror(
                    &shared_store,
                    &layer_path,
                    bytes.as_ref(),
                    &record,
                    warm_verify_cap,
                ) {
                    MirrorPayloadVerifyOutcome::Equivalent => {
                        blob_ids.insert(record.blob_id.clone());
                        stats.reused_layers += 1;
                        stats.total_artifact_bytes += record.byte_size;
                        layers.insert(relative.clone(), entry_from_record(record));
                        reserved_pins.push(pin);
                        observer.after_layer_reserved(self.layout().root(), &relative);
                        continue;
                    }
                    MirrorPayloadVerifyOutcome::SizeLimitOrOperational => {
                        drop(pin);
                        stats.skipped_layers += 1;
                        continue;
                    }
                    MirrorPayloadVerifyOutcome::MissingOrCorruptBlob => {
                        // Release the lease on a missing or corrupt blob and
                        // fall through to restore or re-encode from canonical source.
                        drop(pin);
                        ObservedMappingState::MissingOrCorruptPayload { raw_digest }
                    }
                    MirrorPayloadVerifyOutcome::DigestVerifiedInvalid { blob_id, byte_size } => {
                        // Release the lease on a digest-verified non-equivalent
                        // payload and fall through to replace from canonical source.
                        drop(pin);
                        ObservedMappingState::DigestVerifiedInvalidPayload {
                            raw_digest,
                            blob_id,
                            byte_size,
                        }
                    }
                },
                StepAResult::Absent => ObservedMappingState::Absent,
                StepAResult::InvalidMetadata { raw_digest } => {
                    ObservedMappingState::InvalidMetadata { raw_digest }
                }
                StepAResult::ValidMetadataMissingBlob { raw_digest } => {
                    ObservedMappingState::MissingOrCorruptPayload { raw_digest }
                }
                StepAResult::OverBudget | StepAResult::OperationalSkip => {
                    stats.skipped_layers += 1;
                    continue;
                }
            };

            observer.after_step_a(self.layout().root(), &relative);

            // Step B: encode and qualify outside the lock, then compare-and-publish.
            let layer_input = WarmLayerInput {
                path: &layer_path,
                source_bytes: bytes.as_ref(),
                mirror_key,
                canonical_blake3,
            };
            let outcome = self.encode_and_publish_layer(
                &shared_store,
                layer_input,
                stats.total_artifact_bytes,
                warm_verify_cap,
                budget,
                observed,
            )?;

            match outcome {
                PublishOutcome::Generated { record, pin } => {
                    blob_ids.insert(record.blob_id.clone());
                    stats.generated_layers += 1;
                    stats.total_artifact_bytes += record.byte_size;
                    layers.insert(relative.clone(), entry_from_record(record));
                    reserved_pins.push(pin);
                    observer.after_layer_reserved(self.layout().root(), &relative);
                }
                PublishOutcome::Reused { record, pin } => {
                    blob_ids.insert(record.blob_id.clone());
                    stats.reused_layers += 1;
                    stats.total_artifact_bytes += record.byte_size;
                    layers.insert(relative.clone(), entry_from_record(record));
                    reserved_pins.push(pin);
                    observer.after_layer_reserved(self.layout().root(), &relative);
                }
                PublishOutcome::Skipped => {
                    stats.skipped_layers += 1;
                }
            }
        }

        let mut record = SceneBinaryMirrorsRecord {
            schema_version: SCENE_BINARY_MIRRORS_SCHEMA_VERSION,
            scene_id,
            generation,
            revision_identity: revision_identity.digest(),
            source_closure_digest: revision_identity.source_closure_digest,
            recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
            context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
            layers,
            created_at_unix_secs: unix_now_secs(),
            integrity: HashDigest::new([0; 32]),
        };
        record.integrity = record.compute_integrity()?;
        record.validate()?;

        Ok(PreparedSceneBinaryMirrors {
            record,
            blob_ids: blob_ids.into_iter().collect(),
            stats,
            _pins: reserved_pins,
        })
    }

    fn encode_and_publish_layer(
        &self,
        shared_store: &FilesystemBlobStore,
        layer_input: WarmLayerInput<'_>,
        current_total_bytes: u64,
        warm_verify_cap: usize,
        budget: LayerMirrorBudget,
        mut observed: ObservedMappingState,
    ) -> Result<PublishOutcome> {
        let backing = match QualifiedBinaryBacking::from_canonical_usda_layer_bounded(
            layer_input.path,
            layer_input.source_bytes,
            warm_verify_cap,
        ) {
            Ok(backing) => backing,
            Err(error) => {
                log::debug!(
                    "skipping binary mirror for {}: {error:#}",
                    layer_input.path.display()
                );
                return Ok(PublishOutcome::Skipped);
            }
        };
        let Some(layer) = backing.layer(layer_input.path) else {
            return Ok(PublishOutcome::Skipped);
        };
        let artifact_len = layer.byte_len();
        if artifact_len == 0 || artifact_len > warm_verify_cap {
            return Ok(PublishOutcome::Skipped);
        }
        let artifact_size = artifact_len as u64;
        let artifact_hex = HashDigest::new(layer.artifact_blake3()).to_hex();
        let usdc_bytes = layer.usdc_bytes();

        let candidate = EncodedMirrorCandidate {
            layer_path: layer_input.path,
            mirror_key: layer_input.mirror_key,
            canonical_blake3: layer_input.canonical_blake3,
            usdc_bytes,
            artifact_hex: &artifact_hex,
            artifact_size,
            verify_cap_bytes: warm_verify_cap,
        };

        let mut outcome = PublishOutcome::Skipped;
        for _attempt in 0..MAX_MIRROR_PUBLISH_RETRIES {
            let attempt_result = with_cache_lock(self.layout().root(), "layer-mirror", || {
                self.compare_and_publish_attempt_locked(
                    &candidate,
                    &observed,
                    current_total_bytes,
                    budget,
                )
            })?;

            match attempt_result {
                PublishAttempt::Generated { record, pin } => {
                    outcome = PublishOutcome::Generated { record, pin };
                    break;
                }
                PublishAttempt::VerifyWinner {
                    record,
                    pin,
                    raw_digest,
                } => match verify_reserved_mirror(
                    shared_store,
                    layer_input.path,
                    layer_input.source_bytes,
                    &record,
                    warm_verify_cap,
                ) {
                    MirrorPayloadVerifyOutcome::Equivalent => {
                        outcome = PublishOutcome::Reused { record, pin };
                        break;
                    }
                    MirrorPayloadVerifyOutcome::SizeLimitOrOperational => {
                        drop(pin);
                        outcome = PublishOutcome::Skipped;
                        break;
                    }
                    MirrorPayloadVerifyOutcome::MissingOrCorruptBlob => {
                        drop(pin);
                        observed = ObservedMappingState::MissingOrCorruptPayload { raw_digest };
                    }
                    MirrorPayloadVerifyOutcome::DigestVerifiedInvalid { blob_id, byte_size } => {
                        drop(pin);
                        observed = ObservedMappingState::DigestVerifiedInvalidPayload {
                            raw_digest,
                            blob_id,
                            byte_size,
                        };
                    }
                },
                PublishAttempt::Retry(next_state) => {
                    observed = next_state;
                }
                PublishAttempt::Skip => {
                    outcome = PublishOutcome::Skipped;
                    break;
                }
            }
        }
        // Release the encoded buffer before returning to the caller loop.
        drop(backing);
        Ok(outcome)
    }

    fn compare_and_publish_attempt_locked(
        &self,
        candidate: &EncodedMirrorCandidate<'_>,
        observed: &ObservedMappingState,
        current_total_bytes: u64,
        budget: LayerMirrorBudget,
    ) -> Result<PublishAttempt> {
        let current = self.inspect_existing_mirror_locked(
            candidate.mirror_key,
            candidate.canonical_blake3,
            current_total_bytes,
            budget,
        )?;
        match current {
            InspectedMapping::Absent => {
                if matches!(observed, ObservedMappingState::Absent) {
                    self.publish_new_mirror_locked(candidate)
                } else {
                    Ok(PublishAttempt::Retry(ObservedMappingState::Absent))
                }
            }
            InspectedMapping::InvalidMetadata { raw_digest } => {
                if matches!(
                    observed,
                    ObservedMappingState::InvalidMetadata { raw_digest: expected }
                        if *expected == raw_digest
                ) {
                    self.publish_new_mirror_locked(candidate)
                } else {
                    Ok(PublishAttempt::Retry(
                        ObservedMappingState::InvalidMetadata { raw_digest },
                    ))
                }
            }
            InspectedMapping::ValidMetadataMissingBlob { record, raw_digest } => {
                if record.blob_id.0 == candidate.artifact_hex
                    && record.byte_size == candidate.artifact_size
                {
                    self.restore_blob_and_verify_locked(record, raw_digest, candidate)
                } else if matches!(
                    observed,
                    ObservedMappingState::MissingOrCorruptPayload {
                        raw_digest: expected,
                    } if *expected == raw_digest
                ) {
                    self.publish_new_mirror_locked(candidate)
                } else {
                    Ok(PublishAttempt::Retry(
                        ObservedMappingState::MissingOrCorruptPayload { raw_digest },
                    ))
                }
            }
            InspectedMapping::ValidCandidate { record, raw_digest } => {
                let same_raw_digest = match observed {
                    ObservedMappingState::Absent => false,
                    ObservedMappingState::InvalidMetadata {
                        raw_digest: expected,
                    }
                    | ObservedMappingState::MissingOrCorruptPayload {
                        raw_digest: expected,
                    }
                    | ObservedMappingState::DigestVerifiedInvalidPayload {
                        raw_digest: expected,
                        ..
                    } => *expected == raw_digest,
                };
                if !same_raw_digest {
                    let pin = CachePinGuard::acquire(
                        self.layout().root(),
                        Vec::new(),
                        vec![record.blob_id.clone()],
                    )?;
                    return Ok(PublishAttempt::VerifyWinner {
                        record,
                        pin,
                        raw_digest,
                    });
                }

                let locked_shared_store = self.shared_object_store()?;
                match locked_shared_store
                    .verify_bounded(&record.blob_id, candidate.verify_cap_bytes)?
                {
                    BoundedBlobVerifyOutcome::Valid => {
                        if matches!(
                            observed,
                            ObservedMappingState::DigestVerifiedInvalidPayload {
                                raw_digest: expected,
                                blob_id,
                                byte_size,
                            } if *expected == raw_digest
                                && *blob_id == record.blob_id
                                && *byte_size == record.byte_size
                        ) {
                            self.publish_new_mirror_locked(candidate)
                        } else {
                            // The CAS payload was restored concurrently under the
                            // unchanged valid record; verify and reuse verbatim.
                            let pin = CachePinGuard::acquire(
                                self.layout().root(),
                                Vec::new(),
                                vec![record.blob_id.clone()],
                            )?;
                            Ok(PublishAttempt::VerifyWinner {
                                record,
                                pin,
                                raw_digest,
                            })
                        }
                    }
                    BoundedBlobVerifyOutcome::Missing
                    | BoundedBlobVerifyOutcome::DigestMismatch => {
                        if record.blob_id.0 == candidate.artifact_hex
                            && record.byte_size == candidate.artifact_size
                        {
                            self.restore_blob_and_verify_locked(record, raw_digest, candidate)
                        } else if matches!(
                            observed,
                            ObservedMappingState::MissingOrCorruptPayload {
                                raw_digest: expected,
                            } if *expected == raw_digest
                        ) {
                            self.publish_new_mirror_locked(candidate)
                        } else {
                            Ok(PublishAttempt::Retry(
                                ObservedMappingState::MissingOrCorruptPayload { raw_digest },
                            ))
                        }
                    }
                    BoundedBlobVerifyOutcome::SizeLimitExceeded { .. } => Ok(PublishAttempt::Skip),
                }
            }
            InspectedMapping::OverBudget | InspectedMapping::OperationalSkip => {
                Ok(PublishAttempt::Skip)
            }
        }
    }

    fn put_candidate_blob_locked(
        &self,
        candidate: &EncodedMirrorCandidate<'_>,
    ) -> Result<Option<BlobId>> {
        let locked_shared_store = self.shared_object_store()?;
        let Some(blob_id) =
            locked_shared_store.put_bounded(candidate.usdc_bytes, candidate.verify_cap_bytes)?
        else {
            return Ok(None);
        };
        ensure!(
            blob_id.0 == candidate.artifact_hex,
            "layer mirror shared blob digest mismatch: expected {}, got {}",
            candidate.artifact_hex,
            blob_id.0
        );
        Ok(Some(blob_id))
    }

    fn publish_new_mirror_locked(
        &self,
        candidate: &EncodedMirrorCandidate<'_>,
    ) -> Result<PublishAttempt> {
        let Some(blob_id) = self.put_candidate_blob_locked(candidate)? else {
            return Ok(PublishAttempt::Skip);
        };
        let mut record = LayerMirrorRecord {
            schema_version: LAYER_MIRROR_RECORD_SCHEMA_VERSION,
            mirror_key: candidate.mirror_key,
            canonical_blake3: candidate.canonical_blake3,
            recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
            context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
            blob_id,
            byte_size: candidate.artifact_size,
            created_at_unix_secs: unix_now_secs(),
            integrity: HashDigest::new([0; 32]),
        };
        record.integrity = record.compute_integrity()?;
        record.validate()?;

        let mirror_dir = self.layout().cache_layer_mirrors_dir();
        qualify_cache_directory(&mirror_dir, true)?;
        let final_path = self.mirror_record_path(candidate.mirror_key);
        let temp_path = mirror_dir.join(format!(".mirror.{}.tmp", Uuid::new_v4()));
        let record_bytes =
            serde_json::to_vec_pretty(&record).context("serialize layer mirror record")?;
        write_bytes_atomic_durable(&temp_path, &final_path, &record_bytes)?;

        match CachePinGuard::acquire(
            self.layout().root(),
            Vec::new(),
            vec![record.blob_id.clone()],
        ) {
            Ok(pin) => Ok(PublishAttempt::Generated { record, pin }),
            Err(error) => {
                log::warn!(
                    "skipping binary mirror reservation for {}: {error:#}",
                    candidate.layer_path.display()
                );
                Ok(PublishAttempt::Skip)
            }
        }
    }

    fn restore_blob_and_verify_locked(
        &self,
        record: LayerMirrorRecord,
        raw_digest: [u8; 32],
        candidate: &EncodedMirrorCandidate<'_>,
    ) -> Result<PublishAttempt> {
        if self.put_candidate_blob_locked(candidate)?.is_none() {
            return Ok(PublishAttempt::Skip);
        }
        let pin = CachePinGuard::acquire(
            self.layout().root(),
            Vec::new(),
            vec![record.blob_id.clone()],
        )?;
        Ok(PublishAttempt::VerifyWinner {
            record,
            pin,
            raw_digest,
        })
    }

    fn inspect_existing_mirror_locked(
        &self,
        mirror_key: HashDigest,
        canonical_blake3: HashDigest,
        current_total_bytes: u64,
        budget: LayerMirrorBudget,
    ) -> Result<InspectedMapping> {
        let record_path = self.mirror_record_path(mirror_key);
        if !qualify_cache_file(&record_path, false)? {
            return Ok(InspectedMapping::Absent);
        }
        let Ok(raw) = read_bounded_file(&record_path, MAX_LAYER_MIRROR_RECORD_BYTES) else {
            return Ok(InspectedMapping::OperationalSkip);
        };
        let raw_digest = *blake3::hash(&raw).as_bytes();
        let Ok(record) = serde_json::from_slice::<LayerMirrorRecord>(&raw)
            .map_err(anyhow::Error::from)
            .and_then(|parsed| {
                parsed.validate()?;
                Ok(parsed)
            })
        else {
            return Ok(InspectedMapping::InvalidMetadata { raw_digest });
        };
        if record.mirror_key != mirror_key
            || record.canonical_blake3 != canonical_blake3
            || record.recipe_id != BINARY_BACKING_RECIPE_ID
            || record.context_id != LAYER_MIRROR_CONTEXT_ID
        {
            return Ok(InspectedMapping::InvalidMetadata { raw_digest });
        }
        if record.byte_size > budget.max_artifact_bytes as u64
            || current_total_bytes
                .checked_add(record.byte_size)
                .is_none_or(|total| total > budget.max_total_artifact_bytes)
        {
            return Ok(InspectedMapping::OverBudget);
        }
        let blob_path = self.shared_object_store()?.object_path(&record.blob_id)?;
        if !qualify_cache_file(&blob_path, false)? {
            return Ok(InspectedMapping::ValidMetadataMissingBlob { record, raw_digest });
        }
        Ok(InspectedMapping::ValidCandidate { record, raw_digest })
    }

    fn reserve_existing_mirror(
        &self,
        mirror_key: HashDigest,
        canonical_blake3: HashDigest,
        current_total_bytes: u64,
        budget: LayerMirrorBudget,
    ) -> Result<StepAResult> {
        match self.inspect_existing_mirror_locked(
            mirror_key,
            canonical_blake3,
            current_total_bytes,
            budget,
        )? {
            InspectedMapping::Absent => Ok(StepAResult::Absent),
            InspectedMapping::InvalidMetadata { raw_digest } => {
                Ok(StepAResult::InvalidMetadata { raw_digest })
            }
            InspectedMapping::ValidMetadataMissingBlob { raw_digest, .. } => {
                Ok(StepAResult::ValidMetadataMissingBlob { raw_digest })
            }
            InspectedMapping::OverBudget => Ok(StepAResult::OverBudget),
            InspectedMapping::OperationalSkip => Ok(StepAResult::OperationalSkip),
            InspectedMapping::ValidCandidate { record, raw_digest } => {
                let pin = CachePinGuard::acquire(
                    self.layout().root(),
                    Vec::new(),
                    vec![record.blob_id.clone()],
                )?;
                Ok(StepAResult::Reserved {
                    record,
                    pin,
                    raw_digest,
                })
            }
        }
    }
}

fn verify_reserved_mirror(
    shared_store: &FilesystemBlobStore,
    layer_path: &Path,
    source_bytes: &[u8],
    record: &LayerMirrorRecord,
    verify_cap_bytes: usize,
) -> MirrorPayloadVerifyOutcome {
    let blob_bytes = match shared_store.get_bounded(&record.blob_id, verify_cap_bytes) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return MirrorPayloadVerifyOutcome::MissingOrCorruptBlob,
        Err(error) if error.downcast_ref::<BlobDigestMismatch>().is_some() => {
            return MirrorPayloadVerifyOutcome::MissingOrCorruptBlob;
        }
        Err(error) if error.downcast_ref::<BlobSizeLimitExceeded>().is_some() => {
            return MirrorPayloadVerifyOutcome::SizeLimitOrOperational;
        }
        Err(error) => {
            log::debug!(
                "skipping binary mirror verification for {}: {error:#}",
                layer_path.display()
            );
            return MirrorPayloadVerifyOutcome::SizeLimitOrOperational;
        }
    };
    if blob_bytes.len() as u64 != record.byte_size || !blob_bytes.starts_with(openusd::usdc::MAGIC)
    {
        return MirrorPayloadVerifyOutcome::DigestVerifiedInvalid {
            blob_id: record.blob_id.clone(),
            byte_size: record.byte_size,
        };
    }
    let mut candidate_backing = QualifiedBinaryBacking::new();
    let outcome = candidate_backing.qualify_candidate_layer(
        layer_path,
        source_bytes,
        SharedBuffer::new(blob_bytes),
    );
    drop(candidate_backing);
    if outcome.is_ok() {
        MirrorPayloadVerifyOutcome::Equivalent
    } else {
        MirrorPayloadVerifyOutcome::DigestVerifiedInvalid {
            blob_id: record.blob_id.clone(),
            byte_size: record.byte_size,
        }
    }
}

fn empty_prepared_mirrors(
    scene_id: SceneId,
    generation: u64,
    revision_identity: &CacheRevisionIdentity,
) -> Result<PreparedSceneBinaryMirrors> {
    let mut record = SceneBinaryMirrorsRecord {
        schema_version: SCENE_BINARY_MIRRORS_SCHEMA_VERSION,
        scene_id,
        generation,
        revision_identity: revision_identity.digest(),
        source_closure_digest: revision_identity.source_closure_digest,
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        layers: BTreeMap::new(),
        created_at_unix_secs: unix_now_secs(),
        integrity: HashDigest::new([0; 32]),
    };
    record.integrity = record.compute_integrity()?;
    record.validate()?;
    Ok(PreparedSceneBinaryMirrors {
        record,
        blob_ids: Vec::new(),
        stats: LayerMirrorWarmStats::default(),
        _pins: Vec::new(),
    })
}
