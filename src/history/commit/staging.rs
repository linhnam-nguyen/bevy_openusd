//! Live auto-save, isolated candidate staging, and OpenUSD composition
//! validation for scoped commit transactions.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use openusd::usd::{PrimPredicate, Stage};
use project_protocol::{ProjectWriteErrorCode, ScopedCommitOutcome};
use usd_project::{
    ModelId, ProjectManifestV1, SceneId, SceneMemberTarget, ValidatedProjectManifest,
};
use uuid::Uuid;

use super::scope_paths::{
    MANIFEST_RELATIVE_PATH, normalize_repo_relative_path, project_manifest_for_scope, to_slash_path,
};
use crate::document::runtime::authority::ProjectRuntimeSnapshot;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn auto_save_live_scene_with_timelines(
    project_root: &Path,
    manifest: &ValidatedProjectManifest,
    snapshot: &ProjectRuntimeSnapshot,
    expected_preimage_digest: [u8; 32],
) -> Result<Vec<String>> {
    let scene_entry = manifest
        .scene(snapshot.scene_id)
        .context("live scene is missing from Project manifest")?;
    let layout = ProjectStorageLayout::new(project_root);
    let destination = layout.readable_scene_path(manifest.raw(), scene_entry);
    let sibling_temp =
        destination.with_file_name(format!(".live-autosave-{}.tmp.usda", Uuid::new_v4()));
    fs::write(&sibling_temp, &snapshot.root_layer).context("write temporary live scene layer")?;
    let _cleanup = TempFileGuard(sibling_temp.clone());

    let edited_stage =
        Stage::open(sibling_temp.to_string_lossy().as_ref()).context("open live scene layer")?;
    let updated_scenes = crate::project::scene::timeline::save_scene_with_timelines_atomic(
        &edited_stage,
        project_root,
        manifest.raw(),
        snapshot.scene_id,
        &destination,
        expected_preimage_digest,
    )?;

    let mut saved_paths = BTreeSet::new();
    for updated_scene_id in updated_scenes {
        let entry = manifest.scene(updated_scene_id).with_context(|| {
            format!("missing manifest entry for auto-saved scene {updated_scene_id}")
        })?;
        let abs = layout.readable_scene_path(manifest.raw(), entry);
        let rel = abs
            .strip_prefix(project_root)
            .context("auto-saved scene path escaped Project root")?;
        saved_paths.insert(to_slash_path(rel));
    }
    Ok(saved_paths.into_iter().collect())
}

pub(super) struct StagingRequest<'a> {
    pub(super) project_root: &'a Path,
    pub(super) staging_root: &'a Path,
    pub(super) manifest: &'a ValidatedProjectManifest,
    pub(super) scoped_paths: &'a BTreeSet<String>,
    pub(super) resolved_scenes: &'a BTreeSet<SceneId>,
    pub(super) resolved_models: &'a BTreeSet<ModelId>,
    pub(super) is_full_project_selection: bool,
    pub(super) is_unborn_head: bool,
    pub(super) auto_saved_paths: &'a [String],
}

