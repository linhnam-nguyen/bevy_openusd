//! Durable staged publication, preimage capture, and verified rollback for
//! canonical timeline layers.

use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use usd_project::{ProjectManifestV1, SceneId};
use uuid::Uuid;

use super::propagation::{affected_ancestors_child_first, all_scenes_child_first};
use crate::project::scene::authoring::{read_scene_members, scene_path, sync_parent_best_effort};

const PREIMAGE_HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Conflict raised when a canonical USD layer on disk changed externally (or
/// became missing, aliased, or non-regular) relative to the caller's verified
/// preimage digest before or during publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanonicalPreimageConflict {
    pub path: PathBuf,
    pub detail: String,
}

impl std::fmt::Display for CanonicalPreimageConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "canonical layer conflict at {}: {}; reload the latest file before saving",
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for CanonicalPreimageConflict {}

/// One staged canonical layer write bound to the exact preimage BLAKE3 digest
/// that must still reside at `final_path` before publication replaces it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StagedLayerWrite<K> {
    pub(crate) key: K,
    pub(crate) temp_path: PathBuf,
    pub(crate) final_path: PathBuf,
    pub(crate) expected_preimage_digest: [u8; 32],
}

fn is_symlink_or_alias(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn stream_blake3_open_file(file: &mut fs::File, path: &Path) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; PREIMAGE_HASH_BUFFER_BYTES];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read canonical layer {}", path.display()));
            }
        };
        hasher.update(&buffer[..read]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn stream_blake3_file(path: &Path) -> Result<[u8; 32]> {
    let mut file =
        fs::File::open(path).with_context(|| format!("open canonical layer {}", path.display()))?;
    stream_blake3_open_file(&mut file, path)
}

/// Verify that `path` is a regular non-symlink file and return its BLAKE3 digest.
pub(crate) fn capture_canonical_file_digest(path: &Path) -> Result<[u8; 32]> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect canonical layer {}", path.display()))?;
    ensure!(
        !is_symlink_or_alias(&metadata),
        "refusing symlink or alias at canonical layer {}",
        path.display()
    );
    ensure!(
        metadata.is_file(),
        "canonical layer {} is not a regular file",
        path.display()
    );
    stream_blake3_file(path)
}

