//! Candidate file enumeration, closure traversal, and unborn-tree expansion
//! for node-scoped commit resolution.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use project_protocol::{
    CommitScopeChangeStatus, CommitScopeConflict, CommitScopeExpansionReason, CommitScopeFileKind,
    ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::{GitRepository, Repository, TreeEntrySnapshot};
use usd_project::{
    ModelId, ProjectRoot, SceneId, SceneMember, SceneMemberTarget, ValidatedProjectManifest,
};

use super::scope_paths::{
    MANIFEST_RELATIVE_PATH, collect_directory_relative_paths, is_excluded, relative_slash_path,
    walk_non_excluded_files,
};
use crate::project::storage::ProjectStorageLayout;

pub(super) struct ScopeResolutionContext<'a> {
    pub(super) project_root: &'a Path,
    pub(super) manifest: &'a ValidatedProjectManifest,
    pub(super) layout: &'a ProjectStorageLayout,
    pub(super) repository: &'a Repository,
    pub(super) head_tree: &'a BTreeMap<String, TreeEntrySnapshot>,
    pub(super) dirty_paths: &'a BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub(super) struct CandidateFile {
    pub(super) kind: CommitScopeFileKind,
    pub(super) status: CommitScopeChangeStatus,
    pub(super) requires_auto_save: bool,
    pub(super) expanded_from_selection: bool,
    pub(super) expansion_reason: Option<CommitScopeExpansionReason>,
}

pub(super) fn collect_scene_members_best_effort(
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
) -> HashMap<SceneId, Vec<SceneMember>> {
    let layout = ProjectStorageLayout::new(project_root);
    let mut map = HashMap::new();
    for scene in manifest.scenes() {
        let path = layout.readable_scene_path(manifest.raw(), scene);
        let members = crate::project::scene::authoring::read_scene_members(&path, scene.id)
            .unwrap_or_default();
        map.insert(scene.id, members);
    }
    map
}

pub(super) fn build_model_referencers(
    scene_members: &HashMap<SceneId, Vec<SceneMember>>,
) -> HashMap<ModelId, BTreeSet<SceneId>> {
    let mut referencers: HashMap<ModelId, BTreeSet<SceneId>> = HashMap::new();
    for (&scene_id, members) in scene_members {
        for member in members {
            if let SceneMemberTarget::Model(model_id) = member.target {
                referencers.entry(model_id).or_default().insert(scene_id);
            }
        }
    }
    referencers
}

pub(super) fn resolve_scene_closure_best_effort(
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
    scene_members: &HashMap<SceneId, Vec<SceneMember>>,
    root_scene: SceneId,
) -> (HashSet<SceneId>, HashSet<ModelId>) {
    if let Ok(closure) = crate::project::assets::closure::scene_service::scene_commit_closure(
        project_root,
        manifest.raw(),
        root_scene,
    ) {
        return closure;
    }
    let (mut scenes, _) =
        resolve_scene_descendants_best_effort(manifest, scene_members, root_scene);
    if let Ok(ancestors) = crate::project::scene::timeline::affected_ancestors_child_first(
        scene_members,
        &[root_scene],
    ) {
        scenes.extend(ancestors);
    }
    let mut models = HashSet::new();
    for scene_id in &scenes {
        for member in scene_members.get(scene_id).into_iter().flatten() {
            if let SceneMemberTarget::Model(model_id) = member.target
                && manifest.model(model_id).is_some()
            {
                models.insert(model_id);
            }
        }
    }
    (scenes, models)
}

pub(super) fn resolve_scene_descendants_best_effort(
    manifest: &ValidatedProjectManifest,
    scene_members: &HashMap<SceneId, Vec<SceneMember>>,
    root_scene: SceneId,
) -> (HashSet<SceneId>, HashSet<ModelId>) {
    let mut scenes = HashSet::from([root_scene]);
    let mut models = HashSet::new();
    let mut pending = vec![root_scene];
    while let Some(scene_id) = pending.pop() {
        for member in scene_members.get(&scene_id).into_iter().flatten() {
            match member.target {
                SceneMemberTarget::Scene(child)
                    if manifest.scene(child).is_some() && scenes.insert(child) =>
                {
                    pending.push(child);
                }
                SceneMemberTarget::Model(model_id) if manifest.model(model_id).is_some() => {
                    models.insert(model_id);
                }
                SceneMemberTarget::Scene(_) | SceneMemberTarget::Model(_) => {}
            }
        }
    }
    (scenes, models)
}

