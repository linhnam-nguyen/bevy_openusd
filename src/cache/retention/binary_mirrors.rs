//! Optional integrity-bound binary mirror root metadata attached additively to
//! immutable retained Scene revisions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use usd_model::{BlobId, HashDigest};
use usd_project::SceneId;
use uuid::Uuid;

use super::{ImmutableRevisionStore, RetainedRevisionRecord};
use crate::cache::blobs::{BlobFileEvidence, BoundedBlobVerifyOutcome, FilesystemBlobStore};
use crate::cache::layer_mirror::MAX_LAYER_MIRROR_ARTIFACT_BYTES;
use crate::cache::sync::{
    qualified_cache_root, qualify_cache_directory, qualify_cache_entry, qualify_cache_file,
    write_bytes_atomic_durable,
};
use crate::cache::{is_valid_lower_hex_64, read_bounded_file};

const REVISION_BINARY_MIRRORS_SCHEMA_VERSION: u16 = 1;
const REVISION_BINARY_MIRRORS_INTEGRITY_DOMAIN: &[u8] =
    b"nemeton.revision-binary-mirrors-integrity.v1\0";
const REVISION_BINARY_MIRRORS_FILE: &str = "binary-mirrors.json";
const REVISION_BINARY_MIRRORS_SUPPLEMENT_PREFIX: &str = "binary-mirrors-";
const MAX_REVISION_BINARY_MIRROR_SUPPLEMENTS: usize = 32;
const MAX_REVISION_BINARY_MIRRORS_RECORD_BYTES: u64 = 1024 * 1024;

/// Integrity-bound optional binary mirror root list attached to an immutable
/// retained Scene revision. Stored alongside `record.json` so optional mirror
/// payload absence never invalidates the verified base geometry revision while
/// GC still protects complete verified mirror root sets and aborts conservatively
/// on corrupt or aliased root metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RevisionBinaryMirrorsRecord {
    schema_version: u16,
    revision_key: String,
    scene_id: SceneId,
    blob_ids: Vec<BlobId>,
    integrity: HashDigest,
}

impl RevisionBinaryMirrorsRecord {
    fn compute_integrity(&self) -> Result<HashDigest> {
        let bytes = serde_json::to_vec(&(
            &self.schema_version,
            &self.revision_key,
            &self.scene_id,
            &self.blob_ids,
        ))
        .context("encode revision binary mirrors integrity fields")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(REVISION_BINARY_MIRRORS_INTEGRITY_DOMAIN);
        hasher.update(&bytes);
        Ok(HashDigest::new(*hasher.finalize().as_bytes()))
    }

    fn validate(&self, expected_revision_key: &str, expected_scene_id: SceneId) -> Result<()> {
        ensure!(
            self.schema_version == REVISION_BINARY_MIRRORS_SCHEMA_VERSION,
            "unsupported revision binary mirrors schema version {}",
            self.schema_version
        );
        ensure!(
            self.revision_key == expected_revision_key,
            "revision binary mirrors revision key mismatch"
        );
        ensure!(
            self.scene_id == expected_scene_id,
            "revision binary mirrors scene id mismatch"
        );
        for id in &self.blob_ids {
            ensure!(
                is_valid_lower_hex_64(&id.0),
                "revision binary mirrors blob id is invalid"
            );
        }
        ensure!(
            self.integrity == self.compute_integrity()?,
            "revision binary mirrors integrity mismatch"
        );
        Ok(())
    }
}

/// Outcome of attaching optional integrity-bound binary mirror root metadata
/// to an independently verified retained Scene revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OptionalMirrorRootAttachment {
    NotRequested,
    AlreadyRooted,
    Attached,
    Unavailable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PreverifiedMirrorBlob {
    Valid { evidence: Option<BlobFileEvidence> },
    Unavailable(String),
}

/// Candidate binary mirror blobs pre-verified outside `project.lock` using
/// bounded streaming hashing while `CachePinGuard` leases remain held.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PreverifiedBinaryMirrorBlobs {
    entries: BTreeMap<BlobId, PreverifiedMirrorBlob>,
}

impl ImmutableRevisionStore {
    fn revision_binary_mirrors_path(&self, revision_key: &str) -> PathBuf {
        self.revision_dir(revision_key)
            .join(REVISION_BINARY_MIRRORS_FILE)
    }

