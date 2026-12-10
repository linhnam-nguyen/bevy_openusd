//! Disposable cached geometry for warm scene activation while the previous stage is leased.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bevy::asset::{Assets, Handle};
use bevy::camera::visibility::RenderLayers;
use bevy::camera::{Camera, Camera3d, RenderTarget};
use bevy::mesh::{Mesh, Mesh3d};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::{Component, Entity, Image, Resource, Transform, Vec3, World};
use bevy::render::renderer::RenderDevice;
use usd_bevy::{LiveStage, ProgressiveProjectionState, ProjectionReadiness, ProjectionSeed};

use crate::cache::SceneCacheStore;
use crate::cache::blobs;
use crate::cache::contract::{SceneCacheActivation, SceneCacheEntryKind, SceneCacheState};
use crate::cache::retention::CachePinGuard;
use crate::cache::scene::payload::SceneTimelineDomain;
use crate::cache::scene::rigid_playback::RigidScenePlayback;
use crate::document::runtime::payload::{RuntimeMaterialBlob, RuntimeTexturePayload};
use crate::viewport::rendering::offscreen::OffscreenTarget;
use crate::viewport::stage::CandidateReadModel;
use crate::viewport::stage::SceneCachePresentation;
use viewport_protocol::TimelinePlaybackReadiness;

use super::projection;
use super::spatial::{self, SceneSpatialPayload};
use super::worker;
use super::{PayloadLoadMask, ResidencyReason, ScenePayloadCatalog};

/// The warm preview is an optional fast path for modest, static cached geometry.
const PREVIEW_GEOMETRY_BUDGET: u64 = 16 * 1024 * 1024;
// Independent bound for optional canonical CPU mesh seeds. A large scene can
// reuse a subset without admitting a large disposable warm preview.
const CANONICAL_SEED_BUDGET: u64 = 128 * 1024 * 1024;

fn admit_canonical_seed(bytes: &mut u64, size: u64) -> bool {
    let next = bytes.saturating_add(size);
    if next > CANONICAL_SEED_BUDGET {
        return false;
    }
    *bytes = next;
    true
}
const PREVIEW_RENDER_WAIT: Duration = Duration::from_millis(300);
const PREVIEW_LAYER: usize = 31;

#[derive(Component)]
pub(crate) struct WarmPreviewMesh;

struct PreparedOccurrence {
    payload: SceneSpatialPayload,
    prim_path: String,
    mesh: Mesh,
    local_extent: ([f32; 3], [f32; 3]),
}

struct PreparedRigidPlayback {
    playback: RigidScenePlayback,
    source: std::path::PathBuf,
    proof: usd_bevy::live::SourceFingerprint,
}

pub(crate) struct PreparedCachePreview {
    occurrences: Vec<PreparedOccurrence>,
    materials: Vec<(String, RuntimeMaterialBlob)>,
    textures: Vec<(String, RuntimeTexturePayload)>,
    preview_materials: bool,
    rigid: Option<PreparedRigidPlayback>,
    pin: CachePinGuard,
}

