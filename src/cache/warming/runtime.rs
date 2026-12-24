//! Headless Scene-owned cache building plus legacy non-Scene runtime warming.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use usd_project::SceneId;
use usd_semantic::{SemanticConfig, SemanticExtractor};
use uuid::Uuid;
use viewport_protocol::RuntimeManifest;

use super::super::contract::{
    CacheObjectRef, PROJECT_CACHE_INDEX_SCHEMA_VERSION, ProjectCacheLookup, SceneCacheAddress,
    SceneCacheIndex, SceneCacheState,
};
use super::super::layer_mirror::{
    BinaryBackingQualification, LayerMirrorStore, active_binary_backing_qualification,
};
pub(crate) use super::super::scene::build::{
    assign_parent_indexes, build_scene_cache_index, build_spatial_index,
};
use super::super::{ProjectCacheIdentity, SceneCacheDescriptorV3, SceneCacheStore};

#[derive(Deserialize, Serialize)]
struct ProjectCacheIndexV2 {
    schema_version: u16,
    generations: Vec<(SceneId, u64)>,
    rows: Vec<(SceneCacheAddress, CacheObjectRef)>,
}

pub(in crate::cache) fn build_runtime_cache(
    project_root: &Path,
    path: &Path,
    identity: &ProjectCacheIdentity,
) -> Result<RuntimeManifest> {
    super::super::preparation::build_runtime_cache(project_root, path, identity)
}

trait GenerationPublishObserver {
    fn before_publish(&self, project_root: &Path);
}

struct NoopPublishObserver;

impl GenerationPublishObserver for NoopPublishObserver {
    #[inline(always)]
    fn before_publish(&self, _project_root: &Path) {}
}

pub(crate) fn build_and_publish_scene_cache_generation(
    project_root: &Path,
    descriptor: &SceneCacheDescriptorV3,
) -> Result<SceneCacheIndex> {
    let qualification = active_binary_backing_qualification();
    Ok(build_and_publish_scene_cache_generation_inner(
        project_root,
        descriptor,
        false,
        None,
        &qualification,
        &NoopPublishObserver,
    )?
    .map(|(index, _)| index)
    .context("Scene cache generation was not authorized for publication")?)
}
pub(crate) fn build_and_publish_managed_scene_cache_generation(
    project_root: &Path,
    descriptor: &SceneCacheDescriptorV3,
) -> Result<Option<SceneCacheIndex>> {
    build_and_publish_managed_scene_cache_generation_with_observer(
        project_root,
        descriptor,
        &NoopPublishObserver,
    )
}
pub(crate) fn build_and_publish_managed_scene_cache_generation_with_delta(
    project_root: &Path,
    descriptor: &SceneCacheDescriptorV3,
    delta_hint: Option<&super::super::changes::SceneDeltaHint>,
    mirror_qualification: &BinaryBackingQualification,
) -> Result<
    Option<(
        SceneCacheIndex,
        super::super::scene::update::IncrementalBuildStats,
    )>,
> {
    build_and_publish_scene_cache_generation_inner(
        project_root,
        descriptor,
        true,
        delta_hint,
        mirror_qualification,
        &NoopPublishObserver,
    )
}
fn build_and_publish_managed_scene_cache_generation_with_observer<O: GenerationPublishObserver>(
    project_root: &Path,
    descriptor: &SceneCacheDescriptorV3,
    observer: &O,
) -> Result<Option<SceneCacheIndex>> {
    let qualification = active_binary_backing_qualification();
    Ok(build_and_publish_scene_cache_generation_inner(
        project_root,
        descriptor,
        true,
        None,
        &qualification,
        observer,
    )?
    .map(|(index, _)| index))
}
fn build_and_publish_scene_cache_generation_inner<O: GenerationPublishObserver>(
    project_root: &Path,
    descriptor: &SceneCacheDescriptorV3,
    managed: bool,
    delta_hint: Option<&super::super::changes::SceneDeltaHint>,
    mirror_qualification: &BinaryBackingQualification,
    observer: &O,
) -> Result<
    Option<(
        SceneCacheIndex,
        super::super::scene::update::IncrementalBuildStats,
    )>,
