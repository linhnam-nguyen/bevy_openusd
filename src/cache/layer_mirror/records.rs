//! Persisted record schemas, integrity checks, and bounded path/file helpers
//! for per-layer qualified binary mirrors.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use usd_bevy::live::layer_mirror_key;
use usd_model::{BlobId, HashDigest};
use usd_project::SceneId;

use super::{
    LAYER_MIRROR_RECORD_SCHEMA_VERSION, MAX_LAYER_MIRROR_ARTIFACT_BYTES,
    MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES, MAX_SCENE_LAYER_MIRRORS,
    SCENE_BINARY_MIRRORS_SCHEMA_VERSION,
};
use crate::cache::is_valid_lower_hex_64;

const LAYER_MIRROR_RECORD_INTEGRITY_DOMAIN: &[u8] = b"nemeton.layer-mirror-record-integrity.v1\0";
const SCENE_BINARY_MIRRORS_INTEGRITY_DOMAIN: &[u8] = b"nemeton.scene-binary-mirrors-integrity.v1\0";

/// Content-addressed record linking a canonical `.usda` layer digest, encoding
/// recipe, and context identifier to an immutable binary crate blob in
/// `objects/shared/`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct LayerMirrorRecord {
    pub(super) schema_version: u16,
    pub(super) mirror_key: HashDigest,
    pub(super) canonical_blake3: HashDigest,
    pub(super) recipe_id: String,
    pub(super) context_id: String,
    pub(super) blob_id: BlobId,
    pub(super) byte_size: u64,
    pub(super) created_at_unix_secs: u64,
    pub(super) integrity: HashDigest,
}

impl LayerMirrorRecord {
    pub(super) fn compute_integrity(&self) -> Result<HashDigest> {
        let bytes = serde_json::to_vec(&(
            self.schema_version,
            self.mirror_key,
            self.canonical_blake3,
            &self.recipe_id,
            &self.context_id,
            &self.blob_id,
            self.byte_size,
            self.created_at_unix_secs,
        ))
        .context("encode layer mirror record integrity fields")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(LAYER_MIRROR_RECORD_INTEGRITY_DOMAIN);
        hasher.update(&bytes);
        Ok(HashDigest::new(*hasher.finalize().as_bytes()))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == LAYER_MIRROR_RECORD_SCHEMA_VERSION,
            "unsupported layer mirror record schema version {}",
            self.schema_version
        );
        ensure!(
            !self.recipe_id.is_empty(),
            "layer mirror record recipe_id must not be empty"
        );
        ensure!(
            !self.context_id.is_empty(),
            "layer mirror record context_id must not be empty"
        );
        ensure!(
            is_valid_lower_hex_64(&self.blob_id.0),
            "invalid layer mirror blob_id: expected 64 lowercase hex characters"
        );
        ensure!(
            self.byte_size > 0 && self.byte_size <= MAX_LAYER_MIRROR_ARTIFACT_BYTES as u64,
            "layer mirror byte_size {} out of bounds",
            self.byte_size
        );
        let expected_key = HashDigest::new(layer_mirror_key(
            *self.canonical_blake3.as_bytes(),
            &self.recipe_id,
            &self.context_id,
        ));
        ensure!(
            self.mirror_key == expected_key,
            "layer mirror record key does not match canonical digest, recipe, and context"
        );
        ensure!(
            self.integrity == self.compute_integrity()?,
            "layer mirror record integrity mismatch"
        );
        Ok(())
    }
}

/// One layer entry inside a Scene's published binary mirror manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct SceneBinaryMirrorEntry {
    pub(super) mirror_key: HashDigest,
    pub(super) canonical_blake3: HashDigest,
    pub(super) blob_id: BlobId,
    pub(super) byte_size: u64,
    pub(super) recipe_id: String,
    pub(super) context_id: String,
}

/// Generation-bound manifest associating a published Scene cache generation
/// with the persistent per-layer binary mirrors warmed for its source closure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SceneBinaryMirrorsRecord {
    pub(super) schema_version: u16,
    pub(super) scene_id: SceneId,
    pub(super) generation: u64,
    pub(super) revision_identity: HashDigest,
    pub(super) source_closure_digest: HashDigest,
    pub(super) recipe_id: String,
    pub(super) context_id: String,
    pub(super) layers: BTreeMap<String, SceneBinaryMirrorEntry>,
    pub(super) created_at_unix_secs: u64,
    pub(super) integrity: HashDigest,
}

