//! Conservative presentation-only routing of crop and section candidates.
use std::collections::{HashMap, HashSet};

use bevy::camera::{primitives::Aabb, visibility::RenderLayers};
use bevy::ecs::system::SystemParam;
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::{
    instancer::UsdPrototypePart,
    material::ProjectedSourceMaterial,
    volume::{VolumeRelation, classify_box},
};
use usd_bevy::{UsdLocalExtent, UsdMeshSubsetPart, UsdPrimRef};

use super::super::SectionBoxState;
use super::mesh_bounds::{MAX_BOUND_VERTICES_PER_UPDATE, MeshBoundsSources};
use super::{OverlayClipCandidate, SectionClipDiagnostics, SectionClipProjectionState};
use crate::viewport::presentation::ProductMaterialOverride;
use crate::viewport::rendering::residency::GeneratedLodSource;

type ProjectedMesh = With<Mesh3d>;

#[derive(SystemParam)]
pub(super) struct CropGeometry<'w, 's> {
    all: Query<
        'w,
        's,
        (
            Entity,
            &'static Mesh3d,
            Option<&'static GlobalTransform>,
            Option<&'static RenderLayers>,
            Has<GeneratedLodSource>,
            Has<UsdPrimRef>,
            Has<UsdPrototypePart>,
            Has<UsdMeshSubsetPart>,
            Has<OverlayClipCandidate>,
            Has<SkinnedMesh>,
            Has<MeshMorphWeights>,
        ),
        ProjectedMesh,
    >,
    geometry_changed: Query<
        'w,
        's,
        Entity,
        (
            ProjectedMesh,
            Or<(
                Changed<Mesh3d>,
                Changed<GlobalTransform>,
                Changed<Aabb>,
                Changed<UsdLocalExtent>,
                Changed<GeneratedLodSource>,
                Changed<SkinnedMesh>,
                Changed<MeshMorphWeights>,
            )>,
        ),
    >,
    bounds: MeshBoundsSources<'w, 's>,
    removed_skin: RemovedComponents<'w, 's, SkinnedMesh>,
    removed_morph: RemovedComponents<'w, 's, MeshMorphWeights>,
    changed: Query<
        'w,
        's,
        Entity,
        (
            ProjectedMesh,
            Or<(
                Changed<Mesh3d>,
                Changed<GlobalTransform>,
                Changed<Aabb>,
                Changed<UsdLocalExtent>,
                Changed<ProjectedSourceMaterial>,
                Changed<ProductMaterialOverride>,
                Changed<SkinnedMesh>,
                Changed<MeshMorphWeights>,
                Changed<MeshMaterial3d<StandardMaterial>>,
                Changed<RenderLayers>,
                Changed<GeneratedLodSource>,
                Added<UsdPrimRef>,
                Added<UsdPrototypePart>,
                Added<UsdMeshSubsetPart>,
                Added<OverlayClipCandidate>,
            )>,
        ),
    >,
    removed_standard: RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
    removed_clip: RemovedComponents<'w, 's, MeshMaterial3d<super::SectionClipMaterial>>,
    removed_mesh: RemovedComponents<'w, 's, Mesh3d>,
    removed_global: RemovedComponents<'w, 's, GlobalTransform>,
    removed_aabb: RemovedComponents<'w, 's, Aabb>,
    removed_extent: RemovedComponents<'w, 's, UsdLocalExtent>,
    removed_source: RemovedComponents<'w, 's, ProjectedSourceMaterial>,
    removed_product_override: RemovedComponents<'w, 's, ProductMaterialOverride>,
    removed_lod: RemovedComponents<'w, 's, GeneratedLodSource>,
    removed_layers: RemovedComponents<'w, 's, RenderLayers>,
    removed_prim: RemovedComponents<'w, 's, UsdPrimRef>,
    removed_part: RemovedComponents<'w, 's, UsdPrototypePart>,
    removed_subset_part: RemovedComponents<'w, 's, UsdMeshSubsetPart>,
    removed_overlay_clip: RemovedComponents<'w, 's, OverlayClipCandidate>,
    layers: Query<'w, 's, Option<&'static RenderLayers>>,
}

pub(super) fn qualified_inverse(matrix: Mat4) -> Option<Mat4> {
    let dmat = matrix.as_dmat4();
    if !dmat.is_finite() {
        return None;
    }
    let det = dmat.determinant();
    if !det.is_finite() || det == 0.0 {
        return None;
    }
    let inverse = dmat.inverse().as_mat4();
    inverse.is_finite().then_some(inverse)
}

