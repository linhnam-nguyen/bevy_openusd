//! Project-owned runtime-cache identity primitives.
//!
//! Cache state is derived acceleration data. Reuse is keyed by the canonical
//! composition closure of the requested Project target. Git baseline facts
//! remain available for diagnostics, while disposable cache and recovery
//! files are excluded from the broader working-tree fingerprint.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use usd_git::GitRepository;

use crate::project::storage::{CACHE_DIRECTORY, PROJECT_METADATA_DIRECTORY, RECOVERY_DIRECTORY};

mod assembly;
pub(crate) mod blobs;
pub(crate) mod changes;
pub(crate) mod compatibility;
pub(crate) mod contract;
pub(crate) mod demand;
pub(crate) mod derived_lod;
mod descriptor;
pub(crate) mod gc;
pub(crate) mod generic;
pub(crate) mod historical_geometry;
pub(crate) mod hydration;
pub(crate) mod identity;
pub(crate) mod layer_mirror;
mod lookup;
mod mesh_codec;
mod mesh_v3;
mod preparation;
pub(crate) mod render_derivative;
pub(crate) mod retention;
pub(crate) mod scene;
pub(crate) mod sync;
pub(crate) mod warming;

pub(crate) use contract::{
    ProjectCacheTarget, SCENE_CACHE_DESCRIPTOR_SCHEMA_VERSION, SceneCacheDescriptorV3,
    SceneCacheState, SceneSourceStamp,
};
pub(crate) use descriptor::{
    ProjectCacheDescriptor, ProjectCacheIdentity, ProjectCacheState, ProjectCacheStore,
};
pub(crate) use generic::{
    CacheHandle, CacheIdentity, CacheProvider, SourceIdentity, StandaloneCacheStore,
    compute_standalone_source_identity, write_bytes_atomic,
};
pub(crate) use scene::prim_count::{PrimCountPublication, publish_prim_count_if_current};
pub(crate) use scene::store::SceneCacheStore;

/// Source identity used by a Project runtime-cache descriptor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum ProjectCacheSourceStamp {
    /// The committed Git tree is authoritative for a clean worktree.
    GitCommit { oid: String },
    /// Dirty and unborn worktrees are identified by canonical content.
    WorkingTree { fingerprint: String },
}

/// Git and source facts captured together for cache identity and diagnostics.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ProjectCacheBaseline {
    pub(crate) branch: Option<String>,
    pub(crate) head: Option<String>,
    pub(crate) dirty: bool,
    pub(crate) source: ProjectCacheSourceStamp,
}

/// Read the authoritative Git state without touching the working tree.
pub(crate) fn inspect_git_baseline(project_root: &Path) -> Result<ProjectCacheBaseline> {
    let repository = usd_git::Repository::open(project_root)
        .with_context(|| format!("open Project repository {}", project_root.display()))?;
    let branch = repository
        .current_branch()
        .context("read current Project branch")?;
    let head = repository
        .head()
        .context("read current Project HEAD")?
        .map(|revision| revision.id().to_string());
    let dirty = repository
        .working_tree_status()
        .context("read Project working-tree status")?
        .dirty;
    let source = source_stamp(dirty, head.as_deref(), fingerprint_project(project_root)?);
    Ok(ProjectCacheBaseline {
        branch,
        head,
        dirty,
        source,
    })
}

fn source_stamp(dirty: bool, head: Option<&str>, fingerprint: String) -> ProjectCacheSourceStamp {
    match (dirty, head) {
        (false, Some(oid)) => ProjectCacheSourceStamp::GitCommit {
            oid: oid.to_owned(),
        },
        _ => ProjectCacheSourceStamp::WorkingTree { fingerprint },
    }
}

/// Fingerprint canonical Project content while ignoring disposable local
/// state.  Names and file boundaries are included so concatenation cannot
/// produce the same digest as a different file tree.
pub(crate) fn fingerprint_project(project_root: &Path) -> Result<String> {
    let root = fs::canonicalize(project_root)
        .with_context(|| format!("canonicalize Project root {}", project_root.display()))?;
    let mut files = Vec::new();
    collect_files(&root, &root, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    let mut hasher = blake3::Hasher::new();
    for (relative, kind, bytes) in files {
        hasher.update(kind.as_bytes());
        hasher.update(relative.as_bytes());
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, String, Vec<u8>)>,
) -> Result<()> {
    let mut entries = fs::read_dir(directory)
        .with_context(|| format!("read Project directory {}", directory.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("relativize Project path {}", path.display()))?;
        if is_disposable_path(relative) {
            continue;
        }
        let relative = relative.to_string_lossy().replace('\\', "/");
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("read Project metadata {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path)
                .with_context(|| format!("read Project symlink {}", path.display()))?;
            files.push((
                relative,
                "symlink".to_owned(),
                target.to_string_lossy().into_owned().into_bytes(),
            ));
        } else if metadata.is_dir() {
            collect_files(root, &path, files)?;
        } else if metadata.is_file() {
            files.push((relative, "file".to_owned(), fs::read(&path)?));
        } else {
            bail!("unsupported Project filesystem entry {}", path.display());
        }
    }
    Ok(())
}

fn is_disposable_path(relative: &Path) -> bool {
    let mut components = relative.components();
    let Some(std::path::Component::Normal(first)) = components.next() else {
        return false;
    };
    if first == ".git" {
        return true;
    }
    matches!(
        (components.next(), components.next()),
        (
            Some(std::path::Component::Normal(child)),
            _
        ) if first == PROJECT_METADATA_DIRECTORY
            && (child == CACHE_DIRECTORY || child == RECOVERY_DIRECTORY)
    )
}

fn is_valid_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Outcome of reading a cache file under an explicit byte ceiling.
///
/// Separates proven size-limit violations from operational OS/filesystem I/O
/// errors so conservative callers can sweep proven corrupt/oversized artifacts
/// without misclassifying transient read failures.
enum BoundedFileRead {
    Bytes(Vec<u8>),
    ExceedsLimit { observed_bytes: u64, max_bytes: u64 },
}

fn read_bounded_file_checked(path: &Path, max_bytes: u64) -> Result<BoundedFileRead> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if file_len > max_bytes {
        return Ok(BoundedFileRead::ExceedsLimit {
            observed_bytes: file_len,
            max_bytes,
        });
    }
    let mut bytes = Vec::with_capacity(file_len.min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Ok(BoundedFileRead::ExceedsLimit {
            observed_bytes: bytes.len() as u64,
            max_bytes,
        });
    }
    Ok(BoundedFileRead::Bytes(bytes))
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    match read_bounded_file_checked(path, max_bytes)? {
        BoundedFileRead::Bytes(bytes) => Ok(bytes),
        BoundedFileRead::ExceedsLimit {
            observed_bytes,
            max_bytes,
        } => bail!(
            "file {} exceeds byte limit ({observed_bytes} > {max_bytes})",
            path.display()
        ),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/project/cache/tests.rs"]
mod tests;