> {
    let store = SceneCacheStore::new(project_root);
    let caller_source_content_hash = descriptor.source_content_hash;
    let caller_state = descriptor.state;
    let expected_descriptor = if managed {
        let Some(expected) = store
            .load_descriptor(descriptor.scene_id)?
            .filter(|current| current.generation == descriptor.generation)
        else {
            return Ok(None);
        };
        if expected.schema_version != descriptor.schema_version
            || expected.config_hash != descriptor.config_hash
            || expected.source_stamp != descriptor.source_stamp
            || expected
                .source_content_hash
                .zip(caller_source_content_hash)
                .is_some_and(|(expected_hash, caller_hash)| expected_hash != caller_hash)
        {
            return Ok(None);
        }
        Some(expected)
    } else {
        None
    };
    let scene_path =
        crate::project::scene::authoring::scene_path(project_root, descriptor.scene_id);
    let live = usd_bevy::LiveStage::open_document(&scene_path)
        .context("capture Scene source before extraction")?;
    let revision_identity = super::super::identity::scene_revision_identity_from_snapshot(
        project_root,
        descriptor.scene_id,
        viewport_protocol::RuntimeProfile::NativeMedium,
        descriptor.config_hash,
        &live,
    )
    .context("qualify captured Scene cache revision")?;
    if let Some(expected_hash) = caller_source_content_hash {
        ensure!(
            expected_hash == revision_identity.source_closure_digest,
            "Scene source changed before cache build"
        );
    }
    if managed && super::super::sync::qualified_cache_root(project_root, false)?.is_none() {
        return Ok(None);
    }
    let revision_store = super::super::retention::ImmutableRevisionStore::new(project_root);
    let reused = super::super::sync::with_cache_lock(project_root, "revision", || {
        let Some(verified) = revision_store.load_verified_revision(&revision_identity)? else {
            return Ok(None);
        };
        let pin = super::super::retention::CachePinGuard::acquire(
            project_root,
            vec![verified.record.revision_key.clone()],
            verified.record.referenced_blobs.clone(),
        )?;
        let scene_objects = store.object_store(descriptor.scene_id)?;
        revision_store.materialize_blobs_to(&verified.record.referenced_blobs, &scene_objects)?;
        let mut index = verified.index;
        index.generation = descriptor.generation;
        let mut spatial = verified.spatial;
        spatial.generation = descriptor.generation;
        Ok(Some((index, spatial, pin)))
    })?;
    let (index, spatial, build_pin, build_stats) = if let Some((index, spatial, pin)) = reused {
        let stats = super::super::scene::update::IncrementalBuildStats {
            used_incremental: true,
            geometry_blobs_reused: index
                .entries
                .iter()
                .filter(|entry| entry.geometry.is_some())
                .count(),
            material_blobs_reused: index
                .entries
                .iter()
                .filter(|entry| entry.material.is_some())
                .count(),
            animation_blobs_reused: index
                .entries
                .iter()
                .filter(|entry| entry.animation.is_some())
                .count(),
            ..Default::default()
        };
        (index, spatial, pin, stats)
    } else if let Some(hint) = delta_hint.filter(|hint| hint.targets_revision(&revision_identity))
        && let Some(base_digest) = hint.base_revision_identity
    {
        // Load and pin the verified immutable base revision under the common
        // cache lock so GC cannot collect base blobs while we build incrementally.
        let base_pinned = super::super::sync::with_cache_lock(project_root, "revision", || {
            let Some(base) =
                revision_store.load_verified_revision_by_key(&base_digest.to_hex(), None)?
            else {
                return Ok(None);
            };
            let mut revision_keys = vec![revision_identity.storage_key()];
            if base.record.revision_key != revision_identity.storage_key() {
                revision_keys.push(base.record.revision_key.clone());
            }
            let pin = super::super::retention::CachePinGuard::acquire(
                project_root,
                revision_keys,
                base.record.referenced_blobs.clone(),
            )?;
            Ok(Some((base, pin)))
        })?;
        if let Some((base, pin)) = base_pinned {
            let (index, spatial, stats) =
                super::super::scene::update::build_scene_cache_index_incremental_from_snapshot(
                    project_root,
                    descriptor.scene_id,
                    descriptor.generation,
                    &live,
                    &base,
                    &revision_identity,
                    hint,
                )?;
            (index, spatial, pin, stats)
        } else {
            let pin = super::super::retention::CachePinGuard::acquire(
                project_root,
                vec![revision_identity.storage_key()],
                Vec::new(),
            )?;
            let (index, spatial) =
                super::super::scene::build::build_scene_cache_index_from_snapshot(
                    project_root,
                    descriptor.scene_id,
                    descriptor.generation,
                    &live,
                )?;
            let stats = super::super::scene::update::IncrementalBuildStats::full_fallback(
                super::super::changes::FullRebuildReason::MissingBaseRevision,
                &index,
            );
            (index, spatial, pin, stats)
        }
    } else {
        // Register protection before extracting. Extraction writes only to the
        // retained per-Scene pool; the shared pool is populated under the lock.
        let pin = super::super::retention::CachePinGuard::acquire(
            project_root,
            vec![revision_identity.storage_key()],
            Vec::new(),
        )?;
        let (index, spatial) = super::super::scene::build::build_scene_cache_index_from_snapshot(
            project_root,
            descriptor.scene_id,
            descriptor.generation,
            &live,
        )?;
        let reason = if delta_hint.is_some() {
            super::super::changes::FullRebuildReason::UnqualifiedChangeChain
        } else {
            super::super::changes::FullRebuildReason::MissingBaseRevision
        };
        let stats =
            super::super::scene::update::IncrementalBuildStats::full_fallback(reason, &index);
        (index, spatial, pin, stats)
    };
    let payload_bytes = index
        .entries
        .iter()
        .map(|entry| {
            entry.geometry.as_ref().map_or(0, |blob| blob.byte_size)
                + entry.material.as_ref().map_or(0, |blob| blob.byte_size)
                + entry.animation.as_ref().map_or(0, |blob| blob.byte_size)
        })
        .sum();
    let mut descriptor = expected_descriptor.as_ref().unwrap_or(descriptor).clone();
    if descriptor.state == SceneCacheState::Building && caller_state != SceneCacheState::Building {
        descriptor.state = caller_state;
    }
    if descriptor.source_content_hash.is_none() {
        descriptor.source_content_hash = caller_source_content_hash;
    }
    descriptor.revision_identity = Some(revision_identity.digest());
    if descriptor.source_content_hash.is_none() {
        descriptor.source_content_hash = Some(revision_identity.source_closure_digest);
    }
    descriptor.prim_count = index.entries.len() as u64;
    descriptor.cacheable_count =
        index.entries.iter().filter(|entry| entry.cacheable).count() as u64;
    descriptor.estimated_cpu_bytes = payload_bytes;
    descriptor.estimated_gpu_bytes = payload_bytes;
    if let Some(expected) = descriptor.source_content_hash {
        let target = super::super::ProjectCacheTarget::Scene {
            id: descriptor.scene_id.to_string(),
        };
        ensure!(
            crate::project::assets::closure::target_content_hash(project_root, &target)?
                == expected,
            "Scene source changed during cache build"
        );
    }
    // Build the temporal domain from the same sealed source on every
    // publication, including immutable revision reuse and incremental updates.
    let timeline = super::super::scene::payload::SceneTimelineDomain::from_stage(&live.stage, true)
        .map_err(|error| log::warn!("[project-cache] timeline component unavailable: {error:#}"))
        .ok();
    let rigid_playback = timeline.and_then(|domain| {
        super::super::scene::rigid_playback::RigidScenePlayback::prepare(
            &live.stage,
            &index,
            domain,
        )
        .unwrap_or_else(|error| {
            log::debug!("[project-cache] rigid playback requires canonical source: {error:#}");
            None
        })
    });
    // Use the host's semantic profile for this optional sidecar. The
    // geometry descriptor and its runtime configuration are independent.
    let semantic = SemanticExtractor::new(SemanticConfig::for_nvidia_revit_connector())
        .extract(
            &live.stage,
            usd_model::SnapshotSource::Working {
                session: "scene-cache".to_owned(),
                live_revision: 0,
            },
        )
        .map_err(|error| log::warn!("[project-cache] BIM component unavailable: {error:#}"))
        .ok();
    let prepared_mirrors = if mirror_qualification.active_profile().is_some() {
        LayerMirrorStore::with_qualification(project_root, mirror_qualification.clone())
            .warm_mirrors_for_sealed_stage(
                descriptor.scene_id,
                descriptor.generation,
                &revision_identity,
                &live,
            )
            .map_err(|error| {
                log::warn!("[project-cache] layer binary mirrors unavailable: {error:#}")
            })
            .ok()
    } else {
        None
    };
    if let Some(mirrors) = prepared_mirrors.as_ref() {
        log::debug!(
            "[project-cache] warmed layer binary mirrors for scene {}: eligible={} generated={} reused={} skipped={} bytes={}",
            descriptor.scene_id,
            mirrors.stats.eligible_layers,
            mirrors.stats.generated_layers,
            mirrors.stats.reused_layers,
            mirrors.stats.skipped_layers,
            mirrors.stats.total_artifact_bytes,
        );
    }
    // The test/production observer runs outside every cache transaction.
    observer.before_publish(project_root);
    let committed = super::super::sync::with_cache_lock(project_root, "publish", || {
        let target = super::super::ProjectCacheTarget::Scene {
            id: descriptor.scene_id.to_string(),
        };
        if super::super::sync::TombstoneStore::new(project_root)
            .is_retired_at(&target, descriptor.generation)?
        {
            return Ok(false);
        }
        if managed
            && store.load_descriptor(descriptor.scene_id)?.as_ref() != expected_descriptor.as_ref()
        {
            return Ok(false);
        }
        let pending = super::super::sync::PendingIntentStore::new(project_root);
        // The unmanaged entry point cannot bypass managed Ready authorization.
        let requires_desired = managed
            || (descriptor.state == SceneCacheState::Ready && store.has_managed_manifest()?);
        if requires_desired && !store.matches_desired_revision(&descriptor)? {
            return Ok(false);
        }
        let latest = super::super::identity::compute_scene_revision_identity(
            project_root,
            descriptor.scene_id,
            viewport_protocol::RuntimeProfile::NativeMedium,
            descriptor.config_hash,
        )?;
        ensure!(
            latest == revision_identity,
            "Scene source or composition changed during cache build"
        );
        let scene_objects = store.object_store(descriptor.scene_id)?;
        let mut own_pins = vec![build_pin.pin_id()];
        if let Some(mirrors) = prepared_mirrors.as_ref() {
            own_pins.extend(mirrors.pin_ids());
        }
        let mirror_blobs: &[usd_model::BlobId] = prepared_mirrors
            .as_ref()
            .map_or(&[], |mirrors| mirrors.blob_ids.as_slice());
        let mirror_roots = revision_store.store_verified_revision_for_build_with_mirrors(
            &revision_identity,
            &descriptor,
            &index,
            &spatial,
            &scene_objects,
            &own_pins,
            mirror_blobs,
        )?;
        let published = if let Some(expected) = expected_descriptor.as_ref() {
            let Some(published) =
                store.publish_generation_if_current(expected, &descriptor, &index, &spatial)?
            else {
                return Ok(false);
            };
            published
        } else {
            store.publish_generation(&descriptor, &index, &spatial)?
        };
        let mirror_store =
            LayerMirrorStore::with_qualification(project_root, mirror_qualification.clone());
        let mirror_roots_ready = matches!(
            mirror_roots,
            super::super::retention::OptionalMirrorRootAttachment::Attached
                | super::super::retention::OptionalMirrorRootAttachment::AlreadyRooted
        );
        if let Some(mirrors) = prepared_mirrors.as_ref().filter(|_| mirror_roots_ready) {
            match mirror_store.publish_scene_mirrors_if_current(&published, &mirrors.record) {
                Ok(_) => {}
                Err(error) => {
                    log::warn!(
                        "[project-cache] binary mirror binding publication failed: {error:#}"
                    );
                    if let Err(clear_error) =
                        mirror_store.clear_obsolete_scene_mirrors_if_current(&published)
                    {
                        log::warn!(
                            "[project-cache] obsolete binary mirror sidecar cleanup failed: {clear_error:#}"
                        );
                    }
                }
            }
        } else {
            if let super::super::retention::OptionalMirrorRootAttachment::Unavailable(ref reason) =
                mirror_roots
            {
                log::warn!(
                    "[project-cache] skipping scene binary mirror publication because retained mirror roots are unavailable: {reason}"
                );
            }
            if let Err(clear_error) =
                mirror_store.clear_obsolete_scene_mirrors_if_current(&published)
            {
                log::warn!(
                    "[project-cache] obsolete binary mirror sidecar cleanup failed: {clear_error:#}"
                );
            }
        }
        if let Some(domain) = timeline.as_ref() {
            if let Err(error) = store.publish_timeline_domain(&published, domain) {
                log::warn!("[project-cache] timeline component publication failed: {error:#}");
            }
        }
        if let Some(playback) = rigid_playback.as_ref() {
            if let Err(error) = store.publish_rigid_playback(&published, playback) {
                log::warn!("[project-cache] rigid playback publication failed: {error:#}");
            }
        }
        if let Some(snapshot) = semantic.as_ref() {
            if let Err(error) = store.publish_bim_snapshot(&published, snapshot) {
                log::warn!("[project-cache] BIM component publication failed: {error:#}");
            }
        }
        if let Err(error) = super::super::identity::remember_scene_source_qualification(
            project_root,
            descriptor.scene_id,
            &revision_identity,
            &live,
        ) {
            // Source fallback is always available. Registry failure must not
            // roll back a successfully published, independently verified cache.
            log::warn!("[project-cache] source qualification record unavailable: {error:#}");
        }
        pending.acknowledge_if_generation(
            &target,
            descriptor.generation,
            descriptor.revision_identity,
        )?;
        Ok(true)
    })?;
    drop(prepared_mirrors);
    drop(build_pin);
    if !committed {
        return Ok(None);
    }
    publish_current_project_cache_lookup(project_root)?;
    if managed {
        let source =
            crate::project::scene::authoring::scene_path(project_root, descriptor.scene_id);
        super::super::preparation::prepare_document_assembly(project_root, &source);
    }
    Ok(Some((index, build_stats)))
}
#[cfg(test)]
#[path = "../../../tests/unit/project/cache/warming/runtime_tests.rs"]
mod tests;
pub(crate) fn publish_project_cache_lookup(
    project_root: &Path,
    lookup: &ProjectCacheLookup,
) -> Result<Vec<u8>> {
    let payload = ProjectCacheIndexV2 {
        schema_version: PROJECT_CACHE_INDEX_SCHEMA_VERSION,
        generations: lookup.persistent_generations(),
        rows: lookup.persistent_rows(),
    };
    let bytes = serde_json::to_vec(&payload).context("encode Project cache index")?;
    let layout = crate::project::storage::ProjectStorageLayout::new(project_root);
    let path = layout.project_cache_index_path();
    if super::super::sync::qualify_cache_file(&path, false)?
        && fs::read(&path).is_ok_and(|current| current == bytes)
    {
        return Ok(bytes);
    }
    let parent = path
        .parent()
        .context("Project cache index has no parent directory")?;
    super::super::sync::qualify_cache_directory(parent, true)?;
    let temporary = parent.join(format!(".project-index.{}.tmp", Uuid::new_v4()));
    super::super::sync::write_bytes_atomic_durable(&temporary, &path, &bytes)
        .context("publish Project cache index")?;
    Ok(bytes)
}
pub(crate) fn publish_current_project_cache_lookup(project_root: &Path) -> Result<Vec<u8>> {
    super::super::sync::with_cache_lock(project_root, "lookup", || {
        let lookup = qualified_project_lookup(project_root)?;
        publish_project_cache_lookup(project_root, &lookup)
    })
}

