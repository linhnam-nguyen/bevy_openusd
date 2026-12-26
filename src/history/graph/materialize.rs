//! Read-only isolated historical commit and live-overlaid working-tree
//! materialization and OpenUSD stage validation.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use openusd::usd::{PrimPredicate, Stage};
use project_protocol::{RevisionComparisonTarget, WorkingTreeState};
use tempfile::TempDir;
use usd_git::{GitRepository, Repository, RevisionId};
use usd_model::{HashDigest, SourceDocumentScope};
use usd_project::{ProjectId, ProjectRoot, SceneId, ValidatedProjectManifest};

use crate::history::commit::scope_paths::is_excluded;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::compute_portable_stage_source_proof_hash;

use super::{CommitHistoryError, WorkingTreeInspection, check_cancelled};

pub(super) struct OpenedRevisionStage {
    _temp_dir: Option<TempDir>,
    pub(super) stage_root: PathBuf,
    pub(super) stage: Stage,
    pub(super) source_scope: SourceDocumentScope,
    pub(super) scene_id: Option<SceneId>,
    pub(super) revision_id: String,
    pub(super) is_dirty_working: bool,
    pub(super) source_proof_hash: HashDigest,
}

pub(super) enum PreparedEndpoint {
    Stage(Box<OpenedRevisionStage>),
    Empty {
        revision_id: String,
        is_dirty_working: bool,
    },
}

/// Materializes and opens a comparison endpoint in strict read-only isolation.
///
/// Historical commits are materialized into a private temporary directory.
/// Working-tree endpoints with unsaved live edits copy non-excluded files into
/// a private temporary directory and overlay the live scene bytes there, never
/// mutating the repository working tree on disk.
pub(super) fn prepare_endpoint(
    repository: &Repository,
    project_root: &Path,
    project_id: ProjectId,
    target: &RevisionComparisonTarget,
    live_head_commit_id: Option<&str>,
    working_tree: Option<&WorkingTreeInspection>,
    cancelled: &AtomicBool,
) -> Result<PreparedEndpoint, CommitHistoryError> {
    check_cancelled(cancelled)?;
    match target {
        RevisionComparisonTarget::Empty => Ok(PreparedEndpoint::Empty {
            revision_id: "empty".to_owned(),
            is_dirty_working: false,
        }),
        RevisionComparisonTarget::Commit { commit_id } => {
            prepare_commit_endpoint(repository, project_id, commit_id, cancelled)
        }
        RevisionComparisonTarget::WorkingTree { .. } => prepare_working_tree_endpoint(
            project_root,
            project_id,
            live_head_commit_id,
            working_tree,
            cancelled,
        ),
    }
}

fn prepare_commit_endpoint(
    repository: &Repository,
    project_id: ProjectId,
    commit_id: &str,
    cancelled: &AtomicBool,
) -> Result<PreparedEndpoint, CommitHistoryError> {
    let temp_dir = tempfile::tempdir().map_err(|error| {
        log::warn!("[commit-graph] failed to create materialization tempdir: {error}");
        CommitHistoryError::Failed(
            "Unable to allocate isolated staging directory for historical revision.".to_owned(),
        )
    })?;
    repository
        .materialize_revision(&RevisionId::new(commit_id.to_owned()), temp_dir.path())
        .map_err(|error| {
            log::warn!("[commit-graph] failed to materialize commit {commit_id}: {error}");
            CommitHistoryError::Unavailable(
                "Historical revision could not be materialized from Git.".to_owned(),
            )
        })?;
    check_cancelled(cancelled)?;

    let stage_root = temp_dir.path().to_path_buf();
    let manifest = read_and_verify_manifest(&stage_root, project_id, "Historical revision")?;
    open_revision_stage(
        Some(temp_dir),
        stage_root,
        &manifest,
        format!("git:{commit_id}"),
        false,
        "Historical revision",
    )
}

