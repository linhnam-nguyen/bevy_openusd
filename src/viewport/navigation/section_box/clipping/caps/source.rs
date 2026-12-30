//! Derive cap jobs from the current clipping/material owner, never authored USD.
use super::super::material_fence::accepted_variant_current;
use super::super::{SectionClipMaterial, SectionClipProjectionState, SurfaceVariantKey};
use super::topology::{
    ClosedGeometry, MAX_STENCIL_TRIANGLES, extract_mesh_triangles, qualify_mesh, qualify_triangles,
};
use crate::viewport::presentation::ProductMaterialOverride;
use crate::viewport::rendering::residency::GeneratedLodSource;
use crate::viewport::rendering::scene::visualization::{DisplayToggles, UniformRenderMaterial};
use bevy::asset::{AssetEvent, AssetId};
use bevy::camera::visibility::RenderLayers;
use bevy::core_pipeline::prepass::DeferredPrepass;
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::system::SystemParam;
use bevy::math::DVec3;
use bevy::mesh::VertexAttributeValues;
use bevy::mesh::morph::MeshMorphWeights;
use bevy::mesh::skinning::SkinnedMesh;
use bevy::pbr::{MeshMaterial3d, StandardMaterial, StandardMaterialFlags};
use bevy::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::route::material::ProjectedSourceMaterial;
use usd_bevy::route::volume::{VolumeRelation, classify_box};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::RenderMode;

/// Per-frame safety ceiling on scissored `(occurrence, plane)` stencil jobs.
pub(super) const MAX_CAP_JOBS: usize = 2048;

/// Material shading attributes extracted from the active material route.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CapMaterialProps {
    pub(super) base_color: Vec4,
    pub(super) emissive: Vec4,
    pub(super) reflectance: Vec3,
    pub(super) perceptual_roughness: f32,
    pub(super) metallic: f32,
    pub(super) flags: u32,
}

#[derive(Clone)]
pub(super) struct Occurrence {
    pub(super) entity: Entity,
    pub(super) pick_entity: Entity,
    pub(super) geometry_id: u64,
    pub(super) geometry: Arc<ClosedGeometry>,
    pub(super) world_from_local: Mat4,
    pub(super) planes: Vec<Vec4>,
    pub(super) cap_planes: Vec<Vec4>,
    pub(super) material: CapMaterialProps,
}

/// Active per-frame solid section-cap jobs consumed by GPU rendering and picking.
#[derive(Resource, Clone, Default)]
pub(crate) struct CapCandidates {
    pub(super) camera: Option<Entity>,
    pub(super) occurrences: Vec<Occurrence>,
    pub(crate) revision: u64,
}

/// Truthful main-world runtime capability and uncapped surface counts.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CapRuntimeStatus {
    pub(crate) supported: bool,
    pub(crate) uncapped_surface_count: u32,
    capped_occurrence_count: u32,
}

#[derive(Clone)]
struct CachedGeometry {
    id: u64,
    geometry: Arc<ClosedGeometry>,
    vertex_color_rgb: Option<Vec3>,
}

#[derive(Clone)]
struct CachedCombinedGeometry {
    id: u64,
    geometry: Arc<ClosedGeometry>,
    dominant_mesh_id: AssetId<Mesh>,
    vertex_color_rgb: Option<Vec3>,
}

#[derive(Default)]
pub(super) struct CapCollectionCaches {
    single: HashMap<AssetId<Mesh>, Option<CachedGeometry>>,
    combined: HashMap<Vec<AssetId<Mesh>>, Option<CachedCombinedGeometry>>,
    texture_albedo: HashMap<AssetId<Image>, Option<Vec3>>,
    next_geometry_id: u64,
    last_fingerprint: Option<u64>,
}

impl CapCollectionCaches {
    fn next_id(&mut self) -> u64 {
        self.next_geometry_id = self.next_geometry_id.wrapping_add(1).max(1);
        self.next_geometry_id
    }
}

#[derive(SystemParam)]
pub(super) struct CapSourceAssets<'w, 's> {
    meshes: Res<'w, Assets<Mesh>>,
    materials: Res<'w, Assets<StandardMaterial>>,
    clips: Res<'w, Assets<SectionClipMaterial>>,
    images: Option<Res<'w, Assets<Image>>>,
    uniform_material: Option<Res<'w, UniformRenderMaterial>>,
    mesh_events: Option<MessageReader<'w, 's, AssetEvent<Mesh>>>,
    image_events: Option<MessageReader<'w, 's, AssetEvent<Image>>>,
}

