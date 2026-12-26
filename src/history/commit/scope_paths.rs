//! Path confinement, directory enumeration, scoped manifest projection, and
//! deterministic approval-binding hashing for commit transactions.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path};

use project_protocol::{
    CommitScopeApprovalBinding, CommitScopeChangeStatus, CommitScopeConflict,
    CommitScopeExpansionReason, CommitScopeFileEntry, CommitScopeFileKind,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, ProjectWriteError, ProjectWriteErrorCode,
};
use usd_git::{GitRepository, Repository, RevisionId, TreeEntrySnapshot};
use usd_project::{ModelId, ProjectId, ProjectManifestV1, SceneId, ValidatedProjectManifest};

use crate::project::storage::ProjectStorageLayout;

pub(super) const MANIFEST_RELATIVE_PATH: &str = "project.json";

pub(in crate::history) fn is_excluded(relative: &Path) -> bool {
    relative == Path::new(".git")
        || relative.starts_with(Path::new(".git"))
        || relative.starts_with(Path::new(".usdhub/cache"))
        || relative.starts_with(Path::new(".usdhub/recovery"))
        || relative.starts_with(Path::new(".usdhub/links"))
        || relative.starts_with(Path::new(".usdhub/.transactions"))
}

pub(super) fn normalize_repo_relative_path(path: &Path) -> Result<String, ProjectWriteError> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let text = segment.to_str().ok_or(ProjectWriteError::Invalid {
                    code: ProjectWriteErrorCode::ScopeBlocked,
                })?;
                if text.is_empty() || text.contains('/') || text.contains('\\') {
                    return Err(ProjectWriteError::Invalid {
                        code: ProjectWriteErrorCode::ScopeBlocked,
                    });
                }
                segments.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ProjectWriteError::Invalid {
                    code: ProjectWriteErrorCode::ScopeBlocked,
                });
            }
        }
    }
    if segments.is_empty() {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ScopeBlocked,
        });
    }
    let normalized = segments.join("/");
    if is_excluded(Path::new(&normalized)) {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::ScopeBlocked,
        });
    }
    Ok(normalized)
}

