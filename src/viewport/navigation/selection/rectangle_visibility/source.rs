//! One complete, restricted depth-source qualification at preparation,
//! extraction and receipt acceptance. Geometry is expanded only at preparation.
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use bevy::asset::AssetId;
use bevy::camera::{
    Camera3dDepthLoadOp,
    visibility::{RenderLayers, VisibilityClass},
};
use bevy::core_pipeline::prepass::{DeferredPrepass, DepthPrepass};
use bevy::ecs::change_detection::{DetectChanges, Tick};
use bevy::ecs::system::{NonSendMarker, SystemParam};
use bevy::mesh::{PrimitiveTopology, morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use bevy::render::{Extract, render_resource::Face};
use usd_bevy::route::{gpu_instancing::UsdInstancedDraw, instancer::UsdPrototypePart};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::viewport::interaction::RectangleSelectionIntent;
use viewport_protocol::{RenderMode, SceneAnchor};

use super::super::rectangle_frame::{FrameRoute, FrameSources, FrameStamp};
use super::{Candidate, MAX_OCCURRENCES, MAX_VERTICES, Part, Request, VisibilityTrial};
use crate::viewport::navigation::section_box::SectionClipMaterial;
use crate::viewport::rendering::{
    residency::{GeneratedLodSource, SceneResidencyOccurrence},
    scene::{SceneAnchorIndex, visualization::DisplayToggles},
};

const UNSUPPORTED: &str = "Visible-only rectangle selection requires a complete static opaque triangle source, single-sample shaded view, no clipping or LOD";

#[derive(Clone, Debug, PartialEq)]
struct DepthPart {
    entity: Entity,
    anchor: SceneAnchor,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    world_from_local: Mat4,
    layers: RenderLayers,
    double_sided: bool,
    ticks: [Option<Tick>; 5],
}

/// Membership and metadata, not copies of expanded vertex arrays. Rebuilding
/// this bounded proof cannot repeat the CPU geometric selection traversal.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DepthQualification {
    camera: Entity,
    camera_layers: RenderLayers,
    camera_layer_tick: Option<Tick>,
    mesh_assets: Tick,
    material_assets: Tick,
    parts: Vec<DepthPart>,
}

#[derive(SystemParam)]
pub(crate) struct VisibilitySources<'w, 's> {
    pub(in crate::viewport::navigation::selection) trial: Option<Res<'w, VisibilityTrial>>,
    meshes: Option<Res<'w, Assets<Mesh>>>,
    materials: Option<Res<'w, Assets<StandardMaterial>>>,
    toggles: Option<Res<'w, DisplayToggles>>,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            &'static Camera3d,
            Option<&'static Msaa>,
            Option<Ref<'static, RenderLayers>>,
            Has<DepthPrepass>,
            Has<DeferredPrepass>,
        ),
        With<Camera3d>,
    >,
    packed: Query<'w, 's, Option<&'static InheritedVisibility>, With<UsdInstancedDraw>>,
    classes: Query<
        'w,
        's,
        (
            &'static VisibilityClass,
            Option<&'static InheritedVisibility>,
            Option<&'static RenderLayers>,
        ),
    >,
    // Deliberately enumerate ALL Mesh3d entities, not just selectable markers.
    // Any visible unqualified depth contributor invalidates the trial, even if
    // it has no rectangle target. Missing visibility/transform is not a miss.
    sources: Query<
        'w,
        's,
        (
            Entity,
            Ref<'static, Mesh3d>,
            Option<Ref<'static, GlobalTransform>>,
            Option<Ref<'static, InheritedVisibility>>,
            Option<Ref<'static, RenderLayers>>,
            Option<Ref<'static, MeshMaterial3d<StandardMaterial>>>,
            Has<GeneratedLodSource>,
            Has<SkinnedMesh>,
            Has<MeshMorphWeights>,
            Has<UsdPrimRef>,
            Has<UsdPrototypePart>,
            Has<UsdMeshSubsetPart>,
            Has<SceneResidencyOccurrence>,
            Has<MeshMaterial3d<SectionClipMaterial>>,
        ),
    >,
    parents: Query<'w, 's, &'static ChildOf>,
}

impl DepthQualification {
    pub(super) fn matches_render_part(
        &self,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: bevy::asset::UntypedAssetId,
    ) -> bool {
        self.parts
            .binary_search_by_key(&entity, |part| part.entity)
            .ok()
            .is_some_and(|i| {
                let part = &self.parts[i];
                part.mesh == mesh && part.material.untyped() == material
            })
    }
}