fn qualified_project_lookup(project_root: &Path) -> Result<ProjectCacheLookup> {
    let manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(project_root)?;
    let store = SceneCacheStore::new(project_root);
    let mut indexes = Vec::new();
    for scene in manifest.scenes() {
        if let Some(activation) = store.load_activation_for_repair(scene.id)? {
            indexes.push(activation.index);
        }
    }
    ProjectCacheLookup::from_scene_indexes(&indexes)
}

/// Verify persisted lookup metadata against current qualified Scene identities.
/// Missing resources may still be repaired by the dedicated demand owner.
pub(crate) fn load_published_project_cache_lookup(
    project_root: &Path,
) -> Result<Option<ProjectCacheLookup>> {
    if super::super::sync::cache_invalidation_barrier(project_root)? {
        return Ok(None);
    }
    let path =
        crate::project::storage::ProjectStorageLayout::new(project_root).project_cache_index_path();
    if !super::super::sync::qualify_cache_file(&path, false)? {
        return Ok(None);
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let persisted: ProjectCacheIndexV2 =
        serde_json::from_slice(&bytes).context("decode Project cache index")?;
    ensure!(
        persisted.schema_version == PROJECT_CACHE_INDEX_SCHEMA_VERSION,
        "unsupported Project cache index schema version {}",
        persisted.schema_version
    );
    let expected = qualified_project_lookup(project_root)?;
    if persisted.generations != expected.persistent_generations()
        || persisted.rows != expected.persistent_rows()
    {
        return Ok(None);
    }
    Ok(Some(ProjectCacheLookup::from_persistent_rows(
        persisted.generations,
        persisted.rows,
    )?))
}