pub(super) fn collect_full_project_candidates(
    ctx: &ScopeResolutionContext<'_>,
    candidates: &mut BTreeMap<String, CandidateFile>,
    conflicts: &mut Vec<CommitScopeConflict>,
) -> Result<(), ProjectWriteError> {
    let scene_paths: BTreeSet<String> = ctx
        .manifest
        .scenes()
        .iter()
        .filter_map(|scene| {
            let abs = ctx.layout.readable_scene_path(ctx.manifest.raw(), scene);
            relative_slash_path(ctx.project_root, &abs).ok()
        })
        .collect();
    let model_wrapper_paths: BTreeSet<String> = ctx
        .manifest
        .models()
        .iter()
        .filter_map(|model| {
            let abs = ctx.layout.canonical_model_wrapper_path(model);
            relative_slash_path(ctx.project_root, &abs).ok()
        })
        .collect();

    let mut all_paths = BTreeSet::new();
    walk_non_excluded_files(ctx.project_root, Path::new(""), &mut all_paths)?;
    for tracked_path in ctx.head_tree.keys() {
        if !is_excluded(Path::new(tracked_path)) {
            all_paths.insert(tracked_path.clone());
        }
    }

    for rel_path in all_paths {
        let kind = if rel_path == MANIFEST_RELATIVE_PATH {
            CommitScopeFileKind::ProjectManifest
        } else if scene_paths.contains(&rel_path) {
            CommitScopeFileKind::CanonicalScene
        } else if model_wrapper_paths.contains(&rel_path) {
            CommitScopeFileKind::CanonicalModel
        } else {
            CommitScopeFileKind::OwnedAsset
        };
        maybe_insert_candidate(ctx, &rel_path, kind, false, None, candidates, conflicts)?;
    }
    Ok(())
}

pub(super) fn expand_unborn_initial_tree(
    ctx: &ScopeResolutionContext<'_>,
    resolved_scenes: &mut BTreeSet<SceneId>,
    resolved_models: &mut BTreeSet<ModelId>,
    candidates: &mut BTreeMap<String, CandidateFile>,
    conflicts: &mut Vec<CommitScopeConflict>,
) -> Result<(), ProjectWriteError> {
    insert_unborn_if_missing(
        ctx,
        MANIFEST_RELATIVE_PATH,
        CommitScopeFileKind::ProjectManifest,
        candidates,
        conflicts,
    )?;

    if let ProjectRoot::Scene(root_scene_id) = ctx.manifest.raw().root
        && let Some(root_entry) = ctx.manifest.scene(root_scene_id)
    {
        resolved_scenes.insert(root_scene_id);
        let root_rel = relative_slash_path(
            ctx.project_root,
            &ctx.layout
                .readable_scene_path(ctx.manifest.raw(), root_entry),
        )?;
        insert_unborn_if_missing(
            ctx,
            &root_rel,
            CommitScopeFileKind::CanonicalScene,
            candidates,
            conflicts,
        )?;
    }

    for scene in ctx.manifest.scenes() {
        resolved_scenes.insert(scene.id);
        let scene_rel = relative_slash_path(
            ctx.project_root,
            &ctx.layout.readable_scene_path(ctx.manifest.raw(), scene),
        )?;
        insert_unborn_if_missing(
            ctx,
            &scene_rel,
            CommitScopeFileKind::CanonicalScene,
            candidates,
            conflicts,
        )?;
        let import_dir = ctx.layout.readable_scene_import_dir(scene.id);
        for rel_path in
            collect_directory_relative_paths(ctx.project_root, &import_dir, ctx.head_tree)?
        {
            insert_unborn_if_missing(
                ctx,
                &rel_path,
                CommitScopeFileKind::OwnedAsset,
                candidates,
                conflicts,
            )?;
        }
    }

    for model in ctx.manifest.models() {
        resolved_models.insert(model.id);
        let wrapper_path = ctx.layout.canonical_model_wrapper_path(model);
        let wrapper_rel = relative_slash_path(ctx.project_root, &wrapper_path)?;
        if let Some(model_dir) = wrapper_path.parent() {
            for rel_path in
                collect_directory_relative_paths(ctx.project_root, model_dir, ctx.head_tree)?
            {
                let kind = if rel_path == wrapper_rel {
                    CommitScopeFileKind::CanonicalModel
                } else {
                    CommitScopeFileKind::OwnedAsset
                };
                insert_unborn_if_missing(ctx, &rel_path, kind, candidates, conflicts)?;
            }
        }
        let import_dir = ctx.layout.readable_model_import_dir(model.id);
        for rel_path in
            collect_directory_relative_paths(ctx.project_root, &import_dir, ctx.head_tree)?
        {
            insert_unborn_if_missing(
                ctx,
                &rel_path,
                CommitScopeFileKind::OwnedAsset,
                candidates,
                conflicts,
            )?;
        }
    }
    Ok(())
}