pub(super) fn stage_approved_paths(
    request: &StagingRequest<'_>,
) -> Result<(), ScopedCommitOutcome> {
    let StagingRequest {
        project_root,
        staging_root,
        manifest,
        scoped_paths,
        resolved_scenes,
        resolved_models,
        is_full_project_selection,
        is_unborn_head,
        auto_saved_paths,
    } = *request;
    let scene_set: HashSet<SceneId> = resolved_scenes.iter().copied().collect();
    let model_set: HashSet<ModelId> = resolved_models.iter().copied().collect();

    for rel_path in scoped_paths {
        if normalize_repo_relative_path(Path::new(rel_path)).is_err() {
            return Err(blocked(
                ProjectWriteErrorCode::ScopeBlocked,
                format!("Scoped path failed confinement check: {rel_path}"),
                auto_saved_paths.to_vec(),
            ));
        }

        if rel_path == MANIFEST_RELATIVE_PATH && !is_full_project_selection && !is_unborn_head {
            let staged_manifest_path = staging_root.join(MANIFEST_RELATIVE_PATH);
            let head_bytes = fs::read(&staged_manifest_path).map_err(|error| {
                blocked(
                    ProjectWriteErrorCode::CommitFailed,
                    format!("Failed to read HEAD manifest during staging: {error}"),
                    auto_saved_paths.to_vec(),
                )
            })?;
            let head_manifest: ProjectManifestV1 =
                serde_json::from_slice(&head_bytes).map_err(|error| {
                    blocked(
                        ProjectWriteErrorCode::CompositionValidationFailed,
                        format!("Failed to parse HEAD manifest during staging: {error}"),
                        auto_saved_paths.to_vec(),
                    )
                })?;
            let projected_bytes =
                project_manifest_for_scope(&head_manifest, manifest.raw(), &scene_set, &model_set)
                    .map_err(|_| {
                        blocked(
                            ProjectWriteErrorCode::CompositionValidationFailed,
                            "Failed to project scoped Project manifest.",
                            auto_saved_paths.to_vec(),
                        )
                    })?;
            fs::write(&staged_manifest_path, projected_bytes).map_err(|error| {
                blocked(
                    ProjectWriteErrorCode::CommitFailed,
                    format!("Failed to write projected manifest into staging: {error}"),
                    auto_saved_paths.to_vec(),
                )
            })?;
            continue;
        }

        let source = project_root.join(rel_path);
        let destination = staging_root.join(rel_path);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(blocked(
                    ProjectWriteErrorCode::ScopeBlocked,
                    format!("Symlink paths are not allowed in scoped commits: {rel_path}"),
                    auto_saved_paths.to_vec(),
                ));
            }
            Ok(metadata) if metadata.is_file() => {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        blocked(
                            ProjectWriteErrorCode::CommitFailed,
                            format!("Failed to create staging directory for {rel_path}: {error}"),
                            auto_saved_paths.to_vec(),
                        )
                    })?;
                }
                if destination.exists() {
                    remove_staged_path(&destination, auto_saved_paths)?;
                }
                fs::copy(&source, &destination).map_err(|error| {
                    blocked(
                        ProjectWriteErrorCode::CommitFailed,
                        format!("Failed to copy {rel_path} into staging: {error}"),
                        auto_saved_paths.to_vec(),
                    )
                })?;
            }
            Ok(_) => {
                return Err(blocked(
                    ProjectWriteErrorCode::ScopeBlocked,
                    format!("Unsupported non-regular file in commit scope: {rel_path}"),
                    auto_saved_paths.to_vec(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if destination.exists() {
                    remove_staged_path(&destination, auto_saved_paths)?;
                }
            }
            Err(error) => {
                return Err(blocked(
                    ProjectWriteErrorCode::CommitFailed,
                    format!("Failed to inspect {rel_path}: {error}"),
                    auto_saved_paths.to_vec(),
                ));
            }
        }
    }
    Ok(())
}