    /// Pre-verify candidate binary mirror blobs outside `project.lock` using
    /// bounded streaming BLAKE3 hashing and capture their filesystem evidence
    /// for O(1) metadata revalidation during locked revision publication.
    pub(crate) fn preverify_binary_mirror_blobs(
        &self,
        binary_mirror_blobs: &[BlobId],
    ) -> Result<PreverifiedBinaryMirrorBlobs> {
        if binary_mirror_blobs.is_empty() {
            return Ok(PreverifiedBinaryMirrorBlobs::default());
        }
        let shared_store = self.shared_object_store()?;
        let candidates: BTreeSet<BlobId> = binary_mirror_blobs.iter().cloned().collect();
        let mut entries = BTreeMap::new();
        for blob_id in candidates {
            let status = match shared_store
                .verify_bounded_with_evidence(&blob_id, MAX_LAYER_MIRROR_ARTIFACT_BYTES)
            {
                Ok((BoundedBlobVerifyOutcome::Valid, evidence)) => {
                    PreverifiedMirrorBlob::Valid { evidence }
                }
                Ok((BoundedBlobVerifyOutcome::Missing, _)) => PreverifiedMirrorBlob::Unavailable(
                    format!("optional binary mirror blob {} is missing", blob_id.0),
                ),
                Ok((BoundedBlobVerifyOutcome::DigestMismatch, _)) => {
                    PreverifiedMirrorBlob::Unavailable(format!(
                        "optional binary mirror blob {} digest mismatch",
                        blob_id.0
                    ))
                }
                Ok((BoundedBlobVerifyOutcome::SizeLimitExceeded { observed_bytes }, _)) => {
                    PreverifiedMirrorBlob::Unavailable(format!(
                        "optional binary mirror blob {} exceeds max artifact size ({observed_bytes} bytes)",
                        blob_id.0
                    ))
                }
                Err(error) => PreverifiedMirrorBlob::Unavailable(format!("{error:#}")),
            };
            entries.insert(blob_id, status);
        }
        Ok(PreverifiedBinaryMirrorBlobs { entries })
    }

    pub(super) fn attach_optional_binary_mirror_roots_locked(
        &self,
        base_record: &RetainedRevisionRecord,
        binary_mirror_blobs: &[BlobId],
        preverified: Option<&PreverifiedBinaryMirrorBlobs>,
    ) -> Result<OptionalMirrorRootAttachment> {
        if binary_mirror_blobs.is_empty() {
            return Ok(OptionalMirrorRootAttachment::NotRequested);
        }
        let candidates: Vec<BlobId> = binary_mirror_blobs
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let try_attach = || -> Result<OptionalMirrorRootAttachment> {
            // Existing corrupt, aliased, or unknown metadata returns Err here and
            // is intentionally left untouched so GC remains conservative.
            let (existing_roots, supplement_count) =
                self.load_revision_binary_mirror_roots_with_count(base_record)?;
            let existing_set: BTreeSet<BlobId> = existing_roots.into_iter().collect();
            let delta_roots: Vec<BlobId> = candidates
                .iter()
                .filter(|id| !existing_set.contains(*id))
                .cloned()
                .collect();
            if delta_roots.is_empty() {
                return Ok(OptionalMirrorRootAttachment::AlreadyRooted);
            }

            let shared_store = self.shared_object_store()?;
            for blob_id in &delta_roots {
                if let Some(unavailable) = verify_delta_mirror_blob_locked(
                    &shared_store,
                    &base_record.revision_key,
                    blob_id,
                    preverified.and_then(|map| map.entries.get(blob_id)),
                )? {
                    return Ok(unavailable);
                }
            }

            let revision_dir = self.revision_dir(&base_record.revision_key);
            ensure!(
                qualify_cache_directory(&revision_dir, false)?,
                "retained revision directory missing during optional mirror root attachment"
            );
            let primary_path = self.revision_binary_mirrors_path(&base_record.revision_key);
            if !qualify_cache_file(&primary_path, false)? {
                let mut record = RevisionBinaryMirrorsRecord {
                    schema_version: REVISION_BINARY_MIRRORS_SCHEMA_VERSION,
                    revision_key: base_record.revision_key.clone(),
                    scene_id: base_record.descriptor.scene_id,
                    blob_ids: candidates.clone(),
                    integrity: HashDigest::new([0; HashDigest::BYTE_LEN]),
                };
                record.integrity = record.compute_integrity()?;
                record.validate(&base_record.revision_key, base_record.descriptor.scene_id)?;
                let bytes = serde_json::to_vec_pretty(&record)
                    .context("encode revision binary mirrors record")?;
                let temp_path =
                    revision_dir.join(format!(".binary-mirrors.{}.tmp", Uuid::new_v4()));
                write_bytes_atomic_durable(&temp_path, &primary_path, &bytes)?;
            } else {
                ensure!(
                    supplement_count < MAX_REVISION_BINARY_MIRROR_SUPPLEMENTS,
                    "maximum revision binary mirror supplement count ({MAX_REVISION_BINARY_MIRROR_SUPPLEMENTS}) reached for {}",
                    base_record.revision_key
                );
                let mut record = RevisionBinaryMirrorsRecord {
                    schema_version: REVISION_BINARY_MIRRORS_SCHEMA_VERSION,
                    revision_key: base_record.revision_key.clone(),
                    scene_id: base_record.descriptor.scene_id,
                    blob_ids: delta_roots,
                    integrity: HashDigest::new([0; HashDigest::BYTE_LEN]),
                };
                record.integrity = record.compute_integrity()?;
                record.validate(&base_record.revision_key, base_record.descriptor.scene_id)?;
                let supplement_path = revision_dir.join(format!(
                    "{REVISION_BINARY_MIRRORS_SUPPLEMENT_PREFIX}{}.json",
                    record.integrity.to_hex()
                ));
                if !qualify_cache_file(&supplement_path, false)? {
                    let bytes = serde_json::to_vec_pretty(&record)
                        .context("encode revision binary mirrors supplement")?;
                    let temp_path =
                        revision_dir.join(format!(".binary-mirrors.{}.tmp", Uuid::new_v4()));
                    write_bytes_atomic_durable(&temp_path, &supplement_path, &bytes)?;
                }
            }

            let verified_roots: BTreeSet<BlobId> = self
                .load_revision_binary_mirror_roots(base_record)?
                .into_iter()
                .collect();
            for blob_id in &candidates {
                ensure!(
                    verified_roots.contains(blob_id),
                    "optional binary mirror root {} missing after attachment verification",
                    blob_id.0
                );
            }
            Ok(OptionalMirrorRootAttachment::Attached)
        };
        match try_attach() {
            Ok(status) => Ok(status),
            Err(error) => {
                ensure!(
                    self.load_verified_revision_by_key(
                        &base_record.revision_key,
                        Some(&base_record.identity),
                    )?
                    .is_some(),
                    "required retained base became unreadable after optional mirror attachment failure: {error:#}"
                );
                log::warn!(
                    "[project-cache] optional retained binary mirror root attachment skipped for {}: {error:#}",
                    base_record.revision_key
                );
                Ok(OptionalMirrorRootAttachment::Unavailable(format!(
                    "{error:#}"
                )))
            }
        }
    }

