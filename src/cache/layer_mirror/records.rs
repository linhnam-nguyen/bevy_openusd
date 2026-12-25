//! Persisted record schemas, integrity checks, and bounded path/file helpers
//! for per-layer qualified binary mirrors.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use usd_bevy::live::layer_mirror_key;
use usd_model::{BlobId, HashDigest};

use super::{LAYER_MIRROR_RECORD_SCHEMA_VERSION, MAX_LAYER_MIRROR_ARTIFACT_BYTES};
use crate::cache::is_valid_lower_hex_64;

const LAYER_MIRROR_RECORD_INTEGRITY_DOMAIN: &[u8] = b"nemeton.layer-mirror-record-integrity.v1\0";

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