pub(super) fn collect_directory_candidates(
    ctx: &ScopeResolutionContext<'_>,
    directory: &Path,
    kind: CommitScopeFileKind,
    expanded_from_selection: bool,
    expansion_reason: Option<CommitScopeExpansionReason>,
    candidates: &mut BTreeMap<String, CandidateFile>,
    conflicts: &mut Vec<CommitScopeConflict>,
) -> Result<(), ProjectWriteError> {
    for rel_path in collect_directory_relative_paths(ctx.project_root, directory, ctx.head_tree)? {
        let _ = maybe_insert_candidate(
            ctx,
            &rel_path,
            kind,
            expanded_from_selection,
            expansion_reason,
            candidates,
            conflicts,
        )?;
    }
    Ok(())
}

pub(super) fn maybe_insert_candidate(
    ctx: &ScopeResolutionContext<'_>,
    rel_path: &str,
    kind: CommitScopeFileKind,
    expanded_from_selection: bool,
    expansion_reason: Option<CommitScopeExpansionReason>,
    candidates: &mut BTreeMap<String, CandidateFile>,
    conflicts: &mut Vec<CommitScopeConflict>,
) -> Result<bool, ProjectWriteError> {
    if is_excluded(Path::new(rel_path)) {
        return Ok(false);
    }
    let abs_path = ctx.project_root.join(rel_path);
    let head_entry = ctx.head_tree.get(rel_path);
    let metadata = match fs::symlink_metadata(&abs_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err(commit_error()),
    };
    if let Some(meta) = &metadata
        && meta.file_type().is_symlink()
    {
        conflicts.push(CommitScopeConflict {
            relative_path: rel_path.to_owned(),
            reason: "Symlink paths are not permitted in scoped commits.".to_owned(),
            requires_explicit_expansion: false,
        });
        return Ok(false);
    }
    let exists_on_disk = metadata.as_ref().is_some_and(|meta| meta.is_file());
    let status = match (head_entry, exists_on_disk) {
        (None, true) => CommitScopeChangeStatus::Added,
        (Some(_), false) => CommitScopeChangeStatus::Deleted,
        (Some(entry), true) => {
            if !ctx.dirty_paths.contains(rel_path) {
                return Ok(false);
            }
            let disk_bytes = fs::read(&abs_path).map_err(|_| commit_error())?;
            let disk_oid = ctx
                .repository
                .blob_id_for_bytes(&disk_bytes)
                .map_err(|_| commit_error())?;
            let exec_differs = executable_differs_from_head(&abs_path, entry.executable)?;
            if disk_oid == entry.object_id && !exec_differs {
                return Ok(false);
            }
            CommitScopeChangeStatus::Modified
        }
        (None, false) => return Ok(false),
    };

    if let Some(existing) = candidates.get_mut(rel_path) {
        if !expanded_from_selection && existing.expanded_from_selection {
            existing.expanded_from_selection = false;
            existing.expansion_reason = None;
            existing.kind = kind;
        } else if kind == CommitScopeFileKind::SharedDependency {
            existing.kind = CommitScopeFileKind::SharedDependency;
            existing.expanded_from_selection = true;
            existing.expansion_reason = expansion_reason;
        }
        return Ok(true);
    }

    candidates.insert(
        rel_path.to_owned(),
        CandidateFile {
            kind,
            status,
            requires_auto_save: false,
            expanded_from_selection,
            expansion_reason,
        },
    );
    Ok(true)
}

fn insert_unborn_if_missing(
    ctx: &ScopeResolutionContext<'_>,
    rel_path: &str,
    kind: CommitScopeFileKind,
    candidates: &mut BTreeMap<String, CandidateFile>,
    conflicts: &mut Vec<CommitScopeConflict>,
) -> Result<(), ProjectWriteError> {
    if candidates.contains_key(rel_path) {
        return Ok(());
    }
    let _ = maybe_insert_candidate(
        ctx,
        rel_path,
        kind,
        true,
        Some(CommitScopeExpansionReason::UnbornInitialTree),
        candidates,
        conflicts,
    )?;
    Ok(())
}

#[cfg(unix)]
fn executable_differs_from_head(
    abs_path: &Path,
    head_executable: bool,
) -> Result<bool, ProjectWriteError> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(abs_path).map_err(|_| commit_error())?;
    let on_disk_executable = metadata.permissions().mode() & 0o111 != 0;
    Ok(on_disk_executable != head_executable)
}

#[cfg(not(unix))]
fn executable_differs_from_head(
    _abs_path: &Path,
    _head_executable: bool,
) -> Result<bool, ProjectWriteError> {
    Ok(false)
}

fn commit_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CommitFailed,
    }
}