pub(in crate::history) fn validate_staged_candidate(
    staging_root: &Path,
    scoped_paths: &BTreeSet<String>,
) -> Result<()> {
    let staged_manifest =
        ManifestStore::read_validated(staging_root).context("validate staged Project manifest")?;
    let layout = ProjectStorageLayout::new(staging_root);

    let mut affected_scenes = BTreeSet::new();
    let mut affected_models = BTreeSet::new();
    for scene in staged_manifest.scenes() {
        let abs = layout.readable_scene_path(staged_manifest.raw(), scene);
        if let Ok(rel) = abs.strip_prefix(staging_root) {
            let slash = to_slash_path(rel);
            let import_prefix = layout
                .readable_scene_import_dir(scene.id)
                .strip_prefix(staging_root)
                .ok()
                .map(|rel| format!("{}/", to_slash_path(rel)));
            if scoped_paths.contains(&slash)
                || import_prefix
                    .as_deref()
                    .is_some_and(|prefix| scoped_paths.iter().any(|path| path.starts_with(prefix)))
            {
                affected_scenes.insert(scene.id);
            }
        }
    }

    for model in staged_manifest.models() {
        let wrapper = layout.canonical_model_wrapper_path(model);
        let model_dir_prefix = wrapper
            .parent()
            .and_then(|dir| dir.strip_prefix(staging_root).ok())
            .map(|rel| format!("{}/", to_slash_path(rel)));
        let import_prefix = layout
            .readable_model_import_dir(model.id)
            .strip_prefix(staging_root)
            .ok()
            .map(|rel| format!("{}/", to_slash_path(rel)));
        let touched = model_dir_prefix
            .as_deref()
            .is_some_and(|prefix| scoped_paths.iter().any(|path| path.starts_with(prefix)))
            || import_prefix
                .as_deref()
                .is_some_and(|prefix| scoped_paths.iter().any(|path| path.starts_with(prefix)));
        if touched {
            affected_models.insert(model.id);
        }
    }

    for &model_id in &affected_models {
        let model = staged_manifest
            .model(model_id)
            .with_context(|| format!("missing staged model {model_id}"))?;
        let wrapper = layout.canonical_model_wrapper_path(model);
        ensure!(
            wrapper.is_file(),
            "staged model wrapper missing at {}",
            wrapper.display()
        );
        let stage = Stage::open(wrapper.to_string_lossy().as_ref())
            .with_context(|| format!("open staged model wrapper {}", wrapper.display()))?;
        validate_stage_composition(&stage, &wrapper)?;
    }

    let mut scenes_to_validate = affected_scenes.clone();
    for scene in staged_manifest.scenes() {
        if scenes_to_validate.contains(&scene.id) {
            continue;
        }
        let abs = layout.readable_scene_path(staged_manifest.raw(), scene);
        if !abs.is_file() {
            continue;
        }
        if let Ok(members) = crate::project::scene::authoring::read_scene_members(&abs, scene.id)
            && members.iter().any(|member| match member.target {
                SceneMemberTarget::Scene(child) => affected_scenes.contains(&child),
                SceneMemberTarget::Model(model_id) => affected_models.contains(&model_id),
            })
        {
            scenes_to_validate.insert(scene.id);
        }
    }

    for scene_id in scenes_to_validate {
        let scene = staged_manifest
            .scene(scene_id)
            .with_context(|| format!("missing staged scene {scene_id}"))?;
        let scene_path = layout.readable_scene_path(staged_manifest.raw(), scene);
        ensure!(
            scene_path.is_file(),
            "staged scene layer missing at {}",
            scene_path.display()
        );
        let stage = Stage::open(scene_path.to_string_lossy().as_ref())
            .with_context(|| format!("open staged scene {}", scene_path.display()))?;
        validate_stage_composition(&stage, &scene_path)?;
        let members =
            crate::project::scene::authoring::read_scene_members_from_stage(&stage, scene_id)
                .with_context(|| format!("validate staged scene schema for {scene_id}"))?;
        for member in members {
            match member.target {
                SceneMemberTarget::Scene(child_id) => {
                    let child = staged_manifest.scene(child_id).with_context(|| {
                        format!("staged scene {scene_id} references missing scene {child_id}")
                    })?;
                    let child_path = layout.readable_scene_path(staged_manifest.raw(), child);
                    ensure!(
                        child_path.is_file(),
                        "staged child scene layer missing at {}",
                        child_path.display()
                    );
                }
                SceneMemberTarget::Model(model_id) => {
                    let model = staged_manifest.model(model_id).with_context(|| {
                        format!("staged scene {scene_id} references missing model {model_id}")
                    })?;
                    let wrapper_path = layout.canonical_model_wrapper_path(model);
                    ensure!(
                        wrapper_path.is_file(),
                        "staged model wrapper missing at {}",
                        wrapper_path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

fn validate_stage_composition(stage: &Stage, layer_path: &Path) -> Result<()> {
    stage
        .traverse(PrimPredicate::ALL, |path| {
            if let Ok(prim) = stage.prim(path) {
                let _ = prim.prim_index().graph();
            }
        })
        .with_context(|| format!("traverse staged USD layer {}", layer_path.display()))?;
    let errors = stage.composition_errors();
    ensure!(
        errors.is_empty(),
        "USD composition errors in {}: {errors:?}",
        layer_path.display()
    );
    Ok(())
}

fn remove_staged_path(path: &Path, auto_saved_paths: &[String]) -> Result<(), ScopedCommitOutcome> {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(|error| {
        blocked(
            ProjectWriteErrorCode::CommitFailed,
            format!("Failed to update staged path {}: {error}", path.display()),
            auto_saved_paths.to_vec(),
        )
    })
}

fn blocked(
    code: ProjectWriteErrorCode,
    reason: impl Into<String>,
    saved_paths: Vec<String>,
) -> ScopedCommitOutcome {
    ScopedCommitOutcome::Blocked {
        code,
        reason: reason.into(),
        saved_paths,
    }
}