impl PreparedCachePreview {
    pub(crate) fn prepare(
        root: &Path,
        cache: &SceneCacheActivation,
        pin: &mut Option<CachePinGuard>,
        mut preview_materials: bool,
    ) -> Result<Option<Self>> {
        let ready_descriptor = cache.descriptor.state == SceneCacheState::Ready;
        // Managed warming normally publishes Partial geometry coverage. A
        // separately qualified rigid sidecar can still cover the entire pose.
        let may_have_complete_pose =
            preview_materials && cache.descriptor.state == SceneCacheState::Partial;
        if pin.is_none()
            || !(ready_descriptor || may_have_complete_pose)
            || cache.descriptor.config_hash
                != crate::cache::hydration::default_project_cache_config_hash()
        {
            bevy::log::info!(scene = %cache.descriptor.scene_id, state = ?cache.descriptor.state,
                pinned = pin.is_some(), "[project-loading] mesh_seed_cache_ineligible");
            return Ok(None);
        }
        let presentation = SceneCachePresentation::from_activation(cache);
        let catalog =
            ScenePayloadCatalog::from_presentation(&presentation).map_err(anyhow::Error::msg)?;
        let entries: HashMap<_, _> = presentation
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (&entry.address, index))
            .collect();
        let payloads = spatial::scene_payloads(&presentation.entries);
        let mut eligible = Vec::new();
        let mut bytes = 0u64;
        for payload in payloads {
            let Some(&index) = entries.get(&payload.address) else {
                continue;
            };
            let entry = &presentation.entries[index];
            let SceneCacheEntryKind::OwnedPrim { prim_path } = &entry.kind else {
                continue;
            };
            if !visible_in_cache(&presentation, index) {
                continue;
            }
            if entry.animation.is_some() {
                preview_materials = false;
                continue;
            }
            if !admit_canonical_seed(&mut bytes, payload.cpu_bytes) {
                preview_materials = false;
                continue;
            }
            if bytes > PREVIEW_GEOMETRY_BUDGET {
                preview_materials = false;
            }
            let bounds = entry.bounds.context("missing cache bounds")?;
            let local_extent = (
                bounds.min.map(|value| value as f32),
                bounds.max.map(|value| value as f32),
            );
            eligible.push((
                payload,
                prim_path.clone(),
                entry.geometry.as_ref().context("missing cache geometry")?,
                local_extent,
            ));
        }
        if eligible.is_empty() {
            bevy::log::info!(scene = %cache.descriptor.scene_id,
                "[project-loading] mesh_seed_no_eligible_geometry");
            return Ok(None);
        }
        let scene_store = SceneCacheStore::new(root);
        let domain = scene_store
            .load_timeline_domain(&cache.descriptor)
            .ok()
            .flatten();
        let rigid = if preview_materials {
            prepare_rigid_playback(root, cache, domain, &eligible).unwrap_or_else(|error| {
                bevy::log::debug!("[project-cache] cached rigid playback unavailable: {error:#}");
                None
            })
        } else {
            None
        };
        if !ready_descriptor && rigid.is_none() {
            return Ok(None);
        }
        // A known animated Scene without a complete supported pose set uses
        // canonical fallback, not a misleading static warm-preview frame.
        if domain.is_some_and(|domain| domain.end_time_code > domain.start_time_code)
            && rigid.is_none()
        {
            preview_materials = false;
        }
        let store = scene_store.object_store(cache.descriptor.scene_id)?;
        let mut occurrences = Vec::with_capacity(eligible.len());
        let mut descriptors = Vec::with_capacity(eligible.len());
        for (payload, prim_path, geometry, local_extent) in eligible {
            let mesh = blobs::get_mesh(&store, &geometry.blob_id)?
                .context("warm preview mesh is absent")?;
            if let Some(descriptor) = catalog
                .descriptors_for(payload.payload_key)
                .iter()
                .find(|descriptor| descriptor.address == payload.address)
            {
                descriptors.push(descriptor.clone());
            }
            occurrences.push(PreparedOccurrence {
                payload,
                prim_path,
                mesh,
                local_extent,
            });
        }
        let (materials, textures) = if preview_materials {
            match worker::load_cached_scene_payloads(
                root,
                PayloadLoadMask::for_reason(ResidencyReason::CameraNear),
                &descriptors,
                &std::collections::HashSet::new(),
            ) {
                Ok(loaded) => (loaded.materials, loaded.textures),
                Err(error) => {
                    // Material preparation is only for the disposable preview;
                    // retain validated geometry for canonical mesh projection.
                    bevy::log::info!(%error, "[project-loading] warm_preview_material_fallback");
                    preview_materials = false;
                    (Vec::new(), Vec::new())
                }
            }
        } else {
            (Vec::new(), Vec::new())
        };
        if !ready_descriptor && !preview_materials {
            return Ok(None);
        }
        bevy::log::info!(scene = %cache.descriptor.scene_id, seeds = occurrences.len(),
            bytes, preview_materials, "[project-loading] mesh_seeds_prepared");
        Ok(Some(Self {
            occurrences,
            materials,
            textures,
            preview_materials,
            rigid: if preview_materials { rigid } else { None },
            pin: pin.take().context("Scene cache pin disappeared")?,
        }))
    }

    pub(crate) fn supports_presentation(&self) -> bool {
        self.preview_materials
    }

    pub(crate) fn has_rigid_playback(&self) -> bool {
        self.rigid.is_some()
    }

    // Only call after canonical revision and installed cache generation match.
    // Allocate owned handles, not evictable residency or generated LOD handles.
    pub(crate) fn reuse_meshes(self, world: &mut World) {
        if !world.contains_resource::<Assets<Mesh>>()
            || !world.contains_resource::<ProjectionSeed>()
        {
            return;
        }
        let count = self.occurrences.len();
        for occurrence in self.occurrences {
            let handle = world.resource_mut::<Assets<Mesh>>().add(occurrence.mesh);
            world.resource_mut::<ProjectionSeed>().insert_mesh(
                occurrence.prim_path,
                handle,
                Some(occurrence.local_extent),
            );
        }
        bevy::log::info!("[project-loading] cold_cache_mesh_seeds={count}");
    }
}