impl CropGeometry<'_, '_> {
    pub(super) fn retire_bounds(&mut self) {
        self.bounds.retire();
    }
}

fn relation(
    pose: Option<&SectionBoxState>,
    global: Option<&GlobalTransform>,
    bounds: Option<(Vec3, Vec3)>,
    unqualified: bool,
) -> VolumeRelation {
    let Some(pose) = pose else {
        return VolumeRelation::Inside;
    };
    if unqualified {
        return VolumeRelation::Intersecting;
    }
    let Some(global) = global else {
        return VolumeRelation::Intersecting;
    };
    bounds.map_or(VolumeRelation::Intersecting, |(center, half)| {
        classify_box(&pose.clip_planes.planes, global.to_matrix(), center, half)
    })
}

fn set_relation(
    intersecting: &mut HashSet<Entity>,
    outside: &mut HashSet<Entity>,
    entity: Entity,
    relation: VolumeRelation,
) -> bool {
    let a = if relation == VolumeRelation::Intersecting {
        intersecting.insert(entity)
    } else {
        intersecting.remove(&entity)
    };
    let b = if relation == VolumeRelation::Outside {
        outside.insert(entity)
    } else {
        outside.remove(&entity)
    };
    a || b
}

/// The renderer's layer mask is independent of authored/inherited visibility.
/// Preserve absence as well as an explicit layer mask; observe external edits
/// while masked and restore only a layer value still owned by this projection.
fn reconcile_exclusion(
    entity: Entity,
    outside: bool,
    layers: Option<&RenderLayers>,
    saved: &mut HashMap<Entity, Option<RenderLayers>>,
    commands: &mut Commands,
) {
    let empty = RenderLayers::none();
    if outside {
        match saved.entry(entity) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(layers.cloned());
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if layers != Some(&empty) {
                    entry.insert(layers.cloned());
                }
            }
        }
        if layers != Some(&empty) {
            commands.entity(entity).insert(empty);
        }
    } else if let Some(original) = saved.remove(&entity)
        && layers == Some(&empty)
    {
        if let Some(original) = original {
            commands.entity(entity).insert(original);
        } else {
            commands.entity(entity).remove::<RenderLayers>();
        }
    }
}