fn prepare_working_tree_endpoint(
    project_root: &Path,
    project_id: ProjectId,
    live_head_commit_id: Option<&str>,
    working_tree: Option<&WorkingTreeInspection>,
    cancelled: &AtomicBool,
) -> Result<PreparedEndpoint, CommitHistoryError> {
    let working_tree = working_tree.ok_or_else(|| {
        CommitHistoryError::Unavailable("Working tree state is unavailable.".to_owned())
    })?;
    if working_tree.live_state_unavailable {
        return Err(CommitHistoryError::Unavailable(
            "Live authoring state is currently unavailable.".to_owned(),
        ));
    }
    if working_tree.persistence.state == WorkingTreeState::Conflicted {
        return Err(CommitHistoryError::Unavailable(
            "Repository index contains unresolved merge conflicts.".to_owned(),
        ));
    }

    let head_label = live_head_commit_id.unwrap_or("unborn");
    if let Some(live) = working_tree
        .live_summary
        .as_ref()
        .filter(|summary| summary.has_unsaved_edits)
    {
        let root_layer = live.root_layer.as_deref().ok_or_else(|| {
            CommitHistoryError::Unavailable(
                "Unsaved live scene snapshot is unavailable.".to_owned(),
            )
        })?;
        let temp_dir = tempfile::tempdir().map_err(|error| {
            log::warn!("[commit-graph] failed to create live-overlay tempdir: {error}");
            CommitHistoryError::Failed(
                "Unable to allocate isolated staging directory for live working tree.".to_owned(),
            )
        })?;
        copy_non_excluded_tree(project_root, temp_dir.path(), cancelled)?;
        check_cancelled(cancelled)?;

        let stage_root = temp_dir.path().to_path_buf();
        let manifest = read_and_verify_manifest(&stage_root, project_id, "Working tree")?;
        let live_scene = manifest.scene(live.scene_id).ok_or_else(|| {
            CommitHistoryError::Unavailable(
                "Unsaved live scene is not registered in the project manifest.".to_owned(),
            )
        })?;
        let overlay_path =
            ProjectStorageLayout::new(&stage_root).readable_scene_path(manifest.raw(), live_scene);
        if let Some(parent) = overlay_path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                log::warn!("[commit-graph] failed to prepare live-overlay directory: {error}");
                CommitHistoryError::Failed(
                    "Unable to prepare isolated live scene overlay.".to_owned(),
                )
            })?;
        }
        fs::write(&overlay_path, root_layer).map_err(|error| {
            log::warn!("[commit-graph] failed to write live scene overlay: {error}");
            CommitHistoryError::Failed("Unable to write isolated live scene overlay.".to_owned())
        })?;

        let revision_id = format!(
            "working:{head_label}:live:{}:{}",
            live.scene_id, live.live_revision.0
        );
        return open_revision_stage(
            Some(temp_dir),
            stage_root,
            &manifest,
            revision_id,
            true,
            "Working tree",
        );
    }

    let manifest = read_and_verify_manifest(project_root, project_id, "Working tree")?;
    let dirty = working_tree.has_disk_changes();
    let revision_id = if dirty {
        format!("working:{head_label}:dirty")
    } else if let Some(head) = live_head_commit_id {
        format!("git:{head}")
    } else {
        "working:unborn:clean".to_owned()
    };
    open_revision_stage(
        None,
        project_root.to_path_buf(),
        &manifest,
        revision_id,
        dirty,
        "Working tree",
    )
}

fn read_and_verify_manifest(
    root: &Path,
    project_id: ProjectId,
    label: &str,
) -> Result<ValidatedProjectManifest, CommitHistoryError> {
    let manifest = ManifestStore::read_validated(root).map_err(|error| {
        log::warn!("[commit-graph] {label} manifest validation failed: {error:#}");
        CommitHistoryError::Unavailable(format!("{label} is missing a valid project manifest."))
    })?;
    if manifest.raw().project_id != project_id {
        return Err(CommitHistoryError::Unavailable(format!(
            "{label} manifest does not match the requested project."
        )));
    }
    Ok(manifest)
}

