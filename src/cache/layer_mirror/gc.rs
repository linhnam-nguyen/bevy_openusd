//! Conservative garbage-collection planning and orphaned temporary cleanup for
//! persisted per-layer binary mirrors.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use usd_model::BlobId;

use super::records::is_mirror_temp_name;
use super::{LayerMirrorRecord, MAX_LAYER_MIRROR_RECORD_BYTES};
use crate::cache::gc::safe_remove_cache_file;
use crate::cache::sync::{
    is_path_alias, qualify_cache_directory, qualify_cache_entry, qualify_cache_file,
};
use crate::cache::{BoundedFileRead, is_valid_lower_hex_64, read_bounded_file_checked};
use crate::project::storage::ProjectStorageLayout;

/// Total byte ceiling on unreferenced extra layer-mirror blobs retained across
/// garbage-collection passes.
pub(crate) const MAX_EXTRA_LAYER_MIRROR_BYTES: u64 = 256 * 1024 * 1024;

/// Read-only GC planning for `.usdhub/cache/layer-mirrors/`.
///
/// Marks up to `max_extra_retained` newest unreferenced mirror records whose
/// combined unreferenced blob bytes fit within `max_extra_bytes` as reachable
/// (adding their blobs to `reachable_blobs`) and returns the paths of excess
/// or corrupt `<64hex>.json` record files without deleting anything.
///
/// Fails conservatively on symlinks/aliases, vanished candidate records, or
/// operational filesystem read errors so GC aborts without deleting records or
/// blobs. Non-record stray entries (such as OS metadata files or cloud-sync
/// conflict copies) are skipped without aborting GC, while proven corrupt or
/// oversized `<64hex>.json` mirror records are scheduled for removal.
pub(crate) fn collect_layer_mirror_gc_plan(
    layout: &ProjectStorageLayout,
    reachable_blobs: &mut BTreeSet<BlobId>,
    max_extra_retained: usize,
    max_extra_bytes: u64,
) -> Result<Vec<PathBuf>> {
    let mirror_dir = layout.cache_layer_mirrors_dir();
    if !qualify_cache_directory(&mirror_dir, false)? {
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(&mirror_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read layer mirrors directory {}", mirror_dir.display()));
        }
    };

    let mut unreferenced = Vec::<(LayerMirrorRecord, PathBuf)>::new();
    let mut corrupt_removable = Vec::<PathBuf>::new();
    for entry in entries {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !is_path_alias(&metadata),
            "refusing symlink or alias in layer mirrors directory: {}",
            path.display()
        );
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_mirror_temp_name(name) {
            continue;
        }
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if !is_valid_lower_hex_64(stem) {
            continue;
        }
        ensure!(
            qualify_cache_file(&path, false)?,
            "layer mirror record disappeared during GC planning: {}",
            path.display()
        );
        let raw = match read_bounded_file_checked(&path, MAX_LAYER_MIRROR_RECORD_BYTES)
            .with_context(|| format!("read layer mirror record {}", path.display()))?
        {
            BoundedFileRead::Bytes(bytes) => bytes,
            BoundedFileRead::ExceedsLimit {
                observed_bytes,
                max_bytes,
            } => {
                log::debug!(
                    "[project-cache] scheduling oversized layer mirror record for removal {} ({observed_bytes} > {max_bytes})",
                    path.display()
                );
                corrupt_removable.push(path);
                continue;
            }
        };
        let parsed = (|| -> Result<LayerMirrorRecord> {
            let record: LayerMirrorRecord = serde_json::from_slice(&raw)
                .with_context(|| format!("decode layer mirror record {}", path.display()))?;
            record.validate()?;
            ensure!(
                record.mirror_key.to_hex() == stem,
                "layer mirror record key does not match filename: {name}"
            );
            Ok(record)
        })();
        let record = match parsed {
            Ok(record) => record,
            Err(error) => {
                log::debug!(
                    "[project-cache] scheduling corrupt layer mirror record for removal {}: {error:#}",
                    path.display()
                );
                corrupt_removable.push(path);
                continue;
            }
        };
        if !reachable_blobs.contains(&record.blob_id) {
            unreferenced.push((record, path));
        }
    }

    unreferenced.sort_by(|left, right| {
        right
            .0
            .created_at_unix_secs
            .cmp(&left.0.created_at_unix_secs)
            .then_with(|| left.0.mirror_key.cmp(&right.0.mirror_key))
    });

    let mut retained_count = 0usize;
    let mut retained_bytes = 0u64;
    let mut removable = corrupt_removable;
    for (record, path) in unreferenced {
        let additional_bytes = if reachable_blobs.contains(&record.blob_id) {
            0
        } else {
            record.byte_size
        };
        if retained_count < max_extra_retained
            && retained_bytes
                .checked_add(additional_bytes)
                .is_some_and(|total| total <= max_extra_bytes)
        {
            retained_count += 1;
            retained_bytes += additional_bytes;
            reachable_blobs.insert(record.blob_id);
        } else {
            removable.push(path);
        }
    }
    removable.sort();
    Ok(removable)
}

/// Remove orphaned `.mirror.*.tmp` files from `layer-mirrors/`.
pub(crate) fn sweep_orphaned_mirror_temps(
    canonical_cache_root: &Path,
    layout: &ProjectStorageLayout,
) -> Result<usize> {
    let mirror_dir = layout.cache_layer_mirrors_dir();
    if !qualify_cache_directory(&mirror_dir, false)? {
        return Ok(0);
    }
    qualify_cache_entry(canonical_cache_root, &mirror_dir)?;
    sweep_temp_files_in_dir(canonical_cache_root, &mirror_dir, is_mirror_temp_name)
}

fn sweep_temp_files_in_dir(
    canonical_cache_root: &Path,
    directory: &Path,
    predicate: fn(&str) -> bool,
) -> Result<usize> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read cache directory {}", directory.display()));
        }
    };
    let mut removed = 0usize;
    for entry in entries {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if is_path_alias(&metadata) || !metadata.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if predicate(name) {
            safe_remove_cache_file(canonical_cache_root, &path)?;
            removed += 1;
        }
    }
    Ok(removed)
}