impl VisibilitySources<'_, '_> {
    fn qualify(
        &self,
        camera: Entity,
        index: &SceneAnchorIndex,
    ) -> Result<DepthQualification, String> {
        if !self.trial.as_ref().is_some_and(|trial| trial.enabled())
            || self.toggles.as_ref().is_none_or(|toggles| {
                toggles.renderer.render_mode != RenderMode::Shaded || toggles.renderer.edges
            })
            || self
                .packed
                .iter()
                .any(|visibility| visibility.is_none_or(|visibility| visibility.get()))
        {
            return Err(UNSUPPORTED.into());
        }
        let meshes = self.meshes.as_ref().ok_or(UNSUPPORTED)?;
        let materials = self.materials.as_ref().ok_or(UNSUPPORTED)?;
        let mut active = self
            .cameras
            .iter()
            .filter(|(_, camera, ..)| camera.is_active);
        let Some((entity, _, camera_3d, msaa, layers, prepass, deferred)) = active.next() else {
            return Err(UNSUPPORTED.into());
        };
        if entity != camera
            || active.next().is_some()
            || prepass
            || deferred
            || !matches!(&camera_3d.depth_load_op, Camera3dDepthLoadOp::Clear(value) if *value == 0.0)
            || msaa.is_none_or(|msaa| msaa.samples() != 1)
        {
            return Err(UNSUPPORTED.into());
        }
        let camera_layer_tick = layers.as_ref().map(|layers| layers.last_changed());
        let camera_layers = layers.as_deref().cloned().unwrap_or_default();
        let default_layers = RenderLayers::default();
        if self.classes.iter().any(|(class, visible, layers)| {
            visible.is_none_or(|visible| visible.get())
                && camera_layers.intersects(layers.unwrap_or(&default_layers))
                && class
                    .iter()
                    .any(|class| *class != std::any::TypeId::of::<Mesh3d>())
        }) {
            return Err(UNSUPPORTED.into());
        }
        let mut parts = Vec::new();
        for (
            entity,
            mesh,
            global,
            visible,
            layers,
            material,
            lod,
            skin,
            morph,
            prim,
            prototype,
            subset_part,
            resident,
            clipped,
        ) in &self.sources
        {
            let visible = visible.ok_or(UNSUPPORTED)?;
            if !visible.get() {
                continue;
            }
            let layer_tick = layers.as_ref().map(|layers| layers.last_changed());
            let layers = layers.as_deref().cloned().unwrap_or_default();
            if !camera_layers.intersects(&layers) {
                continue;
            }
            if !(prim || prototype || subset_part || resident)
                || lod
                || skin
                || morph
                || clipped
                || parts.len() >= MAX_OCCURRENCES
            {
                return Err(UNSUPPORTED.into());
            }
            let global = global.ok_or(UNSUPPORTED)?;
            let handle = material.ok_or(UNSUPPORTED)?;
            let material = materials.get(&handle.0).ok_or(UNSUPPORTED)?;
            if material.alpha_mode != AlphaMode::Opaque
                || material.specular_transmission != 0.0
                || material.diffuse_transmission != 0.0
                || material.depth_bias != 0.0
                || !matches!(material.cull_mode, None | Some(Face::Back))
            {
                return Err(UNSUPPORTED.into());
            }
            let matrix = global.to_matrix();
            if !matrix.is_finite() || matrix.determinant() <= 1e-12 {
                return Err(UNSUPPORTED.into());
            }
            let mesh_id = mesh.0.id();
            if meshes
                .get(mesh_id)
                .is_none_or(|mesh| mesh.primitive_topology() != PrimitiveTopology::TriangleList)
            {
                return Err(UNSUPPORTED.into());
            }
            let anchor = super::super::hover::anchor_for_hit(entity, index, &self.parents)
                .ok_or(UNSUPPORTED)?;
            if !index.contains_logical_anchor(&anchor) && !index.is_point_target(&anchor) {
                return Err(UNSUPPORTED.into());
            }
            parts.push(DepthPart {
                entity,
                anchor,
                mesh: mesh_id,
                material: handle.0.id(),
                world_from_local: matrix,
                layers,
                double_sided: material.cull_mode.is_none(),
                ticks: [
                    Some(mesh.last_changed()),
                    Some(global.last_changed()),
                    Some(visible.last_changed()),
                    layer_tick,
                    Some(handle.last_changed()),
                ],
            });
        }
        parts.sort_unstable_by_key(|part| part.entity);
        Ok(DepthQualification {
            camera,
            camera_layers,
            camera_layer_tick,
            mesh_assets: meshes.last_changed(),
            material_assets: materials.last_changed(),
            parts,
        })
    }

