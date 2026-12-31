//! Authoritative local persistence for the working USD stage.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use usd_bevy::LiveStage;
use uuid::Uuid;
use viewport_protocol::EditorOperation;

use super::super::helpers::{emit_editor_completed, reject};
use super::super::state::EditorHistories;
use crate::api::ViewportEventOutbox;
use crate::cache::{
    ProjectCacheTarget, hydration::ActiveProjectCacheContext, warming::ProjectCacheWarmQueue,
};
use crate::project::scene::timeline::{
    CanonicalPreimageConflict, capture_canonical_file_digest, publish_staged_file_atomic_checked,
    sync_file_durable, verify_canonical_file_preimage,
};
use crate::project::{catalog::manifest_store::ManifestStore, storage::ProjectStorageLayout};
use crate::viewport::stage::SceneCacheOwnershipContext;

pub(super) fn save_stage_as(
    request_id: String,
    outbox: &mut ViewportEventOutbox,
    histories: &mut EditorHistories,
    stage: Option<&LiveStage>,
    filename: &str,
    active_project_cache: Option<&ActiveProjectCacheContext>,
    scene_cache_owner: Option<&SceneCacheOwnershipContext>,
    cache_warm: &ProjectCacheWarmQueue,
) {
    let Some(stage) = stage else {
        reject(outbox, request_id, "stage is not loaded".to_owned());
        return;
    };
    persist(
        request_id,
        outbox,
        histories,
        stage,
        filename,
        EditorOperation::SaveStageAs,
        active_project_cache,
        scene_cache_owner,
        cache_warm,
    );
}
pub(in crate::api::bridge) fn save_current_stage(
    request_id: String,
    outbox: &mut ViewportEventOutbox,
    histories: &mut EditorHistories,
    stage: Option<&LiveStage>,
    path: Option<&Path>,
    active_project_cache: Option<&ActiveProjectCacheContext>,
    scene_cache_owner: Option<&SceneCacheOwnershipContext>,
    cache_warm: &ProjectCacheWarmQueue,
) {
    let Some(stage) = stage else {
        reject(outbox, request_id, "stage is not loaded".to_owned());
        return;
    };
    let Some(path) = path else {
        reject(
            outbox,
            request_id,
            "current stage has no local save path".to_owned(),
        );
        return;
    };
    let filename = path.to_string_lossy();
    persist(
        request_id,
        outbox,
        histories,
        stage,
        &filename,
        EditorOperation::SaveStage,
        active_project_cache,
        scene_cache_owner,
        cache_warm,
    );
}

fn persist(
    request_id: String,
    outbox: &mut ViewportEventOutbox,
    histories: &mut EditorHistories,
    stage: &LiveStage,
    filename: &str,
    operation: EditorOperation,
    active_project_cache: Option<&ActiveProjectCacheContext>,
    scene_cache_owner: Option<&SceneCacheOwnershipContext>,
    cache_warm: &ProjectCacheWarmQueue,
) {
    if !stage.try_freeze_authoring() {
        reject(
            outbox,
            request_id,
            "the active document is already leased for publication".to_owned(),
        );
        return;
    }
    let written = persist_with_owned_timelines(
        stage,
        filename,
        &operation,
        active_project_cache,
        scene_cache_owner,
        cache_warm,
    );
    stage.unfreeze_authoring();
    if let Err(error) = written {
        // Leave `histories.is_dirty` and undo history intact on any write error.
        reject(outbox, request_id, error.to_string());
        return;
    }
    // Managed saves may already have installed a qualified notice baseline.
    // Standalone saves invalidate the prior incremental interval rather than
    // invent a qualified baseline. External SaveStageAs leaves canonical
    // working-file changes intact.
    if matches!(operation, EditorOperation::SaveStage)
        && !stage.snapshot_persisted_changes().is_empty()
    {
        stage.complete_persisted_save(None);
    }
    histories.mark_saved();
    emit_editor_completed(outbox, request_id, operation, Vec::new(), histories);
}

/// Also consult the existing editor history: not every dirty change has a notice.
pub(crate) fn owner_document_is_dirty(world: &bevy::prelude::World) -> bool {
    world
        .get_resource::<EditorHistories>()
        .is_some_and(|history| history.is_dirty)
}