/// Verify that `path` is still a regular non-symlink file whose BLAKE3 digest
/// matches `expected_digest`. Returns [`CanonicalPreimageConflict`] on missing,
/// aliased, non-regular, or externally modified files.
pub(crate) fn verify_canonical_file_preimage(path: &Path, expected_digest: [u8; 32]) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CanonicalPreimageConflict {
                path: path.to_path_buf(),
                detail: "expected canonical file is missing on disk".to_owned(),
            }
            .into());
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect canonical layer {}", path.display()));
        }
    };
    if is_symlink_or_alias(&metadata) {
        return Err(CanonicalPreimageConflict {
            path: path.to_path_buf(),
            detail: "canonical file was replaced by a symlink or filesystem alias".to_owned(),
        }
        .into());
    }
    if !metadata.is_file() {
        return Err(CanonicalPreimageConflict {
            path: path.to_path_buf(),
            detail: "canonical file is no longer a regular file".to_owned(),
        }
        .into());
    }
    let actual_digest = match fs::File::open(path) {
        Ok(mut file) => stream_blake3_open_file(&mut file, path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CanonicalPreimageConflict {
                path: path.to_path_buf(),
                detail: "expected canonical file disappeared before publish".to_owned(),
            }
            .into());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("open canonical layer {}", path.display()));
        }
    };
    if actual_digest != expected_digest {
        return Err(CanonicalPreimageConflict {
            path: path.to_path_buf(),
            detail: "file was modified externally on disk since it was opened or last saved"
                .to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Sync a staged temporary layer, verify `final_path` still matches
/// `expected_preimage_digest` immediately before atomic replacement, publish it,
/// and return the new BLAKE3 digest.
pub(crate) fn publish_staged_file_atomic_checked(
    temp_path: &Path,
    final_path: &Path,
    expected_preimage_digest: [u8; 32],
) -> Result<[u8; 32]> {
    sync_file_durable(temp_path)?;
    let new_digest = capture_canonical_file_digest(temp_path)?;
    verify_canonical_file_preimage(final_path, expected_preimage_digest)?;
    fs::rename(temp_path, final_path)
        .with_context(|| format!("replace canonical layer {}", final_path.display()))?;
    sync_parent_best_effort(final_path.parent());
    Ok(new_digest)
}

/// Flush file data to disk using a write handle so Windows `FlushFileBuffers`
/// succeeds without `ERROR_ACCESS_DENIED`.
pub(crate) fn sync_file_durable(path: &Path) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for durability sync", path.display()))?
        .sync_all()
        .with_context(|| format!("sync {}", path.display()))
}

/// Capture ancestor preimages before an enclosing canonical mutation starts.
/// The enclosing transaction owns this directory until its commit or verified
/// rollback. Restoration never infers old metadata from new USD.
pub(crate) fn capture_ancestor_preimages(
    project_root: &Path,
    manifest: &ProjectManifestV1,
    seeds: &[SceneId],
    directory: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(directory)?;
    let mut graph = HashMap::with_capacity(manifest.scenes.len());
    for scene in &manifest.scenes {
        let path = scene_path(project_root, scene.id);
        if !path.is_file() && seeds.contains(&scene.id) {
            graph.insert(scene.id, Vec::new());
            continue;
        }
        ensure!(
            path.is_file(),
            "required Scene layer {} is missing: {}",
            scene.id,
            path.display()
        );
        graph.insert(scene.id, read_scene_members(&path, scene.id)?);
    }
    all_scenes_child_first(&graph, manifest)?;
    let ancestors = affected_ancestors_child_first(&graph, seeds)?;
    let mut backups = Vec::new();
    for (index, id) in ancestors.into_iter().enumerate() {
        let original = scene_path(project_root, id);
        let backup = directory.join(format!("ancestor-{index}.usda"));
        fs::copy(&original, &backup).with_context(|| format!("capture ancestor {id} preimage"))?;
        sync_file_durable(&backup)?;
        backups.push((original, backup));
    }
    let journal = directory.join("ancestor-preimages.json");
    fs::write(&journal, serde_json::to_vec_pretty(&backups)?)?;
    sync_file_durable(&journal)?;
    Ok(backups)
}

pub(crate) fn restore_ancestor_preimages(backups: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut failures = Vec::new();
    for (original, backup) in backups.iter().rev() {
        if let Err(error) = restore_timeline_preimage(original, backup) {
            failures.push(format!("{}: {error:#}", original.display()));
        }
    }
    ensure!(
        failures.is_empty(),
        "ancestor timeline recovery required: {}",
        failures.join("; ")
    );
    Ok(())
}

pub(crate) fn publish_staged_layers_atomic<K>(
    transaction_dir: &Path,
    staged: &[StagedLayerWrite<K>],
) -> Result<()> {
    // Pre-flight check every target canonical layer before touching disk so
    // an external modification rejects cleanly without altering any file.
    for item in staged {
        verify_canonical_file_preimage(&item.final_path, item.expected_preimage_digest)?;
    }
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(staged.len());
    for (ordinal, item) in staged.iter().enumerate() {
        let backup_path = transaction_dir.join(format!("backup-{ordinal}.usda"));
        fs::copy(&item.final_path, &backup_path).with_context(|| {
            format!(
                "backup canonical layer {} before timeline publish",
                item.final_path.display()
            )
        })?;
        sync_file_durable(&backup_path)?;
        let backup_digest = capture_canonical_file_digest(&backup_path)?;
        if backup_digest != item.expected_preimage_digest {
            return Err(CanonicalPreimageConflict {
                path: item.final_path.clone(),
                detail: "file was modified externally while capturing pre-publish backup"
                    .to_owned(),
            }
            .into());
        }
        backups.push((item.final_path.clone(), backup_path));
    }
    // Keep an explicit destination/preimage map. If publication or restoration
    // fails, the transaction directory remains available to the recovery owner.
    let journal = transaction_dir.join("timeline-preimages.json");
    fs::write(&journal, serde_json::to_vec_pretty(&backups)?)?;
    sync_file_durable(&journal)?;
    let mut published_count = 0usize;
    for item in staged {
        let publish_result = sync_file_durable(&item.temp_path)
            .and_then(|()| {
                verify_canonical_file_preimage(&item.final_path, item.expected_preimage_digest)
            })
            .and_then(|()| {
                fs::rename(&item.temp_path, &item.final_path)
                    .context("replace canonical timeline layer")
            });
        if let Err(error) = publish_result {
            let mut restoration_errors = Vec::new();
            for (original, backup) in backups.iter().take(published_count).rev() {
                // Copy through a sibling temporary file and replace directly.
                // Never remove the only canonical copy or consume the backup.
                if let Err(restore_error) = restore_timeline_preimage(original, backup) {
                    restoration_errors.push(format!("{}: {restore_error:#}", original.display()));
                }
            }
            if !restoration_errors.is_empty() {
                bail!(
                    "timeline publication failed at {}: {error}; recovery required at {}: {}",
                    item.final_path.display(),
                    transaction_dir.display(),
                    restoration_errors.join("; ")
                );
            }
            return Err(error).with_context(|| {
                format!(
                    "publish updated timeline layer {} (rolled back)",
                    item.final_path.display()
                )
            });
        }
        published_count += 1;
        sync_parent_best_effort(item.final_path.parent());
    }
    Ok(())
}

pub(crate) fn restore_timeline_preimage(original: &Path, backup: &Path) -> Result<()> {
    let sibling = original.with_file_name(format!(".timeline-restore-{}.tmp", Uuid::new_v4()));
    fs::copy(backup, &sibling).context("copy timeline recovery preimage")?;
    sync_file_durable(&sibling)?;
    fs::rename(&sibling, original).context("replace canonical layer with recovery preimage")?;
    sync_parent_best_effort(original.parent());
    ensure!(
        fs::read(original)? == fs::read(backup)?,
        "timeline preimage restoration verification failed"
    );
    Ok(())
}
