//! Derive cap jobs from the current clipping/material owner, never authored USD.
use super::super::material_fence::accepted_variant_current;
use super::super::{SectionClipMaterial, SectionClipProjectionState};
use super::topology::{ClosedGeometry, qualify_mesh};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::{
    residency::GeneratedLodSource, scene::visualization::DisplayToggles,
};
use bevy::asset::{AssetEvent, AssetId};
use bevy::camera::visibility::RenderLayers;
use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass};
use bevy::mesh::morph::MeshMorphWeights;
use bevy::mesh::skinning::SkinnedMesh;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::route::{
    material::ProjectedSourceMaterial,
    volume::{VolumeRelation, classify_box},
};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::RenderMode;

// Opt-in local qualification; never advertise this as an accepted capability.
#[derive(Resource, Default)]
pub(crate) struct SectionCapQualification(pub(crate) bool);

#[derive(Clone)]
pub(super) struct Occurrence {
    pub(super) entity: Entity,
    pub(super) mesh_id: AssetId<Mesh>,
    pub(super) geometry: Arc<ClosedGeometry>,
    pub(super) world_from_local: Mat4,
    pub(super) planes: Vec<Vec4>,
    pub(super) color: Vec4,
}

#[derive(Resource, Clone, Default)]
pub(super) struct CapCandidates {
    pub(super) camera: Option<Entity>,
    pub(super) occurrences: Vec<Occurrence>,
}

pub(super) fn collect_caps(
    policy: Res<SectionCapQualification>,
    projection: Res<SectionClipProjectionState>,
    toggles: Res<DisplayToggles>,
    meshes: Res<Assets<Mesh>>,
    materials: Res<Assets<StandardMaterial>>,
    clips: Res<Assets<SectionClipMaterial>>,
    mut events: MessageReader<AssetEvent<Mesh>>,
    scene: Res<SceneAnchorIndex>,
    prim_meshes: Query<&UsdPrimRef, With<Mesh3d>>,
    cameras: Query<
        (
            Entity,
            &Camera,
            Option<&RenderLayers>,
            Option<&Msaa>,
            Has<DepthPrepass>,
            Has<DeferredPrepass>,
        ),
        With<Camera3d>,
    >,
    renderables: Query<
        (
            &Mesh3d,
            &GlobalTransform,
            &InheritedVisibility,
            Option<&RenderLayers>,
            &ProjectedSourceMaterial,
            &MeshMaterial3d<SectionClipMaterial>,
            &UsdPrimRef,
        ),
        (
            Without<SkinnedMesh>,
            Without<MeshMorphWeights>,
            Without<GeneratedLodSource>,
            Without<UsdPrototypePart>,
            Without<UsdMeshSubsetPart>,
        ),
    >,
    mut cache: Local<HashMap<AssetId<Mesh>, Option<Arc<ClosedGeometry>>>>,
    mut result: ResMut<CapCandidates>,
) {
    result.camera = None;
    result.occurrences.clear();
    for event in events.read() {
        match event {
            AssetEvent::Added { id } | AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
                cache.remove(id);
            }
            _ => {}
        }
    }
    if !policy.0 || toggles.renderer.render_mode != RenderMode::Shaded {
        cache.clear();
        return;
    }
    let mut active = cameras.iter().filter(|(_, camera, ..)| camera.is_active);
    let Some((camera, _, camera_layers, msaa, prepass, deferred)) = active.next() else {
        return;
    };
    if active.next().is_some()
        || prepass
        || deferred
        || msaa.is_some_and(|samples| samples.samples() != 1)
    {
        return;
    }
    result.camera = Some(camera);
    let default_layers = RenderLayers::default();
    let camera_layers = camera_layers.unwrap_or(&default_layers);
    let mut used = HashSet::new();
    // A material-subset or proxy route must not be mistaken for a complete
    // source solid. Admit only unique direct prim mesh occurrences in the trial.
    let mut prim_counts = HashMap::<&str, usize>::new();
    for prim in &prim_meshes {
        *prim_counts.entry(prim.path.as_str()).or_default() += 1;
    }
    for &entity in &projection.clipped_entities {
        if projection.is_excluded(entity) {
            continue;
        }
        let Ok((mesh, global, visible, layers, source, clipped, prim)) = renderables.get(entity)
        else {
            continue;
        };
        if prim_counts.get(prim.path.as_str()) != Some(&1)
            || scene
                .anchor_for(entity)
                .is_none_or(|anchor| scene.resolve(&anchor) != Some(entity))
        {
            continue;
        }
        if !visible.get() || !camera_layers.intersects(layers.unwrap_or(&default_layers)) {
            continue;
        }
        let (Some(material), Some(clip)) = (materials.get(&source.0), clips.get(&clipped.0)) else {
            continue;
        };
        let Some(key) = projection.active_materials.get(&entity) else {
            continue;
        };
        let section = projection.section_candidates.contains(&entity);
        let crop = projection.crop_candidates.contains(&entity);
        // A rejected transaction may leave its previous route alive. Never
        // construct caps from a newer relation and an older accepted wrapper.
        if projection.material_cache.get(key) != Some(&clipped.0)
            || key.authored != source.0.id()
            || key.recovery.is_some()
            || !materials.contains(key.route)
            || !accepted_variant_current(&projection, *key, &materials, clip)
            || key.clipped != section
            || key.cropped != crop
            || (clip.extension.clip.enabled != 0) != section
            || (clip.extension.clip.crop_enabled != 0) != crop
            || (section
                && projection.section_world_to_box != Some(clip.extension.clip.world_to_box))
            || (crop && projection.crop_world_to_box != Some(clip.extension.clip.world_to_crop))
            || material.alpha_mode != AlphaMode::Opaque
            || material.specular_transmission != 0.0
            || clip.extension.surface.inspection != 0
        {
            continue;
        }
        let world_from_local = global.to_matrix();
        let determinant = world_from_local.determinant();
        if !world_from_local.is_finite() || !determinant.is_finite() || determinant.abs() < 1e-12 {
            continue;
        }
        let id = mesh.0.id();
        used.insert(id);
        let Some(geometry) = cache
            .entry(id)
            .or_insert_with(|| meshes.get(&mesh.0).and_then(qualify_mesh).map(Arc::new))
            .clone()
        else {
            continue;
        };
        let planes = projection.occurrence_planes(entity);
        if planes.is_empty() {
            continue;
        }
        let center = geometry.min * 0.5 + geometry.max * 0.5;
        let half = geometry.max * 0.5 - geometry.min * 0.5;
        if classify_box(&planes, world_from_local, center, half) != VolumeRelation::Intersecting {
            continue;
        }
        result.occurrences.push(Occurrence {
            entity,
            mesh_id: id,
            geometry,
            world_from_local,
            planes,
            color: Vec4::from_array(material.base_color.to_linear().to_f32_array()),
        });
    }
    result
        .occurrences
        .sort_unstable_by_key(|occurrence| occurrence.entity);
    cache.retain(|id, _| used.contains(id));
}