/// Mark the active owner document as saved after an authoritative commit
/// transaction persisted its edited root layer to disk.
pub(crate) fn mark_owner_document_saved(world: &mut bevy::prelude::World) {
    let was_dirty = owner_document_is_dirty(world)
        || world
            .get_non_send::<LiveStage>()
            .is_some_and(|live| !live.snapshot_persisted_changes().is_empty());
    let candidate_path = world
        .get_resource::<crate::viewport::stage::StageHandle>()
        .filter(|handle| handle.error.is_none())
        .map(|handle| handle.path.clone());
    if let Some(live) = world.get_non_send::<LiveStage>() {
        if was_dirty {
            let baseline_path = live
                .canonical_root_baseline()
                .map(|(path, _)| path)
                .or_else(|| live.opened_source_path())
                .or(candidate_path);
            if let Some(path) = baseline_path
                && let Ok(canonical_path) = fs::canonicalize(&path)
                && let Ok(digest) = capture_canonical_file_digest(&canonical_path)
            {
                live.record_canonical_root_baseline(canonical_path, digest);
            }
        }
        if !live.snapshot_persisted_changes().is_empty() {
            live.complete_persisted_save(None);
        }
    }
    if let Some(mut history) = world.get_resource_mut::<EditorHistories>() {
        history.mark_saved();
    }
}

/// Independent editor-history revision qualifies document decision stamps.
pub(crate) fn owner_document_revision(world: &bevy::prelude::World) -> u64 {
    world
        .get_resource::<EditorHistories>()
        .map_or(0, |history| history.decision_revision)
}

/// Reuse the canonical save implementation on the original document owner.
/// No application schedule, rendering or client-supplied path is involved.
/// The caller must fence ordinary writes and reconcile accepted operations.
pub(crate) fn save_owner_document(
    world: &mut bevy::prelude::World,
    cache_warm: &ProjectCacheWarmQueue,
) -> Result<()> {
    let stage = world
        .get_non_send::<LiveStage>()
        .ok_or_else(|| anyhow::anyhow!("No active document"))?;
    let handle = world
        .get_resource::<crate::viewport::stage::StageHandle>()
        .filter(|handle| handle.error.is_none())
        .ok_or_else(|| anyhow::anyhow!("Active document has no verified save path"))?;
    let filename = handle
        .path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Active document path is not representable as UTF-8"))?;
    anyhow::ensure!(
        stage.try_freeze_authoring(),
        "Document is already leased for publication"
    );
    let result = persist_with_owned_timelines(
        stage,
        filename,
        &EditorOperation::SaveStage,
        world.get_resource::<ActiveProjectCacheContext>(),
        world.get_resource::<SceneCacheOwnershipContext>(),
        cache_warm,
    );
    stage.unfreeze_authoring();
    result?;
    // Managed saves may already have installed a qualified notice baseline.
    // Standalone saves invalidate the prior incremental interval rather than
    // invent a qualified baseline. This is only after successful persistence.
    if !stage.snapshot_persisted_changes().is_empty() {
        stage.complete_persisted_save(None);
    }
    if let Some(mut history) = world.get_resource_mut::<EditorHistories>() {
        history.mark_saved();
    }
    Ok(())
}