    /// Load and validate all optional `binary-mirrors.json` and additive
    /// `binary-mirrors-<hex>.json` root records attached to a verified retained
    /// revision without requiring the referenced mirror `.blob` payloads to
    /// exist on disk.
    ///
    /// Returns `Ok(Vec::new())` when no sidecar is present (base-only or legacy
    /// revision). Returns `Err` if any entry is a symlink/alias, non-regular
    /// file, unexpected `binary-mirrors*` filename, unreadable, oversized,
    /// malformed JSON, exceeds the supplement limit, or fails integrity, stem,
    /// or binding validation.
    pub(crate) fn load_revision_binary_mirror_roots(
        &self,
        revision: &RetainedRevisionRecord,
    ) -> Result<Vec<BlobId>> {
        self.load_revision_binary_mirror_roots_with_count(revision)
            .map(|(roots, _)| roots)
    }

    fn load_revision_binary_mirror_roots_with_count(
        &self,
        revision: &RetainedRevisionRecord,
    ) -> Result<(Vec<BlobId>, usize)> {
        ensure!(
            is_valid_lower_hex_64(&revision.revision_key),
            "invalid immutable revision key"
        );
        let revision_dir = self.revision_dir(&revision.revision_key);
        let Some(cache_root) = qualified_cache_root(self.layout().root(), false)? else {
            return Ok((Vec::new(), 0));
        };
        match fs::symlink_metadata(&revision_dir) {
            Ok(_) => ensure!(
                qualify_cache_entry(&cache_root, &revision_dir)?.is_dir(),
                "invalid retained revision directory"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), 0));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "inspect retained revision directory {}",
                        revision_dir.display()
                    )
                });
            }
        }
        let entries = fs::read_dir(&revision_dir).with_context(|| {
            format!(
                "read retained revision directory {}",
                revision_dir.display()
            )
        })?;
        let mut roots = BTreeSet::new();
        let mut supplement_count = 0usize;
        for entry in entries {
            let path = entry?.path();
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .with_context(|| {
                    format!(
                        "non-UTF8 entry inside retained revision directory {}",
                        revision_dir.display()
                    )
                })?;
            if matches!(file_name, "record.json" | "index.bin" | "spatial.bin")
                || is_revision_temp_file_name(file_name)
            {
                continue;
            }
            if file_name == REVISION_BINARY_MIRRORS_FILE {
                let metadata = qualify_cache_entry(&cache_root, &path)?;
                ensure!(
                    metadata.is_file(),
                    "revision binary mirrors record {} is not a regular file",
                    path.display()
                );
                let record = read_and_validate_binary_mirrors_record(&path, revision)?;
                roots.extend(record.blob_ids);
                continue;
            }
            if let Some(stem) = file_name
                .strip_prefix(REVISION_BINARY_MIRRORS_SUPPLEMENT_PREFIX)
                .and_then(|rest| rest.strip_suffix(".json"))
            {
                ensure!(
                    is_valid_lower_hex_64(stem),
                    "invalid revision binary mirrors supplement filename {}",
                    path.display()
                );
                supplement_count = supplement_count.saturating_add(1);
                ensure!(
                    supplement_count <= MAX_REVISION_BINARY_MIRROR_SUPPLEMENTS,
                    "retained revision {} exceeds maximum binary mirror supplement count ({MAX_REVISION_BINARY_MIRROR_SUPPLEMENTS})",
                    revision.revision_key
                );
                let metadata = qualify_cache_entry(&cache_root, &path)?;
                ensure!(
                    metadata.is_file(),
                    "revision binary mirrors supplement {} is not a regular file",
                    path.display()
                );
                let record = read_and_validate_binary_mirrors_record(&path, revision)?;
                ensure!(
                    record.integrity.to_hex() == stem,
                    "revision binary mirrors supplement integrity stem mismatch in {}",
                    path.display()
                );
                roots.extend(record.blob_ids);
                continue;
            }
            ensure!(
                !file_name.starts_with("binary-mirrors"),
                "unexpected binary mirror metadata entry {} in retained revision {}",
                path.display(),
                revision.revision_key
            );
        }
        Ok((roots.into_iter().collect(), supplement_count))
    }
}