pub(super) fn to_slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(segment.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn relative_slash_path(
    project_root: &Path,
    absolute: &Path,
) -> Result<String, ProjectWriteError> {
    let relative = absolute
        .strip_prefix(project_root)
        .map_err(|_| commit_error())?;
    normalize_repo_relative_path(relative)
}

pub(super) fn project_manifest_for_scope(
    base_manifest: &ProjectManifestV1,
    current_manifest: &ProjectManifestV1,
    scenes: &HashSet<SceneId>,
    models: &HashSet<ModelId>,
) -> Result<Vec<u8>, ProjectWriteError> {
    let mut staged = base_manifest.clone();
    for scene_id in scenes {
        if let Some(current_scene) = current_manifest
            .scenes
            .iter()
            .find(|entry| entry.id == *scene_id)
        {
            if let Some(staged_scene) = staged.scenes.iter_mut().find(|entry| entry.id == *scene_id)
            {
                *staged_scene = current_scene.clone();
            } else {
                staged.scenes.push(current_scene.clone());
            }
        } else {
            staged.scenes.retain(|entry| entry.id != *scene_id);
        }
    }
    for model_id in models {
        if let Some(current_model) = current_manifest
            .models
            .iter()
            .find(|entry| entry.id == *model_id)
        {
            if let Some(staged_model) = staged.models.iter_mut().find(|entry| entry.id == *model_id)
            {
                *staged_model = current_model.clone();
            } else {
                staged.models.push(current_model.clone());
            }
        } else {
            staged.models.retain(|entry| entry.id != *model_id);
        }
    }
    staged.validate().map_err(|_| commit_error())?;
    serde_json::to_vec_pretty(&staged.canonicalized()).map_err(|_| commit_error())
}

pub(super) fn manifest_differs_for_scope(
    repository: &Repository,
    head_revision: &RevisionId,
    current_manifest: &ValidatedProjectManifest,
    scenes: &BTreeSet<SceneId>,
    models: &BTreeSet<ModelId>,
) -> Result<bool, ProjectWriteError> {
    let Some(head_bytes) = repository
        .read_blob_at_revision(head_revision, Path::new(MANIFEST_RELATIVE_PATH))
        .map_err(|_| repository_error())?
    else {
        return Ok(true);
    };
    let head_manifest: ProjectManifestV1 =
        serde_json::from_slice(&head_bytes).map_err(|_| commit_error())?;
    let scene_set: HashSet<SceneId> = scenes.iter().copied().collect();
    let model_set: HashSet<ModelId> = models.iter().copied().collect();
    let projected_bytes = project_manifest_for_scope(
        &head_manifest,
        current_manifest.raw(),
        &scene_set,
        &model_set,
    )?;
    Ok(projected_bytes != head_bytes)
}

pub(super) fn collect_directory_relative_paths(
    project_root: &Path,
    directory: &Path,
    head_tree: &BTreeMap<String, TreeEntrySnapshot>,
) -> Result<BTreeSet<String>, ProjectWriteError> {
    let mut paths = BTreeSet::new();
    let dir_rel = match directory.strip_prefix(project_root) {
        Ok(rel) => to_slash_path(rel),
        Err(_) => return Ok(paths),
    };
    if dir_rel.is_empty() || is_excluded(Path::new(&dir_rel)) {
        return Ok(paths);
    }
    let prefix = format!("{dir_rel}/");
    for tracked in head_tree.keys() {
        if tracked.starts_with(&prefix) && !is_excluded(Path::new(tracked)) {
            paths.insert(tracked.clone());
        }
    }
    if directory.exists() {
        walk_non_excluded_files(project_root, Path::new(&dir_rel), &mut paths)?;
    }
    Ok(paths)
}

pub(super) fn walk_non_excluded_files(
    project_root: &Path,
    relative: &Path,
    out: &mut BTreeSet<String>,
) -> Result<(), ProjectWriteError> {
    if !relative.as_os_str().is_empty() && is_excluded(relative) {
        return Ok(());
    }
    let full = if relative.as_os_str().is_empty() {
        project_root.to_path_buf()
    } else {
        project_root.join(relative)
    };
    let metadata = match fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(commit_error()),
    };
    if metadata.file_type().is_symlink() {
        if !relative.as_os_str().is_empty() {
            out.insert(to_slash_path(relative));
        }
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(&full).map_err(|_| commit_error())? {
            let entry = entry.map_err(|_| commit_error())?;
            let child = relative.join(entry.file_name());
            walk_non_excluded_files(project_root, &child, out)?;
        }
    } else if metadata.is_file() && !relative.as_os_str().is_empty() {
        out.insert(to_slash_path(relative));
    }
    Ok(())
}

pub(super) fn compute_manifest_generation(project_root: &Path) -> Result<u64, ProjectWriteError> {
    let path = ProjectStorageLayout::new(project_root).readable_manifest_path();
    let bytes = fs::read(&path).map_err(|_| ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::ManifestUnavailable,
    })?;
    let digest = blake3::hash(&bytes);
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest.as_bytes()[..8]);
    Ok(u64::from_le_bytes(prefix))
}

pub(super) fn compute_file_hashes(
    project_root: &Path,
    files: &[CommitScopeFileEntry],
) -> Result<BTreeMap<String, String>, ProjectWriteError> {
    let mut hashes = BTreeMap::new();
    for file in files {
        let abs = project_root.join(&file.relative_path);
        let hash = match fs::symlink_metadata(&abs) {
            Ok(metadata) if metadata.is_file() => {
                let bytes = fs::read(&abs).map_err(|_| commit_error())?;
                blake3::hash(&bytes).to_hex().to_string()
            }
            Ok(_) => "unsupported".to_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "deleted".to_owned(),
            Err(_) => return Err(commit_error()),
        };
        hashes.insert(file.relative_path.clone(), hash);
    }
    Ok(hashes)
}

pub(super) struct ApprovalBindingInput<'a> {
    pub(super) project_id: ProjectId,
    pub(super) branch: Option<String>,
    pub(super) head_revision: Option<&'a RevisionId>,
    pub(super) index_fingerprint: &'a str,
    pub(super) manifest_generation: u64,
    pub(super) files: &'a [CommitScopeFileEntry],
    pub(super) expansion_reasons: &'a [CommitScopeExpansionReason],
    pub(super) conflicts: &'a [CommitScopeConflict],
    pub(super) live_revisions: BTreeMap<String, u64>,
    pub(super) live_root_layer_digest: Option<[u8; 32]>,
    pub(super) file_hashes: BTreeMap<String, String>,
}

