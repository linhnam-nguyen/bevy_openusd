//! Shared Model closure entrypoint discovery and atomic transaction staging.
//!
//! Reused by sibling Model workflows (`reimport/` and `adoption/`) so entrypoint
//! resolution, symlink-safe staging copies, and RAII transaction cleanup share
//! one canonical implementation.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::sdf::{FieldKey, Layer};
use openusd::vt::Value;
use usd_project::ModelManifestEntry;
use uuid::Uuid;

use crate::project::storage::ProjectStorageLayout;

const PROJECT_METADATA_DIRECTORY: &str = ".usdhub";
const TRANSACTIONS_DIRECTORY: &str = ".transactions";

/// RAII guard that removes a `.usdhub/.transactions/<prefix>-<uuid>` directory on drop.
pub(super) struct TransactionCleanupGuard {
    path: PathBuf,
}

impl Drop for TransactionCleanupGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Allocates a unique transaction staging path under `.usdhub/.transactions/`
/// paired with an RAII cleanup guard.
pub(super) fn transaction_dir(
    project_root: &Path,
    prefix: &str,
) -> (PathBuf, TransactionCleanupGuard) {
    let path = project_root
        .join(PROJECT_METADATA_DIRECTORY)
        .join(TRANSACTIONS_DIRECTORY)
        .join(format!("{prefix}-{}", Uuid::new_v4()));
    let guard = TransactionCleanupGuard { path: path.clone() };
    (path, guard)
}

/// Resolves the canonical entrypoint file name inside `ours_dir`, checking the
/// Model wrapper's authored reference first, then `model.usda`, then regular
/// non-symlink USD files sorted deterministically (preferring `.usda`).
pub(super) fn resolve_model_entrypoint_optional(
    project_root: &Path,
    model_entry: &ModelManifestEntry,
    ours_dir: &Path,
) -> Result<Option<String>> {
    let layout = ProjectStorageLayout::new(project_root);
    let wrapper_path = layout.canonical_model_wrapper_path(model_entry);
    if wrapper_path.is_file()
        && let Some(wrapper_str) = wrapper_path.to_str()
        && let Ok(layer) = Layer::open(wrapper_str)
        && let Some(entrypoint) = extract_entrypoint_from_wrapper(&layer, &wrapper_path, ours_dir)
    {
        return Ok(Some(entrypoint));
    }

    let default_usda = ours_dir.join("model.usda");
    if let Ok(meta) = fs::symlink_metadata(&default_usda)
        && meta.is_file()
        && !meta.file_type().is_symlink()
    {
        return Ok(Some("model.usda".to_owned()));
    }

    let mut usda_entries: Vec<String> = Vec::new();
    let mut other_usd_entries: Vec<String> = Vec::new();
    for entry in fs::read_dir(ours_dir)
        .with_context(|| format!("read canonical Model import dir {}", ours_dir.display()))?
    {
        let entry = entry.with_context(|| {
            format!(
                "read entry in canonical Model import dir {}",
                ours_dir.display()
            )
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("read metadata for {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink(),
            "canonical closure must not contain symlinks: {}",
            path.display()
        );
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(ext) = Path::new(&name).extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("usda") {
            usda_entries.push(name);
        } else if ext.eq_ignore_ascii_case("usd")
            || ext.eq_ignore_ascii_case("usdc")
            || ext.eq_ignore_ascii_case("usdz")
        {
            other_usd_entries.push(name);
        }
    }
    usda_entries.sort();
    if let Some(first_usda) = usda_entries.into_iter().next() {
        return Ok(Some(first_usda));
    }
    other_usd_entries.sort();
    Ok(other_usd_entries.into_iter().next())
}

fn extract_entrypoint_from_wrapper(
    layer: &Layer,
    wrapper_path: &Path,
    ours_dir: &Path,
) -> Option<String> {
    let data = layer.data();
    let wrapper_dir = wrapper_path.parent()?;
    let canonical_ours = fs::canonicalize(ours_dir).ok()?;
    for spec_path in data.spec_paths() {
        let Ok(Some(value)) = data.try_field(&spec_path, FieldKey::References.as_str()) else {
            continue;
        };
        let Value::ReferenceListOp(list_op) = value.as_ref() else {
            continue;
        };
        for reference in list_op.iter() {
            if reference.asset_path.is_empty() {
                continue;
            }
            let resolved = wrapper_dir.join(&reference.asset_path);
            let Ok(canonical_target) = fs::canonicalize(&resolved) else {
                continue;
            };
            if let Ok(relative) = canonical_target.strip_prefix(&canonical_ours)
                && let Some(rel_str) = relative.to_str()
            {
                return Some(rel_str.replace('\\', "/"));
            }
        }
    }
    None
}

/// Recursively copies `source` into `destination`, rejecting any symlinks.
pub(super) fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let mut entries = fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let src_path = entry.path();
        let dst_path = destination.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to copy symlink '{}'",
            src_path.display()
        );
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}
