//! Shared Model closure entrypoint discovery and atomic transaction staging.
//!
//! Reused by sibling Model workflows (`reimport/` and `adoption/`) so entrypoint
//! resolution, symlink-safe staging copies, and RAII transaction cleanup share
//! one canonical implementation.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::sdf::{FieldKey, Layer};
use openusd::usd::{PrimPredicate, Stage};
use openusd::vt::Value;
use usd_model::HashDigest;
use usd_project::{ModelId, ModelManifestEntry, ProjectManifestV1};
use uuid::Uuid;

use crate::cache::ProjectCacheTarget;
use crate::project::assets::closure::collect_owned_usda_layers;
use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::ProjectApplicationService;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::{
    SEMANTIC_CACHE_RELATIVE_PATH, purge_stale_profile_derived_entries_blocking,
};

/// Error returned by preimage-checked Model closure or manifest publication.
#[derive(Debug)]
pub(super) enum ClosurePublishError {
    /// Canonical Model closure or manifest changed externally before directory
    /// swap or manifest rename.
    PreimageConflict(String),
    /// Filesystem or rollback error during atomic publication.
    Filesystem(anyhow::Error),
}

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

/// Discovers the resolved entrypoint name and all owned `.usda` layers under
/// `ours_dir`. Packaged `.usdz` or non-USDA closures return an empty layer list.
pub(super) fn discover_owned_usda_closure(
    project_root: &Path,
    model_entry: &ModelManifestEntry,
    ours_dir: &Path,
) -> Result<(Option<String>, Vec<PathBuf>)> {
    let entrypoint = resolve_model_entrypoint_optional(project_root, model_entry, ours_dir)?;
    let Some(entry_name) = entrypoint else {
        return Ok((None, Vec::new()));
    };
    let is_usda = Path::new(&entry_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"));
    if !is_usda {
        return Ok((Some(entry_name), Vec::new()));
    }
    let root_layer = ours_dir.join(&entry_name);
    let layers = collect_owned_usda_layers(ours_dir, &root_layer)?;
    Ok((Some(entry_name), layers))
}

/// Checks read-only filesystem permissions for `project_root`, `ours_dir.parent()`,
/// `ours_dir`, and every discovered owned `.usda` layer without performing disk writes.
pub(super) fn check_writable_permission(
    project_root: &Path,
    ours_dir: &Path,
    owned_usda_layers: &[PathBuf],
    operation_label: &str,
) -> Result<(bool, Option<String>)> {
    if owned_usda_layers.is_empty() {
        return Ok((
            false,
            Some(format!(
                "Packaged .usdz or non-USDA model closure is read-only for {operation_label}."
            )),
        ));
    }
    if path_is_readonly(project_root)? {
        return Ok((
            false,
            Some(format!(
                "Project root directory is read-only; {operation_label} requires write permission."
            )),
        ));
    }
    if let Some(models_parent) = ours_dir.parent()
        && path_is_readonly(models_parent)?
    {
        return Ok((
            false,
            Some(format!(
                "Canonical Model imports parent directory is read-only; {operation_label} requires write permission."
            )),
        ));
    }
    if path_is_readonly(ours_dir)? {
        return Ok((
            false,
            Some(format!(
                "Canonical Model import directory is read-only; {operation_label} requires write permission."
            )),
        ));
    }
    for layer_path in owned_usda_layers {
        if path_is_readonly(layer_path)? {
            let rel = relative_posix_path(ours_dir, layer_path);
            return Ok((
                false,
                Some(format!(
                    "Canonical Model layer '{rel}' is read-only; {operation_label} requires write permission."
                )),
            ));
        }
        let mut cursor = layer_path.parent();
        while let Some(dir) = cursor {
            if dir == ours_dir {
                break;
            }
            if path_is_readonly(dir)? {
                let rel = relative_posix_path(ours_dir, dir);
                return Ok((
                    false,
                    Some(format!(
                        "Canonical Model directory '{rel}' is read-only; {operation_label} requires write permission."
                    )),
                ));
            }
            cursor = dir.parent();
        }
    }
    Ok((true, None))
}

fn path_is_readonly(path: &Path) -> Result<bool> {
    let meta = fs::metadata(path)
        .with_context(|| format!("inspect filesystem permissions for {}", path.display()))?;
    Ok(meta.permissions().readonly())
}

fn relative_posix_path(base: &Path, target: &Path) -> String {
    target
        .strip_prefix(base)
        .unwrap_or(target)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Maps owned `.usda` layer paths from `ours_dir` to matching paths inside `staged_dir`.
pub(super) fn mirror_owned_layer_paths(
    ours_dir: &Path,
    staged_dir: &Path,
    owned_usda_layers: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut staged = Vec::with_capacity(owned_usda_layers.len());
    for layer in owned_usda_layers {
        let rel = layer.strip_prefix(ours_dir).with_context(|| {
            format!(
                "owned layer '{}' is not under canonical closure '{}'",
                layer.display(),
                ours_dir.display()
            )
        })?;
        staged.push(staged_dir.join(rel));
    }
    Ok(staged)
}

/// Validates that the canonical Model wrapper opens, traverses, and composes
/// cleanly against a staged closure inside `transaction_dir`.
pub(super) fn validate_staged_model_wrapper(
    project_root: &Path,
    model_entry: &ModelManifestEntry,
    transaction_dir: &Path,
    operation_label: &str,
) -> std::result::Result<(), String> {
    let layout = ProjectStorageLayout::new(project_root);
    let existing_wrapper = layout.canonical_model_wrapper_path(model_entry);
    if !existing_wrapper.is_file() {
        return Ok(());
    }
    let staged_wrapper =
        ProjectStorageLayout::new(transaction_dir).canonical_model_wrapper_path(model_entry);
    let Some(wrapper_parent) = staged_wrapper.parent() else {
        return Err("Staged Model wrapper path has no parent directory.".to_owned());
    };
    fs::create_dir_all(wrapper_parent)
        .map_err(|err| format!("Failed to stage Model wrapper for validation: {err}"))?;
    fs::copy(&existing_wrapper, &staged_wrapper)
        .map_err(|err| format!("Failed to copy Model wrapper for validation: {err}"))?;
    let wrapper_str = staged_wrapper
        .to_str()
        .ok_or_else(|| "Staged Model wrapper path is not valid UTF-8.".to_owned())?;
    let stage = Stage::open(wrapper_str)
        .map_err(|err| format!("{operation_label} Model wrapper failed to open: {err}"))?;
    stage
        .traverse(PrimPredicate::ALL, |_| {})
        .map_err(|err| format!("{operation_label} Model wrapper traversal failed: {err}"))?;
    let errors = stage.composition_errors();
    if !errors.is_empty() {
        return Err(format!(
            "{operation_label} Model wrapper has composition errors: {errors:?}"
        ));
    }
    Ok(())
}

/// Revalidate that `ours_dir` is still a regular non-symlink directory whose
/// content fingerprint matches `expected_ours_fingerprint`.
pub(super) fn verify_closure_preimage(
    ours_dir: &Path,
    expected_ours_fingerprint: &str,
) -> std::result::Result<(), ClosurePublishError> {
    let metadata = match fs::symlink_metadata(ours_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClosurePublishError::PreimageConflict(
                "Local Model working-tree directory disappeared before publication.".to_owned(),
            ));
        }
        Err(error) => {
            return Err(ClosurePublishError::Filesystem(
                anyhow::Error::from(error).context("inspect canonical Model closure before swap"),
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ClosurePublishError::PreimageConflict(
            "Local Model working-tree directory changed type or became a symlink before publication."
                .to_owned(),
        ));
    }
    let current = closure_directory_fingerprint(ours_dir).map_err(|error| {
        ClosurePublishError::Filesystem(
            error.context("fingerprint canonical Model closure before swap"),
        )
    })?;
    if current != expected_ours_fingerprint {
        return Err(ClosurePublishError::PreimageConflict(
            "Local Model working-tree files changed externally before publication; refresh preview before applying."
                .to_owned(),
        ));
    }
    Ok(())
}

/// Revalidate that `project.json` is still a regular non-symlink file whose
/// BLAKE3 fingerprint matches `expected_manifest_fingerprint`.
pub(super) fn verify_manifest_preimage(
    project_root: &Path,
    expected_manifest_fingerprint: &str,
) -> std::result::Result<(), ClosurePublishError> {
    let manifest_file = manifest_path(project_root);
    let metadata = match fs::symlink_metadata(&manifest_file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClosurePublishError::PreimageConflict(
                "Project manifest disappeared before publication.".to_owned(),
            ));
        }
        Err(error) => {
            return Err(ClosurePublishError::Filesystem(
                anyhow::Error::from(error).context("inspect Project manifest before publish"),
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ClosurePublishError::PreimageConflict(
            "Project manifest changed type or became a symlink before publication.".to_owned(),
        ));
    }
    let bytes = fs::read(&manifest_file).map_err(|error| {
        ClosurePublishError::Filesystem(
            anyhow::Error::from(error).context("read Project manifest before publish"),
        )
    })?;
    let current = blake3::hash(&bytes).to_hex();
    if current.as_str() != expected_manifest_fingerprint {
        return Err(ClosurePublishError::PreimageConflict(
            "Project manifest changed externally before publication; refresh preview before applying."
                .to_owned(),
        ));
    }
    Ok(())
}

/// Revalidate `manifest_fingerprint` immediately before atomically replacing
/// `project.json`.
pub(super) fn publish_manifest_checked_atomic(
    project_root: &Path,
    manifest_candidate: &ProjectManifestV1,
    expected_manifest_fingerprint: &str,
    operation_label: &str,
) -> std::result::Result<(), ClosurePublishError> {
    verify_manifest_preimage(project_root, expected_manifest_fingerprint)?;
    ManifestStore::write_manifest_atomic(project_root, manifest_candidate).map_err(|error| {
        ClosurePublishError::Filesystem(error.context(format!(
            "publish updated Project manifest after {operation_label}"
        )))
    })
}

/// Atomically replaces `ours_dir` with `staged_dir` using `transaction_dir`
/// for preimage backup and automatic rollback on rename failure, after
/// revalidating `expected_ours_fingerprint` immediately before directory swap.
pub(super) fn swap_closure_directory_atomic(
    ours_dir: &Path,
    staged_dir: &Path,
    transaction_dir: &Path,
    expected_ours_fingerprint: &str,
) -> std::result::Result<(), ClosurePublishError> {
    verify_closure_preimage(ours_dir, expected_ours_fingerprint)?;
    let backup_ours_dir = transaction_dir.join("ours-backup");
    fs::rename(ours_dir, &backup_ours_dir).map_err(|error| {
        ClosurePublishError::Filesystem(
            anyhow::Error::from(error)
                .context("move existing canonical Model closure to transaction backup"),
        )
    })?;
    if let Err(error) = fs::rename(staged_dir, ours_dir) {
        if let Err(restore_err) = fs::rename(&backup_ours_dir, ours_dir) {
            return Err(ClosurePublishError::Filesystem(
                anyhow::Error::from(error).context(format!(
                    "publish staged Model closure and rollback failed: {restore_err}"
                )),
            ));
        }
        return Err(ClosurePublishError::Filesystem(
            anyhow::Error::from(error).context("publish staged Model closure"),
        ));
    }
    Ok(())
}

/// Atomically publishes a staged Model closure together with an updated
/// `project.json` manifest, revalidating expected closure and manifest
/// fingerprints immediately before directory swap and manifest rename and
/// rolling back `ours_dir` on any post-swap failure or conflict without
/// overwriting externally modified `project.json` bytes.
#[allow(clippy::too_many_arguments)]
pub(super) fn publish_closure_and_manifest_atomic(
    project_root: &Path,
    ours_dir: &Path,
    staged_dir: &Path,
    transaction_dir: &Path,
    manifest_candidate: &ProjectManifestV1,
    manifest_changed: bool,
    expected_ours_fingerprint: &str,
    expected_manifest_fingerprint: &str,
    operation_label: &str,
) -> std::result::Result<(), ClosurePublishError> {
    publish_closure_and_manifest_atomic_with_hook(
        project_root,
        ours_dir,
        staged_dir,
        transaction_dir,
        manifest_candidate,
        manifest_changed,
        expected_ours_fingerprint,
        expected_manifest_fingerprint,
        operation_label,
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_closure_and_manifest_atomic_with_hook<F: FnOnce()>(
    project_root: &Path,
    ours_dir: &Path,
    staged_dir: &Path,
    transaction_dir: &Path,
    manifest_candidate: &ProjectManifestV1,
    manifest_changed: bool,
    expected_ours_fingerprint: &str,
    expected_manifest_fingerprint: &str,
    operation_label: &str,
    after_swap: F,
) -> std::result::Result<(), ClosurePublishError> {
    // Cheap pre-flight check on `project.json` before moving `ours_dir`;
    // `swap_closure_directory_atomic` performs the single authoritative
    // closure fingerprint verification immediately before `fs::rename`.
    verify_manifest_preimage(project_root, expected_manifest_fingerprint)?;

    let backup_ours_dir = transaction_dir.join("ours-backup");
    let mut swapped_closure = false;

    let result = (|| -> std::result::Result<(), ClosurePublishError> {
        swap_closure_directory_atomic(
            ours_dir,
            staged_dir,
            transaction_dir,
            expected_ours_fingerprint,
        )?;
        swapped_closure = true;

        after_swap();

        if manifest_changed {
            publish_manifest_checked_atomic(
                project_root,
                manifest_candidate,
                expected_manifest_fingerprint,
                operation_label,
            )?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        let mut rollback_errors = Vec::new();
        if swapped_closure {
            if ours_dir.exists()
                && let Err(rm_err) = fs::remove_dir_all(ours_dir)
            {
                rollback_errors.push(format!("remove published closure: {rm_err}"));
            }
            if backup_ours_dir.exists()
                && let Err(restore_err) = fs::rename(&backup_ours_dir, ours_dir)
            {
                rollback_errors.push(format!("restore original closure: {restore_err}"));
            }
        }
        // `ManifestStore::write_manifest_atomic` is the final atomic step
        // inside the transaction and leaves `project.json` untouched on error,
        // so never overwrite an externally modified `project.json` during rollback.
        if !rollback_errors.is_empty() {
            let detail = match error {
                ClosurePublishError::PreimageConflict(reason) => anyhow::anyhow!(reason),
                ClosurePublishError::Filesystem(inner) => inner,
            };
            return Err(ClosurePublishError::Filesystem(detail.context(format!(
                "{operation_label} rollback incomplete: {}",
                rollback_errors.join("; ")
            ))));
        }
        return Err(error);
    }

    Ok(())
}

/// Enqueues transitive cache invalidation for `model_id`, `ProjectRoot`, and
/// all referencing Scenes after a canonical Model publication.
pub(super) fn enqueue_model_cache_invalidation(
    service: &mut ProjectApplicationService,
    project_root: &Path,
    model_id: ModelId,
    operation_label: &str,
) {
    let initial_targets = vec![
        ProjectCacheTarget::Model {
            id: model_id.to_string(),
        },
        ProjectCacheTarget::ProjectRoot,
    ];
    let expanded_targets =
        crate::cache::warming::expand_affected_targets(project_root, initial_targets);
    if let Err(error) = service
        .cache_warm
        .enqueue_targets_for_mutation(project_root, expanded_targets)
    {
        log::warn!("{operation_label} published; cache warm enqueue deferred: {error:#}");
    }
}

/// Best-effort transactional purge of stale derived semantic index and
/// comparison rows for `active_profile_id` (and `prior_profile_id` when
/// upgrading across distinct profile identifiers), leaving canonical snapshots,
/// unrelated profiles, and geometry caches untouched.
pub(super) fn purge_stale_profile_cache(
    project_root: &Path,
    prior_profile_id: Option<&str>,
    active_profile_id: &str,
    active_profile_hash: HashDigest,
    operation_label: &str,
) {
    let db_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    if let Err(error) = purge_stale_profile_derived_entries_blocking(
        &db_path,
        active_profile_id,
        active_profile_hash,
    ) {
        log::warn!(
            "{operation_label} published; stale profile semantic cache purge deferred: {error:#}"
        );
    }
    if let Some(prior_id) = prior_profile_id
        && prior_id != active_profile_id
        && let Err(error) =
            purge_stale_profile_derived_entries_blocking(&db_path, prior_id, active_profile_hash)
    {
        log::warn!(
            "{operation_label} published; prior profile '{prior_id}' semantic cache purge deferred: {error:#}"
        );
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/models/closure_staging_tests.rs"]
mod tests;