pub(super) fn reconcile(
    projection: &mut SectionClipProjectionState,
    geometry: &mut CropGeometry,
    crop: Option<&SectionBoxState>,
    section: Option<&SectionBoxState>,
    crop_changed: bool,
    section_changed: bool,
    affected: &mut HashSet<Entity>,
    commands: &mut Commands,
) -> bool {
    let mut dirty_assets = geometry.bounds.invalidate();
    if std::mem::take(&mut projection.bounds_invalidated_during_commit) {
        dirty_assets.extend(geometry.bounds.invalidate_tracked());
    }
    let mut geometric_dirty: HashSet<_> = geometry.geometry_changed.iter().collect();
    geometric_dirty.extend(geometry.removed_skin.read());
    geometric_dirty.extend(geometry.removed_morph.read());
    // Asset invalidations affect the current indexed users, not every
    // occurrence in the scene. Partial scans are advanced separately.
    for &id in &dirty_assets {
        geometric_dirty.extend(geometry.bounds.users(id));
    }
    let mut dirty: HashSet<_> = geometry.changed.iter().collect();
    dirty.extend(affected.iter().copied());
    dirty.extend(std::mem::take(&mut projection.geometry_retry));
    geometric_dirty.extend(geometry.removed_mesh.read());
    geometric_dirty.extend(geometry.removed_global.read());
    geometric_dirty.extend(geometry.removed_aabb.read());
    geometric_dirty.extend(geometry.removed_extent.read());
    geometric_dirty.extend(geometry.removed_lod.read());
    geometric_dirty.extend(geometry.removed_prim.read());
    geometric_dirty.extend(geometry.removed_part.read());
    geometric_dirty.extend(geometry.removed_subset_part.read());
    geometric_dirty.extend(geometry.removed_overlay_clip.read());
    dirty.extend(geometric_dirty.iter().copied());
    dirty.extend(geometry.removed_standard.read());
    dirty.extend(geometry.removed_clip.read());
    dirty.extend(geometry.removed_source.read());
    dirty.extend(geometry.removed_product_override.read());
    dirty.extend(geometry.removed_layers.read());
    projection.crop_planes = crop.map(|pose| pose.clip_planes.planes);
    projection.section_planes = section.map(|pose| pose.clip_planes.planes);
    // Scene or pose changes require classification, not unconditional rebinding.
    if crop_changed || section_changed {
        dirty.extend(geometry.bounds.tracked_entities());
        dirty.extend(projection.geometry_pending.iter().copied());
    }
    if crop_changed {
        dirty.extend(projection.crop_candidates.iter().copied());
        dirty.extend(projection.crop_outside.iter().copied());
        if crop.is_some() {
            dirty.extend(geometry.all.iter().map(|(entity, ..)| entity));
        }
    }
    if section_changed {
        dirty.extend(projection.section_candidates.iter().copied());
        dirty.extend(projection.section_outside.iter().copied());
        dirty.extend(projection.section_meshes.iter().copied());
    }
    // Update the derived asset-user index from current eligibility. On a
    // volume/stage change the genuine global lane visits current candidates.
    // Otherwise only changed/removed occurrences and actual asset users enter.
    for &entity in &dirty {
        let id = geometry.all.get(entity).ok().and_then(
            |(_, mesh, _, _, lod, prim, part, subset_part, overlay_clip, skin, morph)| {
                let required = (crop.is_some() && (prim || part || subset_part || overlay_clip))
                    || (section.is_some() && projection.section_meshes.contains(&entity));
                (required && !lod && !skin && !morph).then_some(mesh.0.id())
            },
        );
        geometry.bounds.track(entity, id);
    }
    let index_visits = dirty.len();
    let mut vertex_budget = MAX_BOUND_VERTICES_PER_UPDATE;
    let progress = geometry.bounds.advance_pending(&mut vertex_budget);
    for id in progress.completed.iter().copied() {
        dirty.extend(geometry.bounds.users(id));
    }
    bevy::log::trace!(target: "usdview::section_box", index_visits,
        occurrence_visits = dirty.len(), changed_assets = dirty_assets.len(),
        bounds_jobs = progress.attempts, pending_bounds = progress.pending,
        vertices = MAX_BOUND_VERTICES_PER_UPDATE - vertex_budget,
        completed_bounds = progress.completed.len(), crop_changed, section_changed,
        "candidate classification work");
    let mut pick_invalidated = false;
    for entity in dirty {
        let old_geometry = projection.requires_geometry(entity);
        let old_outside = projection.is_outside(entity);
        let was_pending = projection.geometry_pending.contains(&entity);
        if let Ok((
            _,
            mesh,
            global,
            layers,
            lod,
            prim,
            part,
            subset_part,
            overlay_clip,
            skin,
            morph,
        )) = geometry.all.get(entity)
        {
            let crop = crop.filter(|_| prim || part || subset_part || lod || overlay_clip);
            let section = section.filter(|_| projection.section_meshes.contains(&entity));
            // Neither reduced LOD bounds nor rest-pose bounds qualify the
            // original/deformed geometry. Keep these on the exact clip path.
            let unqualified = lod || skin || morph;
            if crop.is_some() || section.is_some() || old_geometry || old_outside || was_pending {
                projection.geometry_checks.insert(entity);
            }
            let bounds = if (crop.is_some() || section.is_some()) && !unqualified {
                geometry.bounds.qualified(mesh.0.id())
            } else {
                None
            };
            let c = relation(crop, global, bounds, unqualified);
            let s = relation(section, global, bounds, unqualified);
            let membership = set_relation(
                &mut projection.crop_candidates,
                &mut projection.crop_outside,
                entity,
                c,
            ) | set_relation(
                &mut projection.section_candidates,
                &mut projection.section_outside,
                entity,
                s,
            );
            let excluded = projection.is_outside(entity) || was_pending;
            reconcile_exclusion(
                entity,
                excluded,
                layers,
                &mut projection.outside_layers,
                commands,
            );
            // Revisit a dirty source/material route even when classification is unchanged.
            if membership || old_geometry || was_pending || projection.requires_geometry(entity) {
                affected.insert(entity);
            }
            pick_invalidated |= membership
                || (geometric_dirty.contains(&entity) && (crop.is_some() || section.is_some()));
        } else {
            pick_invalidated |= set_relation(
                &mut projection.crop_candidates,
                &mut projection.crop_outside,
                entity,
                VolumeRelation::Inside,
            ) | set_relation(
                &mut projection.section_candidates,
                &mut projection.section_outside,
                entity,
                VolumeRelation::Inside,
            );
            if let Ok(layers) = geometry.layers.get(entity) {
                reconcile_exclusion(
                    entity,
                    false,
                    layers,
                    &mut projection.outside_layers,
                    commands,
                );
            } else {
                projection.outside_layers.remove(&entity);
            }
            if old_geometry || old_outside || was_pending {
                projection.geometry_checks.insert(entity);
                affected.insert(entity);
            }
        }
    }
    if crop.is_none() && section.is_none() {
        geometry.retire_bounds();
    }
    pick_invalidated
}