    pub(in crate::viewport::navigation::selection) fn matches_request(
        &self,
        request: &Request,
        index: &SceneAnchorIndex,
    ) -> bool {
        self.qualify(request.camera, index)
            .is_ok_and(|current| current == request.depth)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::viewport::navigation::selection) fn request(
        &self,
        sequence: u64,
        camera: Entity,
        camera_value: &Camera,
        transform: &GlobalTransform,
        intent: RectangleSelectionIntent,
        targets: &[SceneAnchor],
        index: &SceneAnchorIndex,
        frame: Arc<FrameStamp>,
    ) -> Result<Request, String> {
        if targets.len() > MAX_OCCURRENCES {
            return Err(UNSUPPORTED.into());
        }
        let depth = self.qualify(camera, index)?;
        let meshes = self.meshes.as_ref().ok_or(UNSUPPORTED)?;
        let extent = camera_value.logical_viewport_size().ok_or(UNSUPPORTED)?;
        let input = Vec2::from_array(intent.viewport_size);
        let map = |point| {
            super::super::hover::map_pointer_to_camera_viewport(
                Vec2::from_array(point),
                input,
                extent,
            ) / extent
        };
        let a = map(intent.start);
        let b = map(intent.end);
        let min = a.min(b).clamp(Vec2::ZERO, Vec2::ONE);
        let max = a.max(b).clamp(Vec2::ZERO, Vec2::ONE);
        if !min.is_finite() || !max.is_finite() || min.cmpge(max).any() {
            return Err(UNSUPPORTED.into());
        }
        let mut by_anchor = targets
            .iter()
            .cloned()
            .map(|anchor| (anchor, Vec::new()))
            .collect::<BTreeMap<_, _>>();
        if by_anchor.len() != targets.len() {
            return Err("Duplicate rectangle candidate identities".into());
        }
        let mut occluders = BTreeMap::<SceneAnchor, Vec<Part>>::new();
        let mut geometry = HashMap::<AssetId<Mesh>, Arc<Vec<[f32; 3]>>>::new();
        let mut budget = MAX_VERTICES;
        // Retain every qualified contributor, including non-candidates.
        // Each expanded occurrence is charged against the same vertex budget.
        // Render-world filtering later excludes only positively absent bins.
        for part in &depth.parts {
            let vertices = if let Some(vertices) = geometry.get(&part.mesh) {
                vertices.clone()
            } else {
                let vertices = Arc::new(
                    triangle_vertices(meshes.get(part.mesh).ok_or(UNSUPPORTED)?, budget)
                        .ok_or(UNSUPPORTED)?,
                );
                geometry.insert(part.mesh, vertices.clone());
                vertices
            };
            budget = budget.checked_sub(vertices.len()).ok_or(UNSUPPORTED)?;
            let parts = match by_anchor.get_mut(&part.anchor) {
                Some(parts) => parts,
                None => occluders.entry(part.anchor.clone()).or_default(),
            };
            parts.push(Part {
                entity: part.entity,
                mesh: part.mesh,
                world_from_local: part.world_from_local,
                vertices,
                double_sided: part.double_sided,
            });
        }
        let candidates = by_anchor
            .into_iter()
            .map(|(anchor, parts)| {
                if parts.is_empty() {
                    return Err(UNSUPPORTED.to_owned());
                }
                Ok(Candidate { anchor, parts })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let occluders = occluders
            .into_iter()
            .map(|(anchor, parts)| Candidate { anchor, parts })
            .collect::<Vec<_>>();
        if candidates.len().saturating_add(occluders.len()) > MAX_OCCURRENCES {
            return Err(UNSUPPORTED.into());
        }
        Ok(Request {
            sequence,
            camera,
            clip_from_view: camera_value.clip_from_view(),
            world_from_view: transform.to_matrix(),
            rectangle: [min.x.into(), min.y.into(), max.x.into(), max.y.into()],
            candidates,
            occluders,
            depth,
            frame,
        })
    }
}

fn triangle_vertices(mesh: &Mesh, budget: usize) -> Option<Vec<[f32; 3]>> {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return None;
    }
    let positions = mesh
        .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .ok()
        .flatten()?
        .as_float3()?;
    let count = mesh
        .indices()
        .map_or(positions.len(), |indices| indices.len());
    if count == 0 || count % 3 != 0 || count > budget {
        return None;
    }
    (0..count)
        .map(|offset| {
            let index = match mesh.indices() {
                Some(bevy::mesh::Indices::U16(indices)) => usize::from(*indices.get(offset)?),
                Some(bevy::mesh::Indices::U32(indices)) => *indices.get(offset)? as usize,
                None => offset,
            };
            let point = *positions.get(index)?;
            Vec3::from_array(point).is_finite().then_some(point)
        })
        .collect()
}

// Read the actual main world after transform/visibility propagation, not a
// subset of the entities frozen at preparation. The render-world submission
// requires this positive qualification on its current extraction.
//
// `FrameSources` reads `Option<NonSend<LiveStage>>` from `MainWorld`, but
// `Extract::init_access` only registers `Res<MainWorld>` and does not propagate
// non-sendness to the `ExtractSchedule` system; pin this system to the main
// thread via `NonSendMarker`.
pub(super) fn extract_request(
    trial: Res<VisibilityTrial>,
    sources: Extract<VisibilitySources>,
    frame: Extract<FrameSources>,
    index: Extract<Option<Res<SceneAnchorIndex>>>,
    _main_thread: NonSendMarker,
) {
    let Some(request) = trial.next() else {
        return;
    };
    if !index
        .as_ref()
        .is_some_and(|index| sources.matches_request(&request, index))
        || frame.snapshot(FrameRoute::Resident).as_ref() != Some(request.frame.as_ref())
    {
        trial.finish(
            request.sequence,
            Err("Complete depth source or presentation changed before extraction".into()),
        );
        return;
    }
    trial.mark_qualified(request.sequence);
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/rectangle_depth_source_tests.rs"]
pub(super) mod tests;