#[derive(SystemParam)]
#[allow(clippy::type_complexity)]
pub(super) struct CapSourceQueries<'w, 's> {
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            &'static GlobalTransform,
            Option<&'static Projection>,
            Option<&'static RenderLayers>,
            Option<&'static Msaa>,
            Has<DeferredPrepass>,
        ),
        With<Camera3d>,
    >,
    renderables: Query<
        'w,
        's,
        (
            &'static Mesh3d,
            &'static GlobalTransform,
            &'static InheritedVisibility,
            Option<&'static RenderLayers>,
            Option<&'static ProjectedSourceMaterial>,
            Option<&'static ProductMaterialOverride>,
            Option<&'static MeshMaterial3d<SectionClipMaterial>>,
            Option<&'static ChildOf>,
            Has<UsdPrimRef>,
            Has<UsdPrototypePart>,
            Option<&'static UsdMeshSubsetPart>,
            Has<SkinnedMesh>,
            Has<MeshMorphWeights>,
            Has<GeneratedLodSource>,
        ),
    >,
    children: Query<'w, 's, &'static Children>,
}

pub(super) fn collect_caps(
    projection: Res<SectionClipProjectionState>,
    toggles: Res<DisplayToggles>,
    mut assets: CapSourceAssets,
    queries: CapSourceQueries,
    mut caches: Local<CapCollectionCaches>,
    mut result: ResMut<CapCandidates>,
    mut status: ResMut<CapRuntimeStatus>,
) {
    if let Some(events) = assets.mesh_events.as_mut() {
        let mut invalidated_meshes = HashSet::new();
        for event in events.read() {
            match event {
                AssetEvent::Added { id }
                | AssetEvent::Modified { id }
                | AssetEvent::Removed { id } => {
                    caches.single.remove(id);
                    invalidated_meshes.insert(*id);
                }
                _ => {}
            }
        }
        if !invalidated_meshes.is_empty() {
            caches
                .combined
                .retain(|key, _| !key.iter().any(|id| invalidated_meshes.contains(id)));
        }
    }
    if let Some(events) = assets.image_events.as_mut() {
        for event in events.read() {
            match event {
                AssetEvent::Added { id }
                | AssetEvent::Modified { id }
                | AssetEvent::Removed { id } => {
                    caches.texture_albedo.remove(id);
                }
                _ => {}
            }
        }
    }

    let mode_supported = !cfg!(feature = "solari")
        && matches!(
            toggles.renderer.render_mode,
            RenderMode::Shaded | RenderMode::UniformColor
        );
    let mut active = queries
        .cameras
        .iter()
        .filter(|(_, camera, ..)| camera.is_active);
    let chosen_camera = active.next().filter(|_| active.next().is_none());
    let qualified_camera = chosen_camera.filter(|(_, _, _, _, _, msaa, deferred)| {
        mode_supported
            && !*deferred
            && msaa.is_none_or(|samples| matches!(samples.samples(), 1 | 4))
    });

    let Some((camera, _, camera_global, camera_projection, camera_layers, _, _)) = qualified_camera
    else {
        clear_candidates(&mut result, &mut caches);
        *status = CapRuntimeStatus::default();
        return;
    };

    status.supported = true;

    if projection.clipped_entities.is_empty() && !projection.active_volumes() {
        clear_candidates(&mut result, &mut caches);
        status.uncapped_surface_count = 0;
        status.capped_occurrence_count = 0;
        return;
    }

    let default_layers = RenderLayers::default();
    let camera_layers = camera_layers.unwrap_or(&default_layers);
    let cam_pos = camera_global.translation();
    let cam_forward = camera_global.forward().as_vec3();
    let is_orthographic = matches!(camera_projection, Some(Projection::Orthographic(_)));

    let mut used_single = HashSet::new();
    let mut used_combined = HashSet::new();
    let mut subset_parents = HashSet::new();
    let mut uncapped_count = 0usize;
    let mut staged: Vec<(f32, Occurrence)> = Vec::new();

    for &entity in &projection.clipped_entities {
        if projection.is_excluded(entity) {
            continue;
        }
        let Ok((
            mesh,
            global,
            visible,
            layers,
            source,
            product_override,
            clipped,
            child_of,
            has_prim,
            has_prototype,
            subset_part,
            is_skinned,
            is_morphed,
            is_lod,
        )) = queries.renderables.get(entity)
        else {
            continue;
        };
        if !visible.get() || !camera_layers.intersects(layers.unwrap_or(&default_layers)) {
            continue;
        }
        let planes = projection.occurrence_planes(entity);
        if planes.is_empty() {
            continue;
        }
        if subset_part.is_some() {
            if let Some(parent) = child_of {
                subset_parents.insert(parent.parent());
            } else {
                uncapped_count += 1;
            }
            continue;
        }
        if !has_prim && !has_prototype {
            continue;
        }
        if is_skinned || is_morphed || is_lod {
            uncapped_count += 1;
            continue;
        }
        let Some((material, clip, key)) = validate_clipped_material(
            entity,
            &projection,
            source,
            product_override,
            clipped,
            &assets.materials,
            &assets.clips,
        ) else {
            uncapped_count += 1;
            continue;
        };
        if !is_opaque_cappable_material(material, clip) {
            uncapped_count += 1;
            continue;
        }
        let world_from_local = global.to_matrix();
        let determinant = world_from_local.determinant();
        if !world_from_local.is_finite() || !determinant.is_finite() || determinant.abs() < 1.0e-12
        {
            uncapped_count += 1;
            continue;
        }
        let mesh_id = mesh.0.id();
        used_single.insert(mesh_id);
        let cached = if let Some(entry) = caches.single.get(&mesh_id) {
            entry.clone()
        } else {
            let entry = assets.meshes.get(&mesh.0).and_then(|mesh_asset| {
                let geometry = qualify_mesh(mesh_asset)?;
                let vertex_color_rgb = average_mesh_vertex_color_rgb(mesh_asset);
                let id = caches.next_id();
                Some(CachedGeometry {
                    id,
                    geometry: Arc::new(geometry),
                    vertex_color_rgb,
                })
            });
            caches.single.insert(mesh_id, entry.clone());
            entry
        };
        let Some(cached) = cached else {
            uncapped_count += 1;
            continue;
        };
        let center = cached.geometry.min * 0.5 + cached.geometry.max * 0.5;
        let half = cached.geometry.max * 0.5 - cached.geometry.min * 0.5;
        if classify_box(&planes, world_from_local, center, half) != VolumeRelation::Intersecting {
            continue;
        }
        let cap_planes: Vec<Vec4> = planes
            .iter()
            .copied()
            .filter(|&plane| {
                straddles_bounds(
                    world_from_local,
                    cached.geometry.min,
                    cached.geometry.max,
                    plane,
                ) && plane_is_front_facing(plane, cam_pos, cam_forward, is_orthographic)
            })
            .collect();
        let material_props = extract_cap_material_props(
            material,
            clip,
            key,
            cached.vertex_color_rgb,
            &assets.materials,
            assets.uniform_material.as_deref(),
            assets.images.as_deref(),
            &mut caches.texture_albedo,
            toggles.renderer.render_mode,
        );
        let world_center = world_from_local.transform_point3(center);
        let depth_key = (world_center - cam_pos).dot(cam_forward);
        staged.push((
            depth_key,
            Occurrence {
                entity,
                pick_entity: entity,
                geometry_id: cached.id,
                geometry: cached.geometry,
                world_from_local,
                planes,
                cap_planes,
                material: material_props,
            },
        ));
    }

    let mut sorted_parents: Vec<Entity> = subset_parents.into_iter().collect();
    sorted_parents.sort_unstable();
    for parent_entity in sorted_parents {
        match collect_subset_group(
            parent_entity,
            &projection,
            &queries,
            &assets,
            camera_layers,
            &default_layers,
            cam_pos,
            cam_forward,
            is_orthographic,
            toggles.renderer.render_mode,
            &mut caches,
            &mut used_combined,
        ) {
            SubsetGroupResult::Admitted(depth_key, occurrence) => {
                staged.push((depth_key, occurrence));
            }
            SubsetGroupResult::NotIntersecting => {}
            SubsetGroupResult::Uncapped => {
                uncapped_count += 1;
            }
        }
    }

    staged.sort_unstable_by(|(a_depth, a_occ), (b_depth, b_occ)| {
        a_depth
            .total_cmp(b_depth)
            .then_with(|| a_occ.entity.cmp(&b_occ.entity))
    });

    let mut occurrences = Vec::with_capacity(staged.len());
    let mut jobs_used = 0usize;
    let mut capped_count = 0usize;
    for (_, occurrence) in staged {
        let needed = occurrence.cap_planes.len();
        if needed == 0 {
            capped_count += 1;
            continue;
        }
        if jobs_used + needed <= MAX_CAP_JOBS {
            jobs_used += needed;
            capped_count += 1;
            occurrences.push(occurrence);
        } else {
            uncapped_count += 1;
        }
    }

    let fingerprint = candidates_fingerprint(Some(camera), &occurrences);
    let changed = caches.last_fingerprint != Some(fingerprint);
    if changed {
        caches.last_fingerprint = Some(fingerprint);
        result.revision = result.revision.wrapping_add(1);
    }
    result.camera = Some(camera);
    result.occurrences = occurrences;
    status.capped_occurrence_count = u32::try_from(capped_count).unwrap_or(u32::MAX);
    status.uncapped_surface_count = u32::try_from(uncapped_count).unwrap_or(u32::MAX);
    if changed {
        bevy::log::trace!(
            target: "viewport::section_caps",
            supported = status.supported,
            capped = status.capped_occurrence_count,
            uncapped = status.uncapped_surface_count,
            jobs = jobs_used,
            "updated solid section-cap runtime status"
        );
    }

    caches.single.retain(|id, _| used_single.contains(id));
    caches.combined.retain(|key, _| used_combined.contains(key));
}

