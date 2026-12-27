//! Candidate validation, semantic identity checks, source-baseline verification,
//! and preview/sanitization helpers for local three-way branch merges.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use openusd::usd::Stage;
use usd_git::{GitRepository, Repository, RevisionId};
use usd_model::{ExtractionDiagnostic, HashDigest, SourceDocumentScope};
use usd_project::{ModelId, ProjectId, SceneId, SceneMemberTarget, ValidatedProjectManifest};
use usd_semantic::{
    DerivedExtractionInput, ProfileRegistry, SemanticConfig, extract_derived_index,
};

use crate::history::commit::staging::validate_staged_candidate;
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::{
    match_stage_engineering_profile, resolve_project_layer_source_scopes,
};

pub(super) const MANIFEST_RELATIVE_PATH: &str = "project.json";
const MAX_PREVIEW_CHARS: usize = 512;
const MAX_PREVIEW_LINES: usize = 12;
const MAX_REASON_CHARS: usize = 512;

pub(super) fn validate_merge_candidate(
    repository: &Repository,
    project_id: ProjectId,
    candidate_root: &Path,
    changed_paths: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let manifest = ManifestStore::read_validated(candidate_root).map_err(|error| {
        format!(
            "Merged project manifest failed validation: {}",
            sanitize_validation_message(&error.to_string(), candidate_root)
        )
    })?;
    if manifest.raw().project_id != project_id {
        return Err(
            "Merged project manifest does not match the active project identity.".to_owned(),
        );
    }

    let layout = ProjectStorageLayout::new(candidate_root);
    let expanded_paths = expand_validation_paths(candidate_root, &layout, &manifest, changed_paths);

    validate_staged_candidate(candidate_root, &expanded_paths).map_err(|error| {
        format!(
            "Merged USD composition validation failed: {}",
            sanitize_validation_message(&format!("{error:#}"), candidate_root)
        )
    })?;

    validate_semantic_identities(candidate_root, &layout, &manifest, &expanded_paths)?;

    let validation_notes = verify_source_baselines(repository, candidate_root, &manifest);
    Ok(validation_notes)
}

fn expand_validation_paths(
    candidate_root: &Path,
    layout: &ProjectStorageLayout,
    manifest: &ValidatedProjectManifest,
    changed_paths: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut expanded = changed_paths.clone();
    let touches_manifest_or_usd = changed_paths.contains(MANIFEST_RELATIVE_PATH)
        || changed_paths.iter().any(|path| is_usd_relative_path(path));
    if touches_manifest_or_usd {
        for scene in manifest.scenes() {
            let abs = layout.readable_scene_path(manifest.raw(), scene);
            if let Ok(rel) = abs.strip_prefix(candidate_root) {
                expanded.insert(to_slash_path(rel));
            }
        }
        for model in manifest.models() {
            let abs = layout.canonical_model_wrapper_path(model);
            if let Ok(rel) = abs.strip_prefix(candidate_root) {
                expanded.insert(to_slash_path(rel));
            }
        }
    }
    expanded
}

fn validate_semantic_identities(
    candidate_root: &Path,
    layout: &ProjectStorageLayout,
    manifest: &ValidatedProjectManifest,
    validation_paths: &BTreeSet<String>,
) -> Result<(), String> {
    let (affected_models, affected_scenes) =
        collect_affected_usd_targets(candidate_root, layout, manifest, validation_paths);
    if affected_models.is_empty() && affected_scenes.is_empty() {
        return Ok(());
    }

    let profile_registry = ProfileRegistry::load_latest_installed().ok();
    let semantic_config = SemanticConfig::default();

    for model_id in affected_models {
        let Some(model) = manifest.model(model_id) else {
            continue;
        };
        let wrapper = layout.canonical_model_wrapper_path(model);
        if !wrapper.is_file() || !is_usda_path(&wrapper) {
            continue;
        }
        let source_scope = SourceDocumentScope::try_new(format!("model:{model_id}"))
            .map_err(|error| format!("Invalid model semantic scope for {model_id}: {error}"))?;
        validate_stage_semantic_identities(
            candidate_root,
            &wrapper,
            source_scope,
            None,
            profile_registry.as_ref(),
            &semantic_config,
        )?;
    }

    for scene_id in affected_scenes {
        let Some(scene) = manifest.scene(scene_id) else {
            continue;
        };
        let scene_path = layout.readable_scene_path(manifest.raw(), scene);
        if !scene_path.is_file() || !is_usda_path(&scene_path) {
            continue;
        }
        let source_scope = SourceDocumentScope::try_new(format!("scene:{scene_id}"))
            .map_err(|error| format!("Invalid scene semantic scope for {scene_id}: {error}"))?;
        validate_stage_semantic_identities(
            candidate_root,
            &scene_path,
            source_scope,
            Some(scene_id),
            profile_registry.as_ref(),
            &semantic_config,
        )?;
    }

    Ok(())
}

