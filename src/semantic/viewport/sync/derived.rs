//! Live-stage derived semantic index extraction, portable source-proof hashing,
//! cached profile resolution, and single-pass runtime occurrence bridging.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bevy::prelude::World;
use openusd::sdf::LayerHandle;
use openusd::usd::Stage;
use usd_bevy::{LiveRevision, LiveStage};
use usd_model::{DerivedSemanticIndex, HashDigest, SemanticIndexProvenance, SourceDocumentScope};
use usd_project::SceneId;
use usd_semantic::{
    DerivedExtractionInput, ProfileRegistry, SemanticExtractor, ValidatedEngineeringProfile,
    compute_derived_provenance, normalize_layer_logical_id, normalize_portable_relative_path,
};

use super::super::state::SemanticSyncState;
use crate::cache::contract::SceneCacheOccurrence;
use crate::semantic::store::{
    DerivedIndexLoadSource, SEMANTIC_CACHE_RELATIVE_PATH, compute_portable_stage_source_proof_hash,
    get_or_rebuild_derived_index, match_stage_engineering_profile,
    resolve_project_layer_source_scopes, resolve_project_prior_profile_hash,
};
use crate::viewport::stage::{
    SceneCacheOwnershipContext, SceneCachePresentation, SceneDerivedMetadata,
};

/// Result of synchronizing the live stage's [`DerivedSemanticIndex`].
pub(super) enum DerivedSyncOutcome {
    Unchanged,
    Updated {
        index: Arc<DerivedSemanticIndex>,
        cache_database_path: Option<PathBuf>,
    },
    Failed,
}