enum SubsetGroupResult {
    Admitted(f32, Occurrence),
    NotIntersecting,
    Uncapped,
}

#[allow(clippy::too_many_arguments)]
fn collect_subset_group(
    parent_entity: Entity,
    projection: &SectionClipProjectionState,
    queries: &CapSourceQueries,
    assets: &CapSourceAssets,
    camera_layers: &RenderLayers,
    default_layers: &RenderLayers,
    cam_pos: Vec3,
    cam_forward: Vec3,
    is_orthographic: bool,
    render_mode: RenderMode,
    caches: &mut CapCollectionCaches,
    used_combined: &mut HashSet<Vec<AssetId<Mesh>>>,
) -> SubsetGroupResult {
    let Ok(children) = queries.children.get(parent_entity) else {
        return SubsetGroupResult::Uncapped;
    };
    let mut siblings: Vec<Entity> = children
        .iter()
        .filter(|&child| {
            queries
                .renderables
                .get(child)
                .ok()
                .is_some_and(|item| item.10.is_some())
        })
        .collect();
    if siblings.is_empty() {
        return SubsetGroupResult::Uncapped;
    }
    siblings.sort_unstable();

    let mut group_transform: Option<Mat4> = None;
    let mut uses_crop = false;
    let mut uses_section = false;
    let mut any_clipped = false;
    let mut tint_override: Option<Vec4> = None;
    let mut sibling_entries: Vec<(
        AssetId<Mesh>,
        Handle<Mesh>,
        &StandardMaterial,
        Option<(&SectionClipMaterial, SurfaceVariantKey)>,
    )> = Vec::with_capacity(siblings.len());

    for &sibling in &siblings {
        if projection.geometry_pending.contains(&sibling) {
            return SubsetGroupResult::Uncapped;
        }
        let Ok((
            mesh,
            global,
            visible,
            layers,
            source,
            product_override,
            clipped,
            _,
            _,
            _,
            _,
            is_skinned,
            is_morphed,
            is_lod,
        )) = queries.renderables.get(sibling)
        else {
            return SubsetGroupResult::Uncapped;
        };
        if is_skinned || is_morphed || is_lod || !visible.get() {
            return SubsetGroupResult::Uncapped;
        }
        let is_outside = projection.is_outside(sibling);
        if !is_outside && !camera_layers.intersects(layers.unwrap_or(default_layers)) {
            return SubsetGroupResult::Uncapped;
        }
        let world_from_local = global.to_matrix();
        let determinant = world_from_local.determinant();
        if !world_from_local.is_finite() || !determinant.is_finite() || determinant.abs() < 1.0e-12
        {
            return SubsetGroupResult::Uncapped;
        }
        if let Some(expected) = group_transform {
            if !matrices_match(expected, world_from_local) {
                return SubsetGroupResult::Uncapped;
            }
        } else {
            group_transform = Some(world_from_local);
        }

        let sibling_crop = projection.crop_candidates.contains(&sibling)
            || projection.crop_outside.contains(&sibling);
        let sibling_section = projection.section_candidates.contains(&sibling)
            || projection.section_outside.contains(&sibling);
        uses_crop |= sibling_crop;
        uses_section |= sibling_section;

        let requires_clip = projection.requires_geometry(sibling);
        let clip_entry = if requires_clip || projection.clipped_entities.contains(&sibling) {
            any_clipped = true;
            let Some((material, clip, key)) = validate_clipped_material(
                sibling,
                projection,
                source,
                product_override,
                clipped,
                &assets.materials,
                &assets.clips,
            ) else {
                return SubsetGroupResult::Uncapped;
            };
            if !is_opaque_cappable_material(material, clip) {
                return SubsetGroupResult::Uncapped;
            }
            if clip.extension.surface.tint_enabled != 0 {
                tint_override = Some(clip.extension.surface.tint);
            }
            Some((material, clip, key))
        } else {
            let expected_authored = product_override
                .map(|override_mat| override_mat.0.id())
                .or_else(|| source.map(|source_mat| source_mat.0.id()));
            let Some(authored_id) = expected_authored else {
                return SubsetGroupResult::Uncapped;
            };
            let Some(material) = assets.materials.get(authored_id) else {
                return SubsetGroupResult::Uncapped;
            };
            if material.alpha_mode != AlphaMode::Opaque || material.specular_transmission != 0.0 {
                return SubsetGroupResult::Uncapped;
            }
            if let Some(clipped) = clipped
                && let Some(clip) = assets.clips.get(&clipped.0)
                && clip.extension.surface.inspection != 0
            {
                return SubsetGroupResult::Uncapped;
            }
            None
        };

        let (material, clip_pair) = match clip_entry {
            Some((material, clip, key)) => (material, Some((clip, key))),
            None => {
                let authored_id = product_override
                    .map(|override_mat| override_mat.0.id())
                    .or_else(|| source.map(|source_mat| source_mat.0.id()));
                let Some(material) = authored_id.and_then(|id| assets.materials.get(id)) else {
                    return SubsetGroupResult::Uncapped;
                };
                (material, None)
            }
        };
        sibling_entries.push((mesh.0.id(), mesh.0.clone(), material, clip_pair));
    }

    if !any_clipped {
        return SubsetGroupResult::NotIntersecting;
    }
    let Some(world_from_local) = group_transform else {
        return SubsetGroupResult::Uncapped;
    };

    // Assemble consistent group clip planes from the active volumes covering this solid.
    let mut planes = Vec::with_capacity(12);
    for (enabled, volume_planes) in [
        (uses_crop, projection.crop_planes),
        (uses_section, projection.section_planes),
    ] {
        if enabled {
            let Some(volume_planes) = volume_planes else {
                return SubsetGroupResult::Uncapped;
            };
            for plane in volume_planes {
                if !planes.contains(&plane) {
                    planes.push(plane);
                }
            }
        }
    }
    if planes.is_empty() {
        return SubsetGroupResult::NotIntersecting;
    }

    let mut cache_key: Vec<AssetId<Mesh>> = sibling_entries.iter().map(|entry| entry.0).collect();
    cache_key.sort_unstable();
    used_combined.insert(cache_key.clone());

    let cached = if let Some(entry) = caches.combined.get(&cache_key) {
        entry.clone()
    } else {
        let mut combined_vertices = Vec::new();
        let mut dominant_mesh_id = sibling_entries[0].0;
        let mut dominant_vertex_color_rgb = None;
        let mut max_area = -1.0_f64;
        let mut extraction_ok = true;
        for (mesh_id, mesh_handle, _, _) in &sibling_entries {
            let Some(mesh) = assets.meshes.get(mesh_handle) else {
                extraction_ok = false;
                break;
            };
            let Some((tris, area)) = extract_mesh_triangles(mesh) else {
                extraction_ok = false;
                break;
            };
            if (combined_vertices.len() + tris.len()) / 3 > MAX_STENCIL_TRIANGLES {
                extraction_ok = false;
                break;
            }
            if area > max_area {
                max_area = area;
                dominant_mesh_id = *mesh_id;
                dominant_vertex_color_rgb = average_mesh_vertex_color_rgb(mesh);
            }
            combined_vertices.extend(tris);
        }
        let entry = if extraction_ok {
            qualify_triangles(combined_vertices).map(|geometry| {
                let id = caches.next_id();
                CachedCombinedGeometry {
                    id,
                    geometry: Arc::new(geometry),
                    dominant_mesh_id,
                    vertex_color_rgb: dominant_vertex_color_rgb,
                }
            })
        } else {
            None
        };
        caches.combined.insert(cache_key, entry.clone());
        entry
    };

    let Some(cached) = cached else {
        return SubsetGroupResult::Uncapped;
    };

    let center = cached.geometry.min * 0.5 + cached.geometry.max * 0.5;
    let half = cached.geometry.max * 0.5 - cached.geometry.min * 0.5;
    if classify_box(&planes, world_from_local, center, half) != VolumeRelation::Intersecting {
        return SubsetGroupResult::NotIntersecting;
    }

    let cap_planes: Vec<Vec4> = planes
        .iter()
        .copied()
        .filter(|&plane| {
            straddles_bounds(
                world_from_local,
                cached.geometry.min,
                cached.geometry.max,
                plane,
            ) && plane_is_front_facing(plane, cam_pos, cam_forward, is_orthographic)
        })
        .collect();

    let dominant_entry = sibling_entries
        .iter()
        .find(|entry| entry.0 == cached.dominant_mesh_id)
        .unwrap_or(&sibling_entries[0]);
    let mut material_props = if let Some((clip, key)) = dominant_entry.3 {
        extract_cap_material_props(
            dominant_entry.2,
            clip,
            key,
            cached.vertex_color_rgb,
            &assets.materials,
            assets.uniform_material.as_deref(),
            assets.images.as_deref(),
            &mut caches.texture_albedo,
            render_mode,
        )
    } else {
        extract_standard_material_props(
            dominant_entry.2,
            tint_override,
            cached.vertex_color_rgb,
            render_mode,
            assets.uniform_material.as_deref(),
            &assets.materials,
            assets.images.as_deref(),
            &mut caches.texture_albedo,
        )
    };
    if let Some(tint) = tint_override {
        material_props.base_color = Vec4::new(tint.x, tint.y, tint.z, 1.0);
    }

    let world_center = world_from_local.transform_point3(center);
    let depth_key = (world_center - cam_pos).dot(cam_forward);
    SubsetGroupResult::Admitted(
        depth_key,
        Occurrence {
            entity: parent_entity,
            pick_entity: parent_entity,
            geometry_id: cached.id,
            geometry: cached.geometry,
            world_from_local,
            planes,
            cap_planes,
            material: material_props,
        },
    )
}