impl SceneBinaryMirrorsRecord {
    pub(super) fn compute_integrity(&self) -> Result<HashDigest> {
        let bytes = serde_json::to_vec(&(
            self.schema_version,
            self.scene_id,
            self.generation,
            self.revision_identity,
            self.source_closure_digest,
            &self.recipe_id,
            &self.context_id,
            &self.layers,
            self.created_at_unix_secs,
        ))
        .context("encode scene binary mirrors integrity fields")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(SCENE_BINARY_MIRRORS_INTEGRITY_DOMAIN);
        hasher.update(&bytes);
        Ok(HashDigest::new(*hasher.finalize().as_bytes()))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == SCENE_BINARY_MIRRORS_SCHEMA_VERSION,
            "unsupported scene binary mirrors schema version {}",
            self.schema_version
        );
        ensure!(
            !self.recipe_id.is_empty(),
            "scene binary mirrors recipe_id must not be empty"
        );
        ensure!(
            !self.context_id.is_empty(),
            "scene binary mirrors context_id must not be empty"
        );
        ensure!(
            self.layers.len() <= MAX_SCENE_LAYER_MIRRORS,
            "scene binary mirrors layer count {} exceeds limit {}",
            self.layers.len(),
            MAX_SCENE_LAYER_MIRRORS
        );
        let mut total_bytes = 0u64;
        for (relative_path, entry) in &self.layers {
            ensure!(
                is_valid_relative_usda_path(relative_path),
                "invalid scene binary mirror relative path: {relative_path}"
            );
            ensure!(
                !entry.recipe_id.is_empty() && !entry.context_id.is_empty(),
                "scene binary mirror entry recipe_id and context_id must not be empty"
            );
            ensure!(
                is_valid_lower_hex_64(&entry.blob_id.0),
                "invalid scene binary mirror entry blob_id for {relative_path}"
            );
            ensure!(
                entry.byte_size > 0 && entry.byte_size <= MAX_LAYER_MIRROR_ARTIFACT_BYTES as u64,
                "scene binary mirror entry byte_size {} out of bounds for {relative_path}",
                entry.byte_size
            );
            total_bytes = total_bytes
                .checked_add(entry.byte_size)
                .context("scene binary mirrors total byte count overflow")?;
            ensure!(
                total_bytes <= MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES,
                "scene binary mirrors total byte count {total_bytes} exceeds limit {MAX_SCENE_LAYER_MIRROR_TOTAL_BYTES}"
            );
            let expected_key = HashDigest::new(layer_mirror_key(
                *entry.canonical_blake3.as_bytes(),
                &entry.recipe_id,
                &entry.context_id,
            ));
            ensure!(
                entry.mirror_key == expected_key,
                "scene binary mirror entry key mismatch for {relative_path}"
            );
        }
        ensure!(
            self.integrity == self.compute_integrity()?,
            "scene binary mirrors integrity mismatch"
        );
        Ok(())
    }
}

/// Classification of a Scene's persisted `binary-mirrors.json` sidecar
/// relative to an expected descriptor generation and revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SceneBinaryMirrorsState {
    Absent,
    Current(SceneBinaryMirrorsRecord),
    Obsolete,
}

pub(super) fn entry_from_record(record: LayerMirrorRecord) -> SceneBinaryMirrorEntry {
    SceneBinaryMirrorEntry {
        mirror_key: record.mirror_key,
        canonical_blake3: record.canonical_blake3,
        blob_id: record.blob_id,
        byte_size: record.byte_size,
        recipe_id: record.recipe_id,
        context_id: record.context_id,
    }
}

pub(super) fn eligible_relative_usda_path(
    canonical_root: &Path,
    path: &Path,
) -> Option<(PathBuf, String)> {
    if openusd::ar::split_package_relative_path_outer(&path.to_string_lossy()).is_some() {
        return None;
    }
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
    {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    let relative = canonical.strip_prefix(canonical_root).ok()?;
    let relative_str = relative.to_str()?.replace('\\', "/");
    if !is_valid_relative_usda_path(&relative_str) {
        return None;
    }
    Some((canonical, relative_str))
}

pub(super) fn is_valid_relative_usda_path(relative: &str) -> bool {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return false;
    }
    if openusd::ar::split_package_relative_path_outer(relative).is_some() {
        return false;
    }
    let path = Path::new(relative);
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
    {
        return false;
    }
    let mut first = true;
    for component in path.components() {
        let Component::Normal(segment) = component else {
            return false;
        };
        if first {
            if segment.to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case(".usdhub") || s.eq_ignore_ascii_case(".git")
            }) {
                return false;
            }
            first = false;
        }
    }
    !first
}

pub(super) fn is_mirror_temp_name(name: &str) -> bool {
    name.starts_with(".mirror.") && name.ends_with(".tmp")
}

pub(super) fn is_scene_mirrors_temp_name(name: &str) -> bool {
    name.starts_with(".binary-mirrors.") && name.ends_with(".tmp")
}