fn persist_with_owned_timelines(
    stage: &LiveStage,
    filename: &str,
    operation: &EditorOperation,
    active_project_cache: Option<&ActiveProjectCacheContext>,
    scene_cache_owner: Option<&SceneCacheOwnershipContext>,
    cache_warm: &ProjectCacheWarmQueue,
) -> Result<()> {
    let destination = Path::new(filename);
    let (project_root, expected_scene_id) = if let Some(owner) = scene_cache_owner {
        (owner.project_root.clone(), Some(owner.scene_id.clone()))
    } else if let Some(context) = active_project_cache {
        (context.project_root.clone(), None)
    } else {
        // Any write error or canonical conflict propagates so callers unfreeze
        // authoring without calling `complete_persisted_save` or `history.mark_saved()`.
        return save_standalone_checked(stage, destination, operation);
    };
    let canonical_root = fs::canonicalize(&project_root)?;
    let lexical_destination = normalize_lexical_absolute(destination)?;
    let origin = identify_project_origin(&lexical_destination, &canonical_root)?;
    let canonical_destination = match fs::canonicalize(destination) {
        Ok(path) => path,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(operation, EditorOperation::SaveStageAs) =>
        {
            // Resolve the existing directory even for a new external export.
            // Reject dangling symlinks and never recreate a missing managed layer.
            anyhow::ensure!(
                fs::symlink_metadata(destination)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "unresolved save destination is not a new ordinary file"
            );
            let parent = destination
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::canonicalize(parent)?.join(
                destination
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("save destination has no filename"))?,
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CanonicalPreimageConflict {
                path: destination.to_path_buf(),
                detail: "expected canonical file is missing on disk".to_owned(),
            }
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let canonical_parent = fs::canonicalize(parent)?;
    let inside_resolved = canonical_destination.starts_with(&canonical_root);
    let inside_canonical_parent = canonical_parent.starts_with(&canonical_root);
    anyhow::ensure!(
        !(matches!(origin, SaveOrigin::ProjectOrigin) && !inside_resolved)
            && (!inside_canonical_parent || inside_resolved),
        "Project save destination escapes its canonical directory"
    );
    if !inside_resolved {
        anyhow::ensure!(
            matches!(operation, EditorOperation::SaveStageAs) || expected_scene_id.is_none(),
            "managed Scene Save must target its canonical Project layer"
        );
        return save_standalone_checked(stage, destination, operation);
    }
    let manifest = ManifestStore::read_validated(&project_root)?;
    let layout = ProjectStorageLayout::new(&project_root);
    let scene = manifest
        .scenes()
        .iter()
        .find(|scene| {
            let path = layout.readable_scene_path(manifest.raw(), scene);
            expected_scene_id
                .as_ref()
                .is_none_or(|expected| expected == &scene.id)
                && fs::canonicalize(path).is_ok_and(|path| path == canonical_destination)
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unverified or missing managed Scene save destination: {}",
                destination.display()
            )
        })?;
    let readable_scene_path = layout.readable_scene_path(manifest.raw(), scene);
    // Mandatory canonical conflict detection is strictly independent of
    // optional cache-delta baseline state.
    let expected_preimage_digest = resolve_managed_scene_baseline(stage, &canonical_destination)?;
    verify_canonical_file_preimage(&readable_scene_path, expected_preimage_digest)?;
    let delta_base =
        crate::cache::changes::capture_scene_delta_base(&project_root, scene.id, stage);
    let closure_verification = if delta_base.is_some() {
        crate::project::scene::timeline::LiveClosureVerification::NonRootVerified
    } else {
        crate::project::scene::timeline::LiveClosureVerification::Unverified
    };
    let updated = crate::project::scene::timeline::save_scene_with_timelines_atomic_with_live(
        stage,
        &project_root,
        manifest.raw(),
        scene.id,
        &readable_scene_path,
        expected_preimage_digest,
        closure_verification,
    )?;
    // Refresh the cache-independent canonical root baseline ONLY after
    // verified canonical persistence succeeds.
    let new_digest = capture_canonical_file_digest(&canonical_destination)?;
    stage.record_canonical_root_baseline(canonical_destination, new_digest);
    // A failed canonical save returns above without clearing the notice chain.
    // Capture the actual persisted result, including generated timeline changes
    // and precomputed post-save revision identities.
    let qualification = crate::cache::changes::complete_scene_delta_save(
        &project_root,
        scene.id,
        stage,
        delta_base,
    );
    let mut initial_targets: Vec<ProjectCacheTarget> = updated
        .into_iter()
        .map(|id| ProjectCacheTarget::Scene { id: id.to_string() })
        .collect();
    initial_targets.push(ProjectCacheTarget::Scene {
        id: scene.id.to_string(),
    });
    let cache_targets =
        crate::cache::warming::expand_affected_targets(&project_root, initial_targets);
    let mut delta_hints = std::collections::HashMap::new();
    let saved_target = ProjectCacheTarget::Scene {
        id: scene.id.to_string(),
    };
    if let Some(hint) = qualification.delta_hint {
        delta_hints.insert(saved_target.key(), hint);
    }
    if !cache_warm
        .enqueue_targets_for_mutation_with_hints_and_identities(
            &project_root,
            cache_targets,
            delta_hints,
            qualification.precomputed_identities,
        )
        .unwrap_or_else(|error| {
            log::warn!("canonical Scene saved but cache admission failed: {error:#}");
            false
        })
    {
        log::warn!(
            "saved canonical Project Scene {} but derived-cache warm admission was unavailable",
            scene.id
        );
    }
    Ok(())
}

struct TempFileCleanup(PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn canonicalize_or_normalize_parent(path: &Path) -> Result<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Ok(canonical);
    }
    if let Some(file_name) = path.file_name() {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Ok(canonical_parent) = fs::canonicalize(parent) {
            return Ok(canonical_parent.join(file_name));
        }
    }
    normalize_lexical_absolute(path)
}

fn same_canonical_target(baseline_path: &Path, destination: &Path) -> bool {
    canonicalize_or_normalize_parent(baseline_path)
        .ok()
        .zip(canonicalize_or_normalize_parent(destination).ok())
        .is_some_and(|(left, right)| left == right)
}

fn resolve_managed_scene_baseline(
    stage: &LiveStage,
    canonical_destination: &Path,
) -> Result<[u8; 32]> {
    let Some((baseline_path, expected_digest)) = stage.canonical_root_baseline() else {
        return Err(CanonicalPreimageConflict {
            path: canonical_destination.to_path_buf(),
            detail: "active stage has no verified canonical file baseline".to_owned(),
        }
        .into());
    };
    if !same_canonical_target(&baseline_path, canonical_destination) {
        return Err(CanonicalPreimageConflict {
            path: canonical_destination.to_path_buf(),
            detail: "active stage baseline does not match the target canonical layer".to_owned(),
        }
        .into());
    }
    Ok(expected_digest)
}