fn prepare_rigid_playback(
    root: &Path,
    cache: &SceneCacheActivation,
    domain: Option<SceneTimelineDomain>,
    eligible: &[(
        SceneSpatialPayload,
        String,
        &crate::cache::contract::SceneCacheBlobRef,
        ([f32; 3], [f32; 3]),
    )],
) -> Result<Option<PreparedRigidPlayback>> {
    let store = SceneCacheStore::new(root);
    let Some(playback) = store.load_rigid_playback(&cache.descriptor)? else {
        return Ok(None);
    };
    if Some(playback.domain) != domain
        || playback.track_count() != eligible.len()
        || !eligible
            .iter()
            .all(|(_, path, geometry, _)| playback.matches_geometry(path, &geometry.blob_id.0))
    {
        return Ok(None);
    }
    let Some((identity, proof)) = crate::cache::identity::load_scene_source_qualification(
        root,
        cache.descriptor.scene_id,
        viewport_protocol::RuntimeProfile::NativeMedium,
        cache.descriptor.config_hash,
    )?
    else {
        return Ok(None);
    };
    if cache.descriptor.revision_identity != Some(identity.digest())
        || cache.descriptor.source_content_hash != Some(identity.source_closure_digest)
        || !store.read_metadata_descriptor_is_current(&cache.descriptor)
    {
        return Ok(None);
    }
    let source = crate::project::scene::authoring::scene_path(root, cache.descriptor.scene_id);
    proof.validate_current(&source)?;
    Ok(Some(PreparedRigidPlayback {
        playback,
        source,
        proof,
    }))
}

fn visible_in_cache(presentation: &SceneCachePresentation, index: usize) -> bool {
    let mut next = Some(index);
    while let Some(index) = next {
        let Some(entry) = presentation.entries.get(index) else {
            return false;
        };
        if !entry.hierarchy.metadata_populated || !entry.hierarchy.authored_visible {
            return false;
        }
        next = entry.parent.map(|parent| parent as usize);
    }
    true
}

#[derive(Resource)]
pub(crate) struct WarmScenePreview {
    pub(crate) activation: u64,
    pub(crate) camera: Entity,
    previous_session: Option<u64>,
    expires: Instant,
    cameras: Vec<Entity>,
    entities: Vec<Entity>,
    meshes: Vec<(String, Handle<Mesh>, ([f32; 3], [f32; 3]))>,
    rigid: Option<RigidScenePlayback>,
    rigid_bindings: Vec<(Entity, String)>,
    first_tick: bool,
    _pin: CachePinGuard,
}