fn collect_affected_usd_targets(
    candidate_root: &Path,
    layout: &ProjectStorageLayout,
    manifest: &ValidatedProjectManifest,
    validation_paths: &BTreeSet<String>,
) -> (BTreeSet<ModelId>, BTreeSet<SceneId>) {
    let mut affected_models = BTreeSet::new();
    for model in manifest.models() {
        let wrapper = layout.canonical_model_wrapper_path(model);
        let model_dir_prefix = wrapper
            .parent()
            .and_then(|dir| dir.strip_prefix(candidate_root).ok())
            .map(|rel| format!("{}/", to_slash_path(rel)));
        let import_prefix = layout
            .readable_model_import_dir(model.id)
            .strip_prefix(candidate_root)
            .ok()
            .map(|rel| format!("{}/", to_slash_path(rel)));
        let touched = model_dir_prefix
            .as_deref()
            .is_some_and(|prefix| validation_paths.iter().any(|path| path.starts_with(prefix)))
            || import_prefix
                .as_deref()
                .is_some_and(|prefix| validation_paths.iter().any(|path| path.starts_with(prefix)));
        if touched {
            affected_models.insert(model.id);
        }
    }

    let mut affected_scenes = BTreeSet::new();
    for scene in manifest.scenes() {
        let abs = layout.readable_scene_path(manifest.raw(), scene);
        if let Ok(rel) = abs.strip_prefix(candidate_root) {
            let slash = to_slash_path(rel);
            let import_prefix = layout
                .readable_scene_import_dir(scene.id)
                .strip_prefix(candidate_root)
                .ok()
                .map(|rel| format!("{}/", to_slash_path(rel)));
            if validation_paths.contains(&slash)
                || import_prefix.as_deref().is_some_and(|prefix| {
                    validation_paths.iter().any(|path| path.starts_with(prefix))
                })
            {
                affected_scenes.insert(scene.id);
            }
        }
    }

    for scene in manifest.scenes() {
        if affected_scenes.contains(&scene.id) {
            continue;
        }
        let abs = layout.readable_scene_path(manifest.raw(), scene);
        if !abs.is_file() {
            continue;
        }
        if let Ok(members) = crate::project::scene::authoring::read_scene_members(&abs, scene.id)
            && members.iter().any(|member| match member.target {
                SceneMemberTarget::Scene(child) => affected_scenes.contains(&child),
                SceneMemberTarget::Model(model_id) => affected_models.contains(&model_id),
            })
        {
            affected_scenes.insert(scene.id);
        }
    }

    (affected_models, affected_scenes)
}

fn validate_stage_semantic_identities(
    candidate_root: &Path,
    layer_path: &Path,
    source_scope: SourceDocumentScope,
    scene_id: Option<SceneId>,
    profile_registry: Option<&ProfileRegistry>,
    semantic_config: &SemanticConfig,
) -> Result<(), String> {
    let display_path = layer_path
        .strip_prefix(candidate_root)
        .map(to_slash_path)
        .unwrap_or_else(|_| "layer.usda".to_owned());
    let stage = Stage::open(layer_path.to_string_lossy().as_ref()).map_err(|error| {
        format!(
            "Failed to open USD layer '{display_path}' for semantic validation: {}",
            sanitize_validation_message(&error.to_string(), candidate_root)
        )
    })?;
    let bytes = fs::read(layer_path).map_err(|error| {
        format!(
            "Failed to read USD layer '{display_path}' for semantic validation: {}",
            sanitize_validation_message(&error.to_string(), candidate_root)
        )
    })?;
    let source_proof_hash = HashDigest::new(*blake3::hash(&bytes).as_bytes());
    let profile =
        profile_registry.and_then(|registry| match_stage_engineering_profile(&stage, registry));
    let layer_source_scopes = resolve_project_layer_source_scopes(&stage, Some(candidate_root));
    let scene_member_paths = scene_id
        .map(|id| collect_scene_member_paths(&stage, id))
        .unwrap_or_default();

    let input = DerivedExtractionInput {
        source_scope,
        source_proof_hash,
        revision_id: "merge-candidate".to_owned(),
        is_dirty_working: false,
        profile,
        prior_profile_hash: crate::semantic::store::resolve_project_prior_profile_hash(
            candidate_root,
            profile,
        ),
        logical_root_dir: Some(candidate_root.to_path_buf()),
        layer_source_scopes,
        placement_prefix: Vec::new(),
        scene_member_paths,
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let index = extract_derived_index(&stage, &input, semantic_config).map_err(|error| {
        format!(
            "Semantic extraction failed for '{display_path}': {}",
            sanitize_validation_message(&format!("{error:#}"), candidate_root)
        )
    })?;

    if index.has_identity_collisions() {
        let detail = index
            .diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                ExtractionDiagnostic::DuplicateEngineeringIdentity {
                    first_layer,
                    first_prim_path,
                    duplicate_layer,
                    duplicate_prim_path,
                    ..
                } => Some(format!(
                    "Duplicate semantic identity between {first_layer}:{first_prim_path} and {duplicate_layer}:{duplicate_prim_path}"
                )),
                _ => None,
            })
            .unwrap_or_else(|| {
                format!("Semantic identity collision detected in '{display_path}'")
            });
        return Err(sanitize_validation_message(&detail, candidate_root));
    }

    if let Some(detail) = index
        .diagnostics
        .iter()
        .find_map(|diagnostic| match diagnostic {
            ExtractionDiagnostic::InvalidNemetonCustomData {
                layer_id,
                prim_path,
                reason,
            } => Some(format!(
                "Invalid semantic metadata at {layer_id}:{prim_path}: {reason}"
            )),
            _ => None,
        })
    {
        return Err(sanitize_validation_message(&detail, candidate_root));
    }

    Ok(())
}