pub(super) fn unsupported_count(
    projection: &SectionClipProjectionState,
    diagnostics: &SectionClipDiagnostics,
) -> u32 {
    // Pending frame qualification is also unavailable to clipping/picking.
    // Count each occurrence once; never describe it as an accepted surface.
    let mut unavailable = projection.geometry_pending.clone();
    unavailable.extend(
        diagnostics
            .unsupported_entities
            .union(&diagnostics.missing_material_entities)
            .filter(|entity| projection.requires_geometry(**entity))
            .copied(),
    );
    u32::try_from(unavailable.len()).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/section_box/candidate_tests.rs"]
mod tests;

impl SectionClipProjectionState {
    pub(super) fn is_outside(&self, entity: Entity) -> bool {
        self.crop_outside.contains(&entity) || self.section_outside.contains(&entity)
    }
    pub(crate) fn is_excluded(&self, entity: Entity) -> bool {
        self.is_outside(entity) || self.geometry_pending.contains(&entity)
    }
    pub(crate) fn requires_geometry(&self, entity: Entity) -> bool {
        !self.is_outside(entity)
            && (self.crop_candidates.contains(&entity) || self.section_candidates.contains(&entity))
    }
    pub(super) fn requires_effect(&self, entity: Entity, inspection: bool) -> bool {
        self.requires_geometry(entity)
            || (!self.is_excluded(entity) && inspection && self.selected_meshes.contains(&entity))
    }
    pub(crate) fn active_volumes(&self) -> bool {
        self.last_crop_transform.is_some()
            || self.last_clip_requested
            || !self.geometry_pending.is_empty()
    }
    pub(crate) fn bounds_rectangle_admitted(&self) -> bool {
        !self.active_volumes()
    }

    /// The occlusion trial must not run while a clipping/inspection projection
    /// is active or while its previous membership/material bindings are retiring.
    pub(crate) fn occlusion_compatible(&self) -> bool {
        !self.active_volumes()
            && self.active_entities.is_empty()
            && self.clipped_entities.is_empty()
            && self.pending.is_empty()
            && self.crop_candidates.is_empty()
            && self.section_candidates.is_empty()
            && self.section_meshes.is_empty()
            && self.crop_outside.is_empty()
            && self.section_outside.is_empty()
            && self.outside_layers.is_empty()
    }

    pub(crate) fn selection_planes(&self, entity: Entity) -> Option<Vec<Vec4>> {
        if self.is_excluded(entity) {
            return None;
        }
        if (self.crop_candidates.contains(&entity) && self.crop_planes.is_none())
            || (self.section_candidates.contains(&entity) && self.section_planes.is_none())
        {
            return None;
        }
        Some(self.occurrence_planes(entity))
    }

    pub(super) fn occurrence_planes(&self, entity: Entity) -> Vec<Vec4> {
        let mut result = Vec::with_capacity(12);
        if self.is_excluded(entity) {
            return result;
        }
        for (required, planes) in [
            (self.crop_candidates.contains(&entity), self.crop_planes),
            (
                self.section_candidates.contains(&entity),
                self.section_planes,
            ),
        ] {
            if required && let Some(planes) = planes {
                for plane in planes {
                    if !result.contains(&plane) {
                        result.push(plane);
                    }
                }
            }
        }
        result
    }
    pub(crate) fn keeps_occurrence_point(&self, entity: Entity, point: Vec3) -> bool {
        if self.is_excluded(entity) {
            return false;
        }
        let inside = |matrix: Mat4| {
            let local = matrix.transform_point3(point);
            local.cmpge(Vec3::splat(-0.5)).all() && local.cmple(Vec3::splat(0.5)).all()
        };
        (!self.crop_candidates.contains(&entity) || self.crop_world_to_box.is_some_and(inside))
            && (!self.section_candidates.contains(&entity)
                || self.section_world_to_box.is_some_and(inside))
    }
}