fn open_revision_stage(
    temp_dir: Option<TempDir>,
    stage_root: PathBuf,
    manifest: &ValidatedProjectManifest,
    revision_id: String,
    is_dirty_working: bool,
    label: &str,
) -> Result<PreparedEndpoint, CommitHistoryError> {
    let layout = ProjectStorageLayout::new(&stage_root);
    let (stage_path, source_scope, scene_id) = match manifest.raw().root {
        ProjectRoot::Empty => {
            return Ok(PreparedEndpoint::Empty {
                revision_id,
                is_dirty_working,
            });
        }
        ProjectRoot::Scene(scene_id) => {
            let scene = manifest.scene(scene_id).ok_or_else(|| {
                CommitHistoryError::Unavailable(format!(
                    "{label} manifest references a missing root scene."
                ))
            })?;
            let path = layout.readable_scene_path(manifest.raw(), scene);
            let scope =
                SourceDocumentScope::try_new(format!("scene:{scene_id}")).map_err(|_| {
                    CommitHistoryError::Failed("Unable to construct scene source scope.".to_owned())
                })?;
            (path, scope, Some(scene_id))
        }
        ProjectRoot::Model(model_id) => {
            let model = manifest.model(model_id).ok_or_else(|| {
                CommitHistoryError::Unavailable(format!(
                    "{label} manifest references a missing root model."
                ))
            })?;
            let canonical = layout.canonical_model_wrapper_path(model);
            let path = if canonical.is_file() || layout.canonical_manifest_present() {
                canonical
            } else {
                layout.legacy_model_wrapper_path(model.id)
            };
            let scope =
                SourceDocumentScope::try_new(format!("model:{model_id}")).map_err(|_| {
                    CommitHistoryError::Failed("Unable to construct model source scope.".to_owned())
                })?;
            (path, scope, None)
        }
    };

    if !stage_path.is_file() {
        return Err(CommitHistoryError::Unavailable(format!(
            "{label} USD stage file is missing."
        )));
    }

    let path_str = stage_path.to_string_lossy().into_owned();
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&path_str)
        .map_err(|error| {
            log::warn!("[commit-graph] failed to open USD stage for {revision_id}: {error:#}");
            CommitHistoryError::Unavailable(format!("{label} USD stage could not be opened."))
        })?;
    stage
        .traverse(PrimPredicate::ALL, |path| {
            if let Ok(prim) = stage.prim(path) {
                let _ = prim.prim_index().graph();
            }
        })
        .map_err(|error| {
            log::warn!("[commit-graph] stage traversal failed for {revision_id}: {error:#}");
            CommitHistoryError::Unavailable(format!("{label} USD stage failed to compose cleanly."))
        })?;
    if !stage.composition_errors().is_empty() {
        log::warn!(
            "[commit-graph] stage composition errors for {revision_id}: count={}",
            stage.composition_errors().len()
        );
        return Err(CommitHistoryError::Unavailable(format!(
            "{label} USD stage contains unresolved composition errors."
        )));
    }

    let source_proof_hash = compute_portable_stage_source_proof_hash(
        &stage_path,
        Some(&stage_root),
    )
    .map_err(|error| {
        log::warn!(
            "[commit-graph] portable source closure hash failed for {revision_id}: {error:#}"
        );
        CommitHistoryError::Unavailable(format!(
            "{label} USD stage dependency closure is incomplete or unreadable."
        ))
    })?;

    Ok(PreparedEndpoint::Stage(Box::new(OpenedRevisionStage {
        _temp_dir: temp_dir,
        stage_root,
        stage,
        source_scope,
        scene_id,
        revision_id,
        is_dirty_working,
        source_proof_hash,
    })))
}

struct TreeCopyContext<'a> {
    project_root: &'a Path,
    canonical_root: PathBuf,
    destination: &'a Path,
    active_dirs: HashSet<PathBuf>,
    cancelled: &'a AtomicBool,
}