fn collect_scene_member_paths(stage: &Stage, scene_id: SceneId) -> Vec<(String, String)> {
    let Ok(members) =
        crate::project::scene::authoring::read_scene_members_from_stage(stage, scene_id)
    else {
        return Vec::new();
    };
    members
        .into_iter()
        .filter_map(|member| {
            crate::project::scene::authoring::scene_member_path_for_stage(stage, member.id)
                .ok()
                .map(|path| (member.id.to_string(), path))
        })
        .collect()
}

fn verify_source_baselines(
    repository: &Repository,
    candidate_root: &Path,
    manifest: &ValidatedProjectManifest,
) -> Vec<String> {
    let mut notes = Vec::new();
    let mut models: Vec<_> = manifest.models().iter().collect();
    models.sort_by_key(|model| model.id);

    for model in models {
        let Some(baseline) = model.source_baseline.as_ref() else {
            continue;
        };
        let expected_id = RevisionId::new(baseline.snapshot_id.clone());
        if let Err(error) = repository.verify_source_snapshot(&baseline.ref_name, &expected_id) {
            notes.push(format!(
                "Model '{}' ({}) references source baseline '{}' which could not be verified: {}",
                model.display_name,
                model.id,
                baseline.ref_name,
                sanitize_validation_message(&error.to_string(), candidate_root),
            ));
        }
    }
    notes
}

pub(super) fn format_text_preview(bytes: &[u8], other_bytes: Option<&[u8]>) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let raw = std::str::from_utf8(bytes).ok()?;
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let start_line = other_bytes
        .filter(|other| !other.contains(&0))
        .and_then(|other| std::str::from_utf8(other).ok())
        .map(|other_raw| {
            let other_normalized = other_raw.replace("\r\n", "\n").replace('\r', "\n");
            let other_lines: Vec<&str> = other_normalized.split('\n').collect();
            let first_diff = lines
                .iter()
                .zip(other_lines.iter())
                .position(|(left, right)| left != right)
                .unwrap_or_else(|| lines.len().min(other_lines.len()));
            first_diff.saturating_sub(2)
        })
        .unwrap_or(0)
        .min(lines.len().saturating_sub(1));

    let mut out = String::new();
    let mut char_count = 0usize;
    let mut truncated = false;

    for (offset, line) in lines[start_line..].iter().enumerate() {
        if offset >= MAX_PREVIEW_LINES {
            truncated = true;
            break;
        }
        if offset > 0 {
            if char_count + 1 > MAX_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push('\n');
            char_count += 1;
        }
        for ch in line.chars() {
            let sanitized = if ch.is_control() && ch != '\t' {
                ' '
            } else {
                ch
            };
            if char_count + 1 > MAX_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push(sanitized);
            char_count += 1;
        }
        if truncated {
            break;
        }
    }

    if truncated {
        const ELLIPSIS: &str = "...";
        while out.chars().count() + ELLIPSIS.len() > MAX_PREVIEW_CHARS {
            out.pop();
        }
        out.push_str(ELLIPSIS);
    }

    Some(out)
}

fn sanitize_validation_message(raw: &str, candidate_root: &Path) -> String {
    let native_root = candidate_root.to_string_lossy();
    let slash_root = native_root.replace('\\', "/");
    let mut cleaned = raw.replace(native_root.as_ref(), "<candidate>");
    if slash_root != native_root.as_ref() {
        cleaned = cleaned.replace(&slash_root, "<candidate>");
    }
    cleaned = cleaned
        .replace("<candidate>\\", "")
        .replace("<candidate>/", "");

    let mut single_line = String::new();
    let mut last_was_space = false;
    for ch in cleaned.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if !last_was_space && !single_line.is_empty() {
                single_line.push(' ');
                last_was_space = true;
            }
        } else {
            single_line.push(mapped);
            last_was_space = false;
        }
    }
    let trimmed = single_line.trim_end();
    if trimmed.chars().count() <= MAX_REASON_CHARS {
        return trimmed.to_owned();
    }
    const ELLIPSIS: &str = "...";
    let mut truncated: String = trimmed
        .chars()
        .take(MAX_REASON_CHARS - ELLIPSIS.len())
        .collect();
    truncated.push_str(ELLIPSIS);
    truncated
}

fn is_usda_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
}

fn is_usd_relative_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("usda")
                || ext.eq_ignore_ascii_case("usdc")
                || ext.eq_ignore_ascii_case("usdz")
                || ext.eq_ignore_ascii_case("usd")
        })
}

pub(super) fn sorted_slash_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for path in paths {
        let slash = to_slash_path(path);
        if !slash.is_empty() {
            unique.insert(slash);
        }
    }
    unique.into_iter().collect()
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