fn validate_clipped_material<'a>(
    entity: Entity,
    projection: &SectionClipProjectionState,
    source: Option<&ProjectedSourceMaterial>,
    product_override: Option<&ProductMaterialOverride>,
    clipped: Option<&MeshMaterial3d<SectionClipMaterial>>,
    materials: &'a Assets<StandardMaterial>,
    clips: &'a Assets<SectionClipMaterial>,
) -> Option<(
    &'a StandardMaterial,
    &'a SectionClipMaterial,
    SurfaceVariantKey,
)> {
    let clipped = clipped?;
    let expected_authored = product_override
        .map(|override_mat| override_mat.0.id())
        .or_else(|| source.map(|source_mat| source_mat.0.id()))?;
    let material = materials.get(expected_authored)?;
    let clip = clips.get(&clipped.0)?;
    let key = *projection.active_materials.get(&entity)?;
    let section = projection.section_candidates.contains(&entity);
    let crop = projection.crop_candidates.contains(&entity);
    // A rejected transaction may leave its previous route alive. Never
    // construct caps from a newer relation and an older accepted wrapper.
    if projection.material_cache.get(&key) != Some(&clipped.0)
        || key.authored != expected_authored
        || key.recovery.is_some()
        || !materials.contains(key.route)
        || !accepted_variant_current(projection, key, materials, clip)
        || key.clipped != section
        || key.cropped != crop
        || (clip.extension.clip.enabled != 0) != section
        || (clip.extension.clip.crop_enabled != 0) != crop
        || (section && projection.section_world_to_box != Some(clip.extension.clip.world_to_box))
        || (crop && projection.crop_world_to_box != Some(clip.extension.clip.world_to_crop))
    {
        return None;
    }
    Some((material, clip, key))
}