impl WarmScenePreview {
    pub(crate) fn install(
        world: &mut World,
        activation: u64,
        prepared: PreparedCachePreview,
    ) -> std::result::Result<(), CachePinGuard> {
        let PreparedCachePreview {
            occurrences,
            materials,
            textures,
            pin,
            rigid,
            ..
        } = prepared;
        if rigid
            .as_ref()
            .is_some_and(|rigid| rigid.proof.validate_current(&rigid.source).is_err())
        {
            return Err(pin);
        }
        let rigid = rigid.map(|prepared| prepared.playback);
        let stage_session = world.get_non_send::<LiveStage>().map(LiveStage::session_id);
        if (stage_session.is_none() && rigid.is_none())
            || stage_session.is_some_and(|session| {
                !world
                    .get_resource::<ProgressiveProjectionState>()
                    .is_some_and(|projection| {
                        projection.session_id() == Some(session)
                            && projection.readiness() == ProjectionReadiness::Ready
                    })
            })
            || !world.contains_resource::<OffscreenTarget>()
            || !world.contains_resource::<Assets<Image>>()
            || !world.contains_resource::<Assets<Mesh>>()
            || !world.contains_resource::<Assets<StandardMaterial>>()
        {
            return Err(pin);
        }
        let output = world.resource::<OffscreenTarget>().image_handle.clone();
        let cameras: Vec<_> = world
            .query::<(Entity, &Camera, &Camera3d, &RenderTarget)>()
            .iter(world)
            .filter_map(|(entity, camera, _, target)| {
                (camera.is_active && target.as_image() == Some(&output)).then_some(entity)
            })
            .collect();
        if cameras.is_empty() {
            return Err(pin);
        }
        // Prepare the actual initial pose before allocating or presenting any
        // preview entity. Every mesh of a playable preview is pinned together.
        let initial_poses = occurrences
            .iter()
            .map(|occurrence| {
                if let Some(playback) = rigid.as_ref() {
                    playback.sample(&occurrence.prim_path, playback.domain.start_time_code)
                } else {
                    Some(projection::transform_for_cache(
                        &occurrence.payload.transform,
                    ))
                }
            })
            .collect::<Option<Vec<_>>>();
        let Some(initial_poses) = initial_poses else {
            return Err(pin);
        };
        let Some(camera_transform) = preview_camera(&occurrences, &initial_poses, rigid.as_ref())
        else {
            return Err(pin);
        };
        let (images, material_values) = match prepare_materials(world, textures, materials) {
            Ok(values) => values,
            Err(error) => {
                bevy::log::debug!("[project-cache] warm material preview unavailable: {error:#}");
                return Err(pin);
            }
        };
        if let Some(stage) = world.get_non_send::<LiveStage>() {
            if !stage.try_freeze_authoring() {
                return Err(pin);
            }
        }

        for &entity in &cameras {
            if let Some(mut camera) = world.get_mut::<Camera>(entity) {
                camera.is_active = false;
            }
        }
        let layer = RenderLayers::layer(PREVIEW_LAYER);
        let camera = world
            .spawn((
                Camera3d::default(),
                RenderTarget::Image(output.into()),
                camera_transform,
                layer.clone(),
            ))
            .id();
        let mut entities = vec![camera];
        let fallback = world
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial {
                unlit: true,
                ..Default::default()
            });
        let mut material_handles: HashMap<_, _> = material_values
            .into_iter()
            .map(|(path, material)| {
                (
                    path,
                    world
                        .resource_mut::<Assets<StandardMaterial>>()
                        .add(material),
                )
            })
            .collect();
        let mut meshes = Vec::new();
        let mut rigid_bindings = Vec::new();
        for (occurrence, initial_pose) in occurrences.into_iter().zip(initial_poses) {
            let mesh = world.resource_mut::<Assets<Mesh>>().add(occurrence.mesh);
            let material = material_handles
                .remove(&occurrence.prim_path)
                .unwrap_or_else(|| fallback.clone());
            let entity = world
                .spawn((
                    Mesh3d(mesh.clone()),
                    MeshMaterial3d(material),
                    WarmPreviewMesh,
                    initial_pose,
                    layer.clone(),
                ))
                .id();
            entities.push(entity);
            if rigid.is_some() {
                rigid_bindings.push((entity, occurrence.prim_path.clone()));
            }
            meshes.push((occurrence.prim_path, mesh, occurrence.local_extent));
        }
        // The prepared material values and entities own the needed texture handles.
        drop(images);
        world.insert_resource(Self {
            activation,
            camera,
            previous_session: stage_session,
            expires: Instant::now() + PREVIEW_RENDER_WAIT,
            cameras,
            entities,
            meshes,
            rigid,
            rigid_bindings,
            first_tick: true,
            _pin: pin,
        });
        Ok(())
    }

    pub(crate) fn cached_domain(world: &World, activation: u64) -> Option<SceneTimelineDomain> {
        world
            .get_resource::<Self>()
            .filter(|preview| preview.activation == activation)
            .and_then(|preview| preview.rigid.as_ref().map(|rigid| rigid.domain))
    }

    pub(crate) fn waiting_for_source(world: &World, activation: u64) -> bool {
        world.get_resource::<Self>().is_some_and(|preview| {
            preview.activation == activation
                && preview.rigid.is_some()
                && Instant::now() < preview.expires
        })
    }

    /// Candidate owns the sole active playhead; only isolated preview entities
    /// receive these cached writes. All required tracks/meshes are pinned until
    /// retirement, so there is no mid-preview eviction or partial pose admission.
    pub(crate) fn update_cached_playback(world: &mut World) {
        let Some(preview) = world.get_resource::<Self>() else {
            return;
        };
        let Some(playback) = preview.rigid.as_ref() else {
            return;
        };
        let Some(candidate) = world.get_resource::<CandidateReadModel>() else {
            return;
        };
        if candidate.info.activation_generation != preview.activation
            || !candidate.cached_playback_ready()
        {
            return;
        }
        let Some(mut clock) = candidate.cached_clock() else {
            return;
        };
        if !preview.first_tick {
            let delta = world
                .get_resource::<bevy::prelude::Time>()
                .map_or(0.0, |time| time.delta_secs_f64());
            crate::animation::advance_looping_playback(&mut clock, delta);
        }
        let poses = preview
            .rigid_bindings
            .iter()
            .map(|(entity, path)| {
                if world.get::<WarmPreviewMesh>(*entity).is_none()
                    || world.get::<Transform>(*entity).is_none()
                {
                    return None;
                }
                playback
                    .sample(path, clock.current_time_code())
                    .map(|pose| (*entity, pose))
            })
            .collect::<Option<Vec<_>>>();
        if let Some(poses) = poses {
            for (entity, pose) in poses {
                if let Some(mut transform) = world.get_mut::<Transform>(entity) {
                    *transform = pose;
                }
            }
        } else {
            // Fail closed; do not partially write a pose or hand it to source.
            clock.playing = false;
            clock.playback_readiness = TimelinePlaybackReadiness::Unavailable;
        }
        if let Some(mut candidate) = world.get_resource_mut::<CandidateReadModel>() {
            if let Some(current) = candidate.cached_clock_mut() {
                *current = clock;
            }
        }
        world.resource_mut::<Self>().first_tick = false;
    }

    pub(crate) fn may_open(world: &World, activation: u64) -> bool {
        world.get_resource::<Self>().is_none_or(|preview| {
            preview.activation != activation
                || Instant::now() >= preview.expires
                || crate::viewport::rendering::offscreen::projection_readback::completed_preview(
                    world, activation,
                )
        })
    }

    pub(crate) fn take(world: &mut World, activation: u64) -> Option<Self> {
        if !world
            .get_resource::<Self>()
            .is_some_and(|preview| preview.activation == activation)
        {
            return None;
        }
        crate::viewport::rendering::offscreen::projection_readback::log_completed_preview(
            world, activation,
        );
        let preview = world.remove_resource::<Self>()?;
        for &entity in &preview.entities {
            let _ = world.despawn(entity);
        }
        for &entity in &preview.cameras {
            if let Some(mut camera) = world.get_mut::<Camera>(entity) {
                camera.is_active = true;
            }
        }
        if let Some(stage) = world.get_non_send::<LiveStage>()
            && Some(stage.session_id()) == preview.previous_session
        {
            stage.unfreeze_authoring();
        }
        Some(preview)
    }

    pub(crate) fn reuse_meshes(self, world: &mut World) {
        if let Some(mut seed) = world.get_resource_mut::<ProjectionSeed>() {
            for (path, mesh, extent) in self.meshes {
                seed.insert_mesh(path, mesh, Some(extent));
            }
        }
    }
}