pub(super) fn build_approval_binding(
    input: ApprovalBindingInput<'_>,
) -> CommitScopeApprovalBinding {
    let ApprovalBindingInput {
        project_id,
        branch,
        head_revision,
        index_fingerprint,
        manifest_generation,
        files,
        expansion_reasons,
        conflicts,
        live_revisions,
        live_root_layer_digest,
        file_hashes,
    } = input;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION.to_le_bytes());
    hash_len_str(&mut hasher, &project_id.to_string());
    hash_optional_str(&mut hasher, branch.as_deref());
    hash_optional_str(&mut hasher, head_revision.map(RevisionId::as_str));
    hash_len_str(&mut hasher, index_fingerprint);
    hasher.update(&manifest_generation.to_le_bytes());
    hash_len(&mut hasher, files.len());
    for file in files {
        hash_len_str(&mut hasher, &file.relative_path);
        hasher.update(&[file_kind_tag(file.kind)]);
        hash_change_status(&mut hasher, &file.status);
        hasher.update(&[u8::from(file.requires_auto_save)]);
        hasher.update(&[u8::from(file.expanded_from_selection)]);
        hasher.update(&[file.expansion_reason.map_or(0, expansion_reason_tag)]);
    }
    hash_len(&mut hasher, expansion_reasons.len());
    for reason in expansion_reasons {
        hasher.update(&[expansion_reason_tag(*reason)]);
    }
    hash_len(&mut hasher, conflicts.len());
    for conflict in conflicts {
        hash_len_str(&mut hasher, &conflict.relative_path);
        hasher.update(&[u8::from(conflict.requires_explicit_expansion)]);
    }
    hash_len(&mut hasher, live_revisions.len());
    for (scene_key, revision) in &live_revisions {
        hash_len_str(&mut hasher, scene_key);
        hasher.update(&revision.to_le_bytes());
    }
    if let Some(digest) = live_root_layer_digest {
        hasher.update(&[1]);
        hasher.update(&digest);
    } else {
        hasher.update(&[0]);
    }
    hash_len(&mut hasher, file_hashes.len());
    for (path, hash) in &file_hashes {
        hash_len_str(&mut hasher, path);
        hash_len_str(&mut hasher, hash);
    }

    CommitScopeApprovalBinding {
        project_id,
        branch,
        head_commit_id: head_revision.map(ToString::to_string),
        index_fingerprint: index_fingerprint.to_owned(),
        scope_fingerprint: hasher.finalize().to_hex().to_string(),
        manifest_generation,
        live_revisions,
        file_hashes,
    }
}

fn hash_len(hasher: &mut blake3::Hasher, value: usize) {
    hasher.update(&u64::try_from(value).unwrap_or(u64::MAX).to_le_bytes());
}

fn hash_optional_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_len_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_len_str(hasher: &mut blake3::Hasher, value: &str) {
    hash_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn file_kind_tag(kind: CommitScopeFileKind) -> u8 {
    match kind {
        CommitScopeFileKind::CanonicalScene => 1,
        CommitScopeFileKind::CanonicalModel => 2,
        CommitScopeFileKind::ProjectManifest => 3,
        CommitScopeFileKind::OwnedTimeline => 4,
        CommitScopeFileKind::OwnedAsset => 5,
        CommitScopeFileKind::SharedDependency => 6,
    }
}

fn expansion_reason_tag(reason: CommitScopeExpansionReason) -> u8 {
    match reason {
        CommitScopeExpansionReason::SharedModelDependency => 1,
        CommitScopeExpansionReason::AncestorSceneClosure => 2,
        CommitScopeExpansionReason::ManifestSynchronization => 3,
        CommitScopeExpansionReason::UnbornInitialTree => 4,
        CommitScopeExpansionReason::UnsavedLiveEdits => 5,
    }
}

fn hash_change_status(hasher: &mut blake3::Hasher, status: &CommitScopeChangeStatus) {
    match status {
        CommitScopeChangeStatus::Added => {
            hasher.update(&[1]);
        }
        CommitScopeChangeStatus::Modified => {
            hasher.update(&[2]);
        }
        CommitScopeChangeStatus::Deleted => {
            hasher.update(&[3]);
        }
        CommitScopeChangeStatus::Renamed { from_path } => {
            hasher.update(&[4]);
            hash_len_str(hasher, from_path);
        }
    }
}

fn repository_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::RepositoryUnavailable,
    }
}

fn commit_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CommitFailed,
    }
}