fn verify_delta_mirror_blob_locked(
    shared_store: &FilesystemBlobStore,
    revision_key: &str,
    blob_id: &BlobId,
    preverified: Option<&PreverifiedMirrorBlob>,
) -> Result<Option<OptionalMirrorRootAttachment>> {
    match preverified {
        Some(PreverifiedMirrorBlob::Valid {
            evidence: Some(expected_evidence),
        }) => {
            if shared_store.stat_object(blob_id)? == Some(*expected_evidence) {
                return Ok(None);
            }
            // Metadata drifted or object vanished between pre-verification and
            // lock acquisition; fall back to bounded streaming verification.
        }
        Some(PreverifiedMirrorBlob::Unavailable(reason)) => {
            log::warn!(
                "skipping optional revision binary mirror metadata for {revision_key}: {reason}"
            );
            return Ok(Some(OptionalMirrorRootAttachment::Unavailable(
                reason.clone(),
            )));
        }
        Some(PreverifiedMirrorBlob::Valid { evidence: None }) | None => {}
    }

    match shared_store.verify_bounded(blob_id, MAX_LAYER_MIRROR_ARTIFACT_BYTES)? {
        BoundedBlobVerifyOutcome::Valid => Ok(None),
        BoundedBlobVerifyOutcome::Missing => {
            let reason = format!("optional binary mirror blob {} is missing", blob_id.0);
            log::warn!(
                "skipping optional revision binary mirror metadata for {revision_key}: {reason}"
            );
            Ok(Some(OptionalMirrorRootAttachment::Unavailable(reason)))
        }
        BoundedBlobVerifyOutcome::DigestMismatch => {
            let reason = format!("optional binary mirror blob {} digest mismatch", blob_id.0);
            log::warn!(
                "skipping optional revision binary mirror metadata for {revision_key}: {reason}"
            );
            Ok(Some(OptionalMirrorRootAttachment::Unavailable(reason)))
        }
        BoundedBlobVerifyOutcome::SizeLimitExceeded { observed_bytes } => {
            let reason = format!(
                "optional binary mirror blob {} exceeds max artifact size ({observed_bytes} bytes)",
                blob_id.0
            );
            log::warn!(
                "skipping optional revision binary mirror metadata for {revision_key}: {reason}"
            );
            Ok(Some(OptionalMirrorRootAttachment::Unavailable(reason)))
        }
    }
}

fn is_revision_temp_file_name(name: &str) -> bool {
    [".binary-mirrors.", ".index.", ".spatial.", ".record."]
        .into_iter()
        .any(|prefix| name.starts_with(prefix) && name.ends_with(".tmp"))
}

fn read_and_validate_binary_mirrors_record(
    path: &Path,
    revision: &RetainedRevisionRecord,
) -> Result<RevisionBinaryMirrorsRecord> {
    let bytes = read_bounded_file(path, MAX_REVISION_BINARY_MIRRORS_RECORD_BYTES)
        .with_context(|| format!("read revision binary mirrors record {}", path.display()))?;
    let record: RevisionBinaryMirrorsRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("decode revision binary mirrors record {}", path.display()))?;
    record.validate(&revision.revision_key, revision.descriptor.scene_id)?;
    Ok(record)
}