fn copy_non_excluded_tree(
    project_root: &Path,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<(), CommitHistoryError> {
    let canonical_root = fs::canonicalize(project_root).map_err(|error| {
        log::warn!("[commit-graph] failed to canonicalize project root for copy: {error}");
        CommitHistoryError::Unavailable("Project directory is unavailable.".to_owned())
    })?;
    let mut active_dirs = HashSet::new();
    active_dirs.insert(canonical_root.clone());
    let mut context = TreeCopyContext {
        project_root,
        canonical_root,
        destination,
        active_dirs,
        cancelled,
    };
    copy_directory_recursive(&mut context, Path::new(""))
}

fn copy_directory_recursive(
    ctx: &mut TreeCopyContext<'_>,
    relative: &Path,
) -> Result<(), CommitHistoryError> {
    check_cancelled(ctx.cancelled)?;
    if !relative.as_os_str().is_empty() && is_excluded(relative) {
        return Ok(());
    }

    let source = if relative.as_os_str().is_empty() {
        ctx.project_root.to_path_buf()
    } else {
        ctx.project_root.join(relative)
    };
    let metadata = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            log::warn!("[commit-graph] failed to stat working-tree entry: {error}");
            return Err(CommitHistoryError::Unavailable(
                "Working tree contains an unreadable entry.".to_owned(),
            ));
        }
    };

    if metadata.file_type().is_symlink() {
        let canonical_target = fs::canonicalize(&source).map_err(|error| {
            log::warn!("[commit-graph] broken symlink in working tree: {error}");
            CommitHistoryError::Unavailable(
                "Working tree contains a broken or unreadable symlink.".to_owned(),
            )
        })?;
        if !canonical_target.starts_with(&ctx.canonical_root) {
            return Err(CommitHistoryError::Unavailable(
                "Working tree contains a symlink outside the project root.".to_owned(),
            ));
        }
        if canonical_target.is_dir() {
            if !ctx.active_dirs.insert(canonical_target.clone()) {
                return Err(CommitHistoryError::Unavailable(
                    "Working tree contains a directory symlink cycle.".to_owned(),
                ));
            }
            create_staging_dir(&ctx.destination.join(relative))?;
            let result = copy_dir_children(ctx, &source, relative);
            ctx.active_dirs.remove(&canonical_target);
            return result;
        }
        if canonical_target.is_file() {
            return copy_file_to_destination(&canonical_target, &ctx.destination.join(relative));
        }
        return Ok(());
    }

    if metadata.is_dir() {
        if !relative.as_os_str().is_empty() {
            create_staging_dir(&ctx.destination.join(relative))?;
        }
        return copy_dir_children(ctx, &source, relative);
    }

    if metadata.is_file() && !relative.as_os_str().is_empty() {
        return copy_file_to_destination(&source, &ctx.destination.join(relative));
    }

    Ok(())
}

fn copy_dir_children(
    ctx: &mut TreeCopyContext<'_>,
    source_dir: &Path,
    relative: &Path,
) -> Result<(), CommitHistoryError> {
    let entries = fs::read_dir(source_dir).map_err(|error| {
        log::warn!("[commit-graph] failed to read working-tree directory: {error}");
        CommitHistoryError::Unavailable("Working tree directory is unreadable.".to_owned())
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            log::warn!("[commit-graph] failed to enumerate working-tree directory: {error}");
            CommitHistoryError::Unavailable(
                "Working tree directory entry is unreadable.".to_owned(),
            )
        })?;
        copy_directory_recursive(ctx, &relative.join(entry.file_name()))?;
    }
    Ok(())
}

fn create_staging_dir(dir: &Path) -> Result<(), CommitHistoryError> {
    fs::create_dir_all(dir).map_err(|error| {
        log::warn!("[commit-graph] failed to create staging directory: {error}");
        CommitHistoryError::Failed("Unable to copy working tree directory.".to_owned())
    })
}

fn copy_file_to_destination(source: &Path, destination: &Path) -> Result<(), CommitHistoryError> {
    if let Some(parent) = destination.parent() {
        create_staging_dir(parent)?;
    }
    fs::copy(source, destination).map_err(|error| {
        log::warn!("[commit-graph] failed to copy working-tree file: {error}");
        CommitHistoryError::Failed("Unable to copy working tree file.".to_owned())
    })?;
    Ok(())
}