/// Extracts or loads the provenance-fenced [`DerivedSemanticIndex`] for the
/// current live stage without mutating canonical USD or blocking legacy read models.
pub(super) fn extract_or_load_live_derived_index(
    world: &mut World,
    session_id: u64,
    live_revision: LiveRevision,
    preserve_cached_profile: bool,
) -> DerivedSyncOutcome {
    let matched_profile = resolve_live_stage_profile(world, preserve_cached_profile);

    let Some(live) = world.get_non_send::<LiveStage>() else {
        return DerivedSyncOutcome::Failed;
    };
    let state = world.resource::<SemanticSyncState>();
    let config = state.config();
    let existing_derived = state.derived_index.as_deref();

    let (project_root, scene_id) = resolve_project_context(world);
    let cache_database_path = project_root
        .as_deref()
        .map(|root| root.join(SEMANTIC_CACHE_RELATIVE_PATH));
    let is_dirty_working = !live.snapshot_persisted_changes().is_empty() || live.has_changes();
    let revision_id = if is_dirty_working {
        format!("working:{session_id}:{}:dirty", live_revision.0)
    } else if let Some(scene_id) = scene_id {
        format!("clean:scene:{scene_id}")
    } else {
        "clean:document".to_owned()
    };

    let source_proof_hash = compute_live_source_proof_hash(
        live,
        project_root.as_deref(),
        live_revision,
        is_dirty_working,
    );
    let source_scope = build_live_source_scope(live, scene_id, session_id);

    let prior_profile_hash = project_root
        .as_deref()
        .and_then(|root| resolve_project_prior_profile_hash(root, matched_profile.as_deref()));

    let mut input = DerivedExtractionInput {
        source_scope,
        source_proof_hash,
        revision_id,
        is_dirty_working,
        profile: matched_profile.as_deref(),
        prior_profile_hash,
        logical_root_dir: project_root.clone(),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let expected_provenance = compute_derived_provenance(&input, &config);

    if existing_derived.is_some_and(|existing| existing.matches_provenance(&expected_provenance)) {
        return DerivedSyncOutcome::Unchanged;
    }

    let extractor = SemanticExtractor::new(config);
    let extracted = if !is_dirty_working
        && let Some(project_root_ref) = project_root.as_deref()
        && tokio::runtime::Handle::try_current().is_err()
    {
        load_or_rebuild_project_derived_index(
            world,
            project_root_ref,
            scene_id,
            &expected_provenance,
            &extractor,
            live,
            &mut input,
            session_id,
            live_revision,
        )
    } else {
        populate_lazy_extraction_inputs(
            world,
            &live.stage,
            project_root.as_deref(),
            scene_id,
            &mut input,
        );
        extractor.extract_derived_index(&live.stage, &input)
    };

    match extracted {
        Ok(index) => {
            if index.has_identity_collisions() {
                bevy::log::warn!(
                    target: "semantic_sync",
                    session_id,
                    live_revision = live_revision.0,
                    diagnostic_count = index.diagnostics.len(),
                    "[semantic-sync] derived semantic index {} contains identity collisions",
                    index.index_id.to_hex()
                );
            }
            DerivedSyncOutcome::Updated {
                index: Arc::new(index),
                cache_database_path,
            }
        }
        Err(error) => {
            bevy::log::warn!(
                target: "semantic_sync",
                session_id,
                live_revision = live_revision.0,
                "[semantic-sync] derived semantic index extraction failed: {error:#}"
            );
            DerivedSyncOutcome::Failed
        }
    }
}

fn resolve_live_stage_profile(
    world: &mut World,
    preserve_cached_profile: bool,
) -> Option<Arc<ValidatedEngineeringProfile>> {
    if preserve_cached_profile {
        let state = world.resource::<SemanticSyncState>();
        if state.profile_registry.is_some()
            && let Some(cached) = state.matched_profile.as_ref()
        {
            return cached.as_ref().map(Arc::clone);
        }
    }

    let registry = match ProfileRegistry::load_latest_installed() {
        Ok(registry) => Some(Arc::new(registry)),
        Err(error) => {
            bevy::log::warn!(
                target: "semantic_sync",
                "[semantic-sync] engineering profile registry unavailable; continuing with generic derived extraction: {error}"
            );
            world
                .resource::<SemanticSyncState>()
                .profile_registry
                .as_ref()
                .map(Arc::clone)
        }
    };

    let old_matched_hash = world
        .resource::<SemanticSyncState>()
        .matched_profile
        .as_ref()
        .map(|opt| {
            opt.as_deref()
                .map(ValidatedEngineeringProfile::profile_hash)
        });

    let new_matched = {
        let live = world.get_non_send::<LiveStage>()?;
        registry
            .as_deref()
            .and_then(|reg| match_stage_engineering_profile(&live.stage, reg))
            .cloned()
            .map(Arc::new)
    };
    let new_matched_hash = new_matched
        .as_deref()
        .map(ValidatedEngineeringProfile::profile_hash);

    let mut state = world.resource_mut::<SemanticSyncState>();
    let profile_changed = old_matched_hash.is_some_and(|old_hash| old_hash != new_matched_hash);
    if let Some(shared) = registry {
        if profile_changed {
            state.invalidate_for_profile_upgrade(shared);
        } else {
            state.profile_registry = Some(shared);
        }
    }
    state.matched_profile = Some(new_matched.as_ref().map(Arc::clone));
    new_matched
}

fn populate_lazy_extraction_inputs(
    world: &World,
    stage: &Stage,
    project_root: Option<&Path>,
    scene_id: Option<SceneId>,
    input: &mut DerivedExtractionInput<'_>,
) {
    input.layer_source_scopes = resolve_project_layer_source_scopes(stage, project_root);
    input.scene_member_paths = collect_live_scene_member_paths(world, stage, scene_id);
}

#[allow(clippy::too_many_arguments)]
fn load_or_rebuild_project_derived_index(
    world: &World,
    project_root: &Path,
    scene_id: Option<SceneId>,
    expected_provenance: &SemanticIndexProvenance,
    extractor: &SemanticExtractor,
    live: &LiveStage,
    input: &mut DerivedExtractionInput<'_>,
    session_id: u64,
    live_revision: LiveRevision,
) -> anyhow::Result<DerivedSemanticIndex> {
    let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        populate_lazy_extraction_inputs(world, &live.stage, Some(project_root), scene_id, input);
        return extractor.extract_derived_index(&live.stage, input);
    };

    let outcome = runtime.block_on(get_or_rebuild_derived_index(
        &database_path,
        expected_provenance,
        || async {
            populate_lazy_extraction_inputs(
                world,
                &live.stage,
                Some(project_root),
                scene_id,
                input,
            );
            extractor.extract_derived_index(&live.stage, input)
        },
    ))?;

    match &outcome.source {
        DerivedIndexLoadSource::CachedTurso => {
            bevy::log::debug!(
                target: "semantic_sync",
                session_id,
                live_revision = live_revision.0,
                "[semantic-sync] reused cached derived semantic index {}",
                outcome.index.index_id.to_hex()
            );
        }
        DerivedIndexLoadSource::RebuiltIntoTurso => {
            bevy::log::debug!(
                target: "semantic_sync",
                session_id,
                live_revision = live_revision.0,
                "[semantic-sync] rebuilt and cached derived semantic index {}",
                outcome.index.index_id.to_hex()
            );
        }
        DerivedIndexLoadSource::CanonicalFallback { reason } => {
            bevy::log::warn!(
                target: "semantic_sync",
                session_id,
                live_revision = live_revision.0,
                "[semantic-sync] derived semantic index fell back to canonical extraction: {reason}"
            );
        }
    }

    Ok(outcome.index)
}