fn sibling_save_temp_path(destination: &Path) -> PathBuf {
    let stem = destination
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("stage");
    let extension = destination
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .unwrap_or("usda");
    destination.with_file_name(format!(".{stem}.save-{}.{extension}", Uuid::new_v4()))
}

fn save_standalone_checked(
    stage: &LiveStage,
    destination: &Path,
    operation: &EditorOperation,
) -> Result<()> {
    match stage.canonical_root_baseline() {
        Some((baseline_path, expected_digest))
            if same_canonical_target(&baseline_path, destination) =>
        {
            verify_canonical_file_preimage(destination, expected_digest)?;
            let temp_path = sibling_save_temp_path(destination);
            let _cleanup = TempFileCleanup(temp_path.clone());
            usd_bevy::authoring::save_stage_as(&stage.stage, temp_path.to_string_lossy().as_ref())?;
            let new_digest =
                publish_staged_file_atomic_checked(&temp_path, destination, expected_digest)?;
            let canonical_dest =
                fs::canonicalize(destination).unwrap_or_else(|_| destination.to_path_buf());
            stage.record_canonical_root_baseline(canonical_dest, new_digest);
            Ok(())
        }
        Some(_) => {
            if matches!(operation, EditorOperation::SaveStageAs) {
                return usd_bevy::authoring::save_stage_as(
                    &stage.stage,
                    destination.to_string_lossy().as_ref(),
                );
            }
            Err(CanonicalPreimageConflict {
                path: destination.to_path_buf(),
                detail: "active stage baseline does not match the save destination".to_owned(),
            }
            .into())
        }
        None => {
            if matches!(operation, EditorOperation::SaveStageAs) {
                return usd_bevy::authoring::save_stage_as(
                    &stage.stage,
                    destination.to_string_lossy().as_ref(),
                );
            }
            if fs::symlink_metadata(destination).is_ok() {
                return Err(CanonicalPreimageConflict {
                    path: destination.to_path_buf(),
                    detail: "destination already exists on disk and active stage has no verified canonical baseline".to_owned(),
                }
                .into());
            }
            let temp_path = sibling_save_temp_path(destination);
            let _cleanup = TempFileCleanup(temp_path.clone());
            usd_bevy::authoring::save_stage_as(&stage.stage, temp_path.to_string_lossy().as_ref())?;
            sync_file_durable(&temp_path)?;
            let new_digest = capture_canonical_file_digest(&temp_path)?;
            if fs::symlink_metadata(destination).is_ok() {
                return Err(CanonicalPreimageConflict {
                    path: destination.to_path_buf(),
                    detail: "destination appeared on disk before initial save completed".to_owned(),
                }
                .into());
            }
            fs::rename(&temp_path, destination)
                .with_context(|| format!("publish initial stage save {}", destination.display()))?;
            if let Some(parent) = destination.parent()
                && let Ok(directory) = fs::File::open(parent)
            {
                let _ = directory.sync_all();
            }
            let canonical_dest =
                fs::canonicalize(destination).unwrap_or_else(|_| destination.to_path_buf());
            stage.record_canonical_root_baseline(canonical_dest, new_digest);
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveOrigin {
    ProjectOrigin,
    VerifiedExternalOrigin,
}

/// Determine whether any existing ancestor of the normalized user-supplied path
/// resolves via OS filesystem identity to `canonical_root` (or a subdirectory
/// thereof). Avoids casing heuristics so equivalent non-ASCII root spellings on
/// case-insensitive filesystems and distinct case-sensitive directories are both
/// classified accurately by the OS. Fails closed on non-`NotFound` errors.
fn identify_project_origin(
    lexical_destination: &Path,
    canonical_root: &Path,
) -> Result<SaveOrigin> {
    for ancestor in lexical_destination.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(canonical_ancestor) => {
                if canonical_ancestor == canonical_root
                    || canonical_ancestor.starts_with(canonical_root)
                {
                    return Ok(SaveOrigin::ProjectOrigin);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).map_err(|err| {
                    anyhow::anyhow!(
                        "unable to qualify save destination ancestor {}: {err}",
                        ancestor.display()
                    )
                });
            }
        }
    }
    Ok(SaveOrigin::VerifiedExternalOrigin)
}

/// Normalize a user-supplied path into an absolute lexical path (anchoring
/// relative paths to `current_dir` and folding `.`/`..`) without following
/// filesystem symlinks or Windows directory junctions.
fn normalize_lexical_absolute(path: &Path) -> Result<std::path::PathBuf> {
    use std::path::{Component, PathBuf};
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => {
                normalized.push(prefix.as_os_str());
            }
            Component::RootDir => {
                normalized.push(component.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    normalized.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(segment) => {
                normalized.push(segment);
                normal_depth += 1;
            }
        }
    }
    Ok(normalized)
}