fn is_opaque_cappable_material(material: &StandardMaterial, clip: &SectionClipMaterial) -> bool {
    material.alpha_mode == AlphaMode::Opaque
        && material.specular_transmission == 0.0
        && clip.extension.surface.inspection == 0
}

#[allow(clippy::too_many_arguments)]
fn extract_cap_material_props(
    source_material: &StandardMaterial,
    clip: &SectionClipMaterial,
    key: SurfaceVariantKey,
    vertex_color_rgb: Option<Vec3>,
    materials: &Assets<StandardMaterial>,
    uniform_material: Option<&UniformRenderMaterial>,
    images: Option<&Assets<Image>>,
    albedo_cache: &mut HashMap<AssetId<Image>, Option<Vec3>>,
    render_mode: RenderMode,
) -> CapMaterialProps {
    let use_uniform_pbr = render_mode == RenderMode::UniformColor
        && uniform_material.is_some_and(|uniform| uniform.0.id() == key.route);
    let pbr_source = if use_uniform_pbr {
        materials.get(key.route).unwrap_or(source_material)
    } else {
        source_material
    };
    let tint = (clip.extension.surface.tint_enabled != 0).then_some(clip.extension.surface.tint);
    build_cap_material_props(
        pbr_source,
        tint,
        vertex_color_rgb,
        render_mode,
        images,
        albedo_cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_standard_material_props(
    source_material: &StandardMaterial,
    tint_override: Option<Vec4>,
    vertex_color_rgb: Option<Vec3>,
    render_mode: RenderMode,
    uniform_material: Option<&UniformRenderMaterial>,
    materials: &Assets<StandardMaterial>,
    images: Option<&Assets<Image>>,
    albedo_cache: &mut HashMap<AssetId<Image>, Option<Vec3>>,
) -> CapMaterialProps {
    let pbr_source = if render_mode == RenderMode::UniformColor
        && let Some(uniform) = uniform_material.and_then(|u| materials.get(&u.0))
    {
        uniform
    } else {
        source_material
    };
    build_cap_material_props(
        pbr_source,
        tint_override,
        vertex_color_rgb,
        render_mode,
        images,
        albedo_cache,
    )
}

fn build_cap_material_props(
    material: &StandardMaterial,
    tint: Option<Vec4>,
    vertex_color_rgb: Option<Vec3>,
    render_mode: RenderMode,
    images: Option<&Assets<Image>>,
    albedo_cache: &mut HashMap<AssetId<Image>, Option<Vec3>>,
) -> CapMaterialProps {
    let base_color = if let Some(tint) = tint {
        Vec4::new(tint.x, tint.y, tint.z, 1.0)
    } else {
        let mut linear = Vec4::from_array(material.base_color.to_linear().to_f32_array());
        if let Some(texture) = material.base_color_texture.as_ref()
            && let Some(images) = images
        {
            let image_id = texture.id();
            let avg = *albedo_cache
                .entry(image_id)
                .or_insert_with(|| images.get(texture).and_then(average_texture_linear_rgb));
            if let Some(avg) = avg {
                linear.x *= avg.x;
                linear.y *= avg.y;
                linear.z *= avg.z;
            }
        }
        if render_mode != RenderMode::UniformColor
            && let Some(avg_vertex_color) = vertex_color_rgb
        {
            linear.x *= avg_vertex_color.x;
            linear.y *= avg_vertex_color.y;
            linear.z *= avg_vertex_color.z;
        }
        Vec4::new(linear.x, linear.y, linear.z, 1.0)
    };
    let mut emissive = material.emissive.to_vec4();
    emissive.w = material.emissive_exposure_weight;
    let reflectance = LinearRgba::from(material.specular_tint).to_vec3() * material.reflectance;
    let mut flags = StandardMaterialFlags::ALPHA_MODE_OPAQUE;
    if material.unlit {
        flags |= StandardMaterialFlags::UNLIT;
    }
    if material.fog_enabled {
        flags |= StandardMaterialFlags::FOG_ENABLED;
    }
    CapMaterialProps {
        base_color,
        emissive,
        reflectance,
        perceptual_roughness: material.perceptual_roughness,
        metallic: material.metallic,
        flags: flags.bits(),
    }
}

fn average_texture_linear_rgb(image: &Image) -> Option<Vec3> {
    let size = image.texture_descriptor.size;
    if size.width == 0 || size.height == 0 || image.data.is_none() {
        return None;
    }
    let step_x = (size.width / 64).max(1);
    let step_y = (size.height / 64).max(1);
    let mut sum = Vec3::ZERO;
    let mut count = 0u32;
    let mut y = 0u32;
    while y < size.height {
        let mut x = 0u32;
        while x < size.width {
            let color = image.get_color_at(x, y).ok()?;
            let linear = color.to_linear();
            sum += Vec3::new(linear.red, linear.green, linear.blue);
            count += 1;
            x += step_x;
        }
        y += step_y;
    }
    (count > 0).then(|| sum / count as f32)
}

fn average_mesh_vertex_color_rgb(mesh: &Mesh) -> Option<Vec3> {
    let VertexAttributeValues::Float32x4(values) =
        mesh.try_attribute_option(Mesh::ATTRIBUTE_COLOR).ok()??
    else {
        return None;
    };
    if values.is_empty() {
        return None;
    }
    let mut sum = DVec3::ZERO;
    for &[r, g, b, _] in values {
        if !r.is_finite() || !g.is_finite() || !b.is_finite() {
            return None;
        }
        sum += DVec3::new(f64::from(r), f64::from(g), f64::from(b));
    }
    let avg = (sum / values.len() as f64).as_vec3();
    avg.is_finite().then_some(avg)
}

/// Returns true iff the outward cut-plane normal (`-plane.xyz`) faces the active camera.
fn plane_is_front_facing(
    plane: Vec4,
    cam_pos: Vec3,
    cam_forward: Vec3,
    is_orthographic: bool,
) -> bool {
    let inward = plane.truncate();
    if is_orthographic {
        // Outward normal N = -inward; view vector V = -cam_forward.
        // dot(N, V) = dot(-inward, -cam_forward) = dot(inward, cam_forward).
        inward.dot(cam_forward) > 1.0e-6
    } else {
        // Outward normal N = -inward; camera on outward side iff dot(inward, cam_pos) + w < 0.
        -(inward.dot(cam_pos) + plane.w) > 1.0e-6
    }
}

fn straddles_bounds(world_from_local: Mat4, min: Vec3, max: Vec3, plane: Vec4) -> bool {
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for i in 0..8 {
        let local = Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        let point = world_from_local.transform_point3(local);
        let d = plane.dot(point.extend(1.0));
        lo = lo.min(d);
        hi = hi.max(d);
    }
    lo < -1.0e-5 && hi > 1.0e-5
}

fn matrices_match(a: Mat4, b: Mat4) -> bool {
    a.to_cols_array()
        .iter()
        .zip(b.to_cols_array().iter())
        .all(|(lhs, rhs)| (lhs - rhs).abs() <= 1.0e-5)
}

fn clear_candidates(result: &mut CapCandidates, caches: &mut CapCollectionCaches) {
    let fingerprint = candidates_fingerprint(None, &[]);
    if caches.last_fingerprint != Some(fingerprint) {
        caches.last_fingerprint = Some(fingerprint);
        result.revision = result.revision.wrapping_add(1);
    }
    result.camera = None;
    result.occurrences.clear();
}

fn candidates_fingerprint(camera: Option<Entity>, occurrences: &[Occurrence]) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    camera.hash(&mut hasher);
    occurrences.len().hash(&mut hasher);
    for occ in occurrences {
        occ.entity.hash(&mut hasher);
        occ.pick_entity.hash(&mut hasher);
        occ.geometry_id.hash(&mut hasher);
        for v in occ.world_from_local.to_cols_array() {
            v.to_bits().hash(&mut hasher);
        }
        occ.planes.len().hash(&mut hasher);
        for plane in &occ.planes {
            for v in plane.to_array() {
                v.to_bits().hash(&mut hasher);
            }
        }
        occ.cap_planes.len().hash(&mut hasher);
        for plane in &occ.cap_planes {
            for v in plane.to_array() {
                v.to_bits().hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/viewport/section_box/cap_source_tests.rs"]
mod tests;
