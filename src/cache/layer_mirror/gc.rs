//! Conservative garbage-collection planning and orphaned temporary cleanup for
//! persisted binary mirrors and Scene mirror sidecars.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use usd_model::{BlobId, HashDigest};
use usd_project::SceneId;

use super::records::{is_mirror_temp_name, is_scene_mirrors_temp_name};
use super::{
    LayerMirrorRecord, LayerMirrorStore, MAX_LAYER_MIRROR_RECORD_BYTES, SceneBinaryMirrorsState,
};
use crate::cache::gc::safe_remove_cache_file;
use crate::cache::sync::{
    is_path_alias, qualify_cache_directory, qualify_cache_entry, qualify_cache_file,
};
use crate::cache::{is_valid_lower_hex_64, read_bounded_file};
use crate::project::storage::ProjectStorageLayout;

/// Add every shared blob referenced by a Scene's current verified
/// `binary-mirrors.json` manifest to `reachable_blobs`.
///
/// Validated strictly obsolete sidecars are ignored so generation rollover does
/// not block GC; old blobs remain protected by pins, retained revisions, and
/// layer mirror records. Corrupt, aliased, future-generation, or conflicting
/// sidecars propagate errors so garbage collection aborts conservatively.
pub(crate) fn collect_scene_binary_mirror_blobs(
    project_root: &Path,
    scene_id: SceneId,
    expected_generation: u64,
    expected_revision: Option<HashDigest>,
    reachable_blobs: &mut BTreeSet<BlobId>,
) -> Result<()> {
    match LayerMirrorStore::new(project_root).classify_scene_binary_mirrors(
        scene_id,
        expected_generation,
        expected_revision,
    )? {
        SceneBinaryMirrorsState::Current(record) => {
            for entry in record.layers.into_values() {
                reachable_blobs.insert(entry.blob_id);
            }
            Ok(())
        }
        SceneBinaryMirrorsState::Absent | SceneBinaryMirrorsState::Obsolete => Ok(()),
    }
}

/// Read-only GC planning for `.usdhub/cache/layer-mirrors/`.
///
/// Marks up to `max_extra_retained` newest unreferenced mirror records as
/// reachable (adding their blobs to `reachable_blobs`) and returns the paths
/// of excess removable `.json` record files without deleting anything.
/// Fails conservatively on symlinks/aliases, unexpected non-`.json` entries,
/// or unreadable/invalid records.
pub(crate) fn collect_layer_mirror_gc_plan(
    layout: &ProjectStorageLayout,
    reachable_blobs: &mut BTreeSet<BlobId>,
    max_extra_retained: usize,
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
    for entry in entries {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !is_path_alias(&metadata),
            "refusing symlink or alias in layer mirrors directory: {}",
            path.display()
        );
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("non-UTF8 entry in layer mirrors directory")?;
        if metadata.is_file() && is_mirror_temp_name(name) {
            continue;
        }
        ensure!(
            metadata.is_file(),
            "unexpected non-file entry in layer mirrors directory: {}",
            path.display()
        );
        let Some(stem) = name.strip_suffix(".json") else {
            bail!(
                "unexpected file in layer mirrors directory: {}",
                path.display()
            );
        };
        ensure!(
            is_valid_lower_hex_64(stem),
            "invalid layer mirror record filename: {name}"
        );
        ensure!(
            qualify_cache_file(&path, false)?,
            "layer mirror record disappeared during GC scan: {name}"
        );
        let raw = read_bounded_file(&path, MAX_LAYER_MIRROR_RECORD_BYTES)
            .with_context(|| format!("read layer mirror record {}", path.display()))?;
        let record: LayerMirrorRecord = serde_json::from_slice(&raw)
            .with_context(|| format!("decode layer mirror record {}", path.display()))?;
        record.validate()?;
        ensure!(
            record.mirror_key.to_hex() == stem,
            "layer mirror record key does not match filename: {name}"
        );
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

    let mut removable = Vec::new();
    for (index, (record, path)) in unreferenced.into_iter().enumerate() {
        if index < max_extra_retained {
            reachable_blobs.insert(record.blob_id);
        } else {
            removable.push(path);
        }
    }
    removable.sort();
    Ok(removable)
}

/// Remove orphaned `.mirror.*.tmp` files from `layer-mirrors/` and
/// `.binary-mirrors.*.tmp` files from `scenes/<scene_id>/`.
pub(crate) fn sweep_orphaned_mirror_temps(
    canonical_cache_root: &Path,
    layout: &ProjectStorageLayout,
) -> Result<usize> {
    let mut removed = 0usize;

    let mirror_dir = layout.cache_layer_mirrors_dir();
    if qualify_cache_directory(&mirror_dir, false)? {
        qualify_cache_entry(canonical_cache_root, &mirror_dir)?;
        removed += sweep_temp_files_in_dir(canonical_cache_root, &mirror_dir, is_mirror_temp_name)?;
    }

    let scenes_dir = layout.cache_dir().join("scenes");
    if qualify_cache_directory(&scenes_dir, false)? {
        qualify_cache_entry(canonical_cache_root, &scenes_dir)?;
        let entries = match fs::read_dir(&scenes_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("read cache scenes directory {}", scenes_dir.display())
                });
            }
        };
        for entry in entries {
            let scene_dir = entry?.path();
            let metadata = fs::symlink_metadata(&scene_dir)?;
            if is_path_alias(&metadata) || !metadata.is_dir() {
                continue;
            }
            qualify_cache_entry(canonical_cache_root, &scene_dir)?;
            removed += sweep_temp_files_in_dir(
                canonical_cache_root,
                &scene_dir,
                is_scene_mirrors_temp_name,
            )?;
        }
    }

    Ok(removed)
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