type PreparedMaterials = (
    HashMap<String, Handle<Image>>,
    Vec<(String, StandardMaterial)>,
);

fn prepare_materials(
    world: &mut World,
    textures: Vec<(String, RuntimeTexturePayload)>,
    materials: Vec<(String, RuntimeMaterialBlob)>,
) -> Result<PreparedMaterials> {
    let decoded = textures
        .into_iter()
        .map(|(id, texture)| {
            Ok((
                id,
                texture.into_image(world.get_resource::<RenderDevice>())?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let handles: HashMap<_, _> = decoded
        .into_iter()
        .map(|(id, texture)| (id, world.resource_mut::<Assets<Image>>().add(texture)))
        .collect();
    let result = materials
        .iter()
        .map(|(path, value)| {
            let mut material = crate::cache::hydration::standard_material(value, &handles)?;
            material.unlit = true;
            Ok((path.clone(), material))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((handles, result))
}

fn preview_camera(
    occurrences: &[PreparedOccurrence],
    initial_poses: &[Transform],
    rigid: Option<&RigidScenePlayback>,
) -> Option<Transform> {
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for (occurrence, pose) in occurrences.iter().zip(initial_poses) {
        let (mesh_min, mesh_max) = if let Some(rigid) = rigid {
            let (translation_min, translation_max) =
                rigid.translation_bounds(&occurrence.prim_path)?;
            let (local_min, local_max) = occurrence.local_extent;
            let center = (Vec3::from_array(local_min) + Vec3::from_array(local_max)) * 0.5;
            let half = (Vec3::from_array(local_max) - Vec3::from_array(local_min)).abs() * 0.5;
            let centered = pose.rotation * (pose.scale * center);
            let scaled_half = pose.scale * half;
            let world_half = (pose.rotation * Vec3::X).abs() * scaled_half.x
                + (pose.rotation * Vec3::Y).abs() * scaled_half.y
                + (pose.rotation * Vec3::Z).abs() * scaled_half.z;
            (
                centered - world_half + translation_min,
                centered + world_half + translation_max,
            )
        } else {
            let bounds = occurrence.payload.bounds;
            (
                Vec3::from_array(bounds.min.map(|v| v as f32)),
                Vec3::from_array(bounds.max.map(|v| v as f32)),
            )
        };
        min = min.min(mesh_min);
        max = max.max(mesh_max);
    }
    let center = min.midpoint(max);
    let distance = (max - min).length().max(0.1) * 1.5;
    if !center.is_finite() || !distance.is_finite() {
        return None;
    }
    Some(
        Transform::from_translation(center + Vec3::new(1.0, 0.65, 1.0).normalize() * distance)
            .looking_at(center, Vec3::Y),
    )
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/residency/activation_preview_tests.rs"]
pub(crate) mod tests;