fn resolve_project_context(world: &World) -> (Option<PathBuf>, Option<SceneId>) {
    let project_root = world
        .get_resource::<SceneCacheOwnershipContext>()
        .map(|ctx| ctx.project_root.clone())
        .or_else(|| {
            world
                .get_resource::<SceneDerivedMetadata>()
                .and_then(|meta| meta.cache_project_root.clone())
        });
    let scene_id = world
        .get_resource::<SceneCacheOwnershipContext>()
        .map(|ctx| ctx.scene_id)
        .or_else(|| {
            world
                .get_resource::<SceneDerivedMetadata>()
                .and_then(|meta| meta.scene_id)
        });
    (project_root, scene_id)
}

fn compute_live_source_proof_hash(
    live: &LiveStage,
    project_root: Option<&Path>,
    live_revision: LiveRevision,
    is_dirty_working: bool,
) -> HashDigest {
    if !is_dirty_working {
        if let Some(opened_path) = live.opened_source_path()
            && let Ok(digest) = compute_portable_stage_source_proof_hash(&opened_path, project_root)
        {
            return digest;
        }
        if let Ok(proof) = live.opened_source_proof() {
            let opened_parent = live
                .opened_source_path()
                .and_then(|path| path.parent().map(Path::to_path_buf));
            let fingerprint = proof.fingerprint();
            let mut normalized_entries: Vec<(String, &str)> = fingerprint
                .file_digests()
                .iter()
                .map(|(path, digest)| {
                    (
                        normalize_portable_relative_path(
                            path,
                            project_root,
                            opened_parent.as_deref(),
                        ),
                        digest.as_str(),
                    )
                })
                .collect();
            normalized_entries.sort();

            let mut hasher = blake3::Hasher::new();
            hasher.update(b"USDHub live derived portable source proof v2\0");
            for (logical_path, digest) in normalized_entries {
                hasher.update(&(logical_path.len() as u64).to_le_bytes());
                hasher.update(logical_path.as_bytes());
                hasher.update(&(digest.len() as u64).to_le_bytes());
                hasher.update(digest.as_bytes());
            }
            return HashDigest::new(*hasher.finalize().as_bytes());
        }
    }

    hash_all_participating_layers(&live.stage, project_root, live_revision, is_dirty_working)
}

fn hash_all_participating_layers(
    stage: &Stage,
    project_root: Option<&Path>,
    live_revision: LiveRevision,
    is_dirty_working: bool,
) -> HashDigest {
    let root_layer = stage.root_layer();
    let root_raw = root_layer.identifier().to_owned();
    let root_anchor_dir = if root_layer.is_anonymous() {
        None
    } else {
        let raw = root_layer
            .resolved_path()
            .unwrap_or_else(|| root_layer.identifier());
        Path::new(raw)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
    };

    let mut handles_by_raw: BTreeMap<String, LayerHandle> = BTreeMap::new();
    handles_by_raw.insert(root_raw.clone(), root_layer);
    for identifier in stage.layer_stack() {
        if let Ok(Some(handle)) = stage.layer(&identifier) {
            handles_by_raw
                .entry(handle.identifier().to_owned())
                .or_insert(handle);
        }
    }
    for identifier in stage.layer_identifiers() {
        if let Ok(Some(handle)) = stage.layer(&identifier) {
            handles_by_raw
                .entry(handle.identifier().to_owned())
                .or_insert(handle);
        }
    }

    let mut ordered_layers: Vec<(String, String, LayerHandle)> = handles_by_raw
        .into_iter()
        .map(|(raw, handle)| {
            let logical_id = normalize_layer_logical_id(
                &handle,
                raw == root_raw,
                project_root,
                root_anchor_dir.as_deref(),
            );
            (logical_id, raw, handle)
        })
        .collect();
    ordered_layers.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    let mut hasher = blake3::Hasher::new();
    if is_dirty_working {
        hasher.update(b"USDHub live derived dirty working proof v2\0");
        hasher.update(&live_revision.0.to_le_bytes());
    } else {
        hasher.update(b"USDHub live derived clean memory proof v2\0");
    }
    for (logical_id, raw_id, handle) in ordered_layers {
        hasher.update(&(logical_id.len() as u64).to_le_bytes());
        hasher.update(logical_id.as_bytes());
        if let Ok(exported) = handle.export_to_string() {
            hasher.update(&[1]);
            hasher.update(&(exported.len() as u64).to_le_bytes());
            hasher.update(exported.as_bytes());
        } else {
            hasher.update(&[0]);
            hasher.update(&(raw_id.len() as u64).to_le_bytes());
            hasher.update(raw_id.as_bytes());
        }
    }
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn build_live_source_scope(
    live: &LiveStage,
    scene_id: Option<SceneId>,
    session_id: u64,
) -> SourceDocumentScope {
    if let Some(scene_id) = scene_id
        && let Ok(scope) = SourceDocumentScope::try_new(format!("scene:{scene_id}"))
    {
        return scope;
    }
    if let Some(path) = live.opened_source_path()
        && let Some(file_name) = path.file_name().and_then(|name| name.to_str())
    {
        let sanitized: String = file_name.chars().filter(|ch| !ch.is_control()).collect();
        if let Ok(scope) = SourceDocumentScope::try_new(format!("document:{sanitized}")) {
            return scope;
        }
    }
    SourceDocumentScope::try_new(format!("session:{session_id}"))
        .expect("session scope string is always a valid SourceDocumentScope")
}

fn collect_live_scene_member_paths(
    world: &World,
    stage: &Stage,
    scene_id: Option<SceneId>,
) -> Vec<(String, String)> {
    let mut member_paths: Vec<(String, String)> = Vec::new();
    if let Some(scene_id) = scene_id
        && let Ok(members) =
            crate::project::scene::authoring::read_scene_members_from_stage(stage, scene_id)
    {
        for member in members {
            if let Ok(path) =
                crate::project::scene::authoring::scene_member_path_for_stage(stage, member.id)
            {
                member_paths.push((member.id.to_string(), path));
            }
        }
    }

    if member_paths.is_empty()
        && let Some(presentation) = world.get_resource::<SceneCachePresentation>()
    {
        for entry in &presentation.entries {
            if let SceneCacheOccurrence::Member(member_id) = entry.address.occurrence {
                let path =
                    crate::project::scene::authoring::scene_member_path_for_stage(stage, member_id)
                        .unwrap_or_else(|_| {
                            crate::project::scene::authoring::scene_member_path(member_id)
                        });
                member_paths.push((member_id.to_string(), path));
            }
        }
    }

    member_paths
}
