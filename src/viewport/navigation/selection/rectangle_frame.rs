//! A transaction-local proof of the presentation observed at press time.
//!
//! Use the existing scene/residency/clip owners and Bevy change ticks. No
//! persistent geometry index or additional selection authority is maintained.
use std::collections::HashMap;
use std::sync::Arc;

use bevy::camera::visibility::RenderLayers;
use bevy::ecs::change_detection::{DetectChanges, Tick};
use bevy::ecs::system::SystemParam;
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::prelude::*;
use usd_bevy::route::{gpu_instancing::UsdInstancedDraw, instancer::UsdPrototypePart};
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};

use super::SelectedTargets;
use super::rectangle_selection::SourceReadiness;
use crate::viewport::navigation::section_box::{SectionBoxState, SectionClipProjectionState};
use crate::viewport::rendering::residency::{GeneratedLodSource, SceneResidencyOccurrence};
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::stage::StageInfo;

// A source proof is metadata only. Bound the total number of visited nodes
// (including support ancestors), not just the number of selected occurrences.
const MAX_FRAME_NODES: usize = 750_000;

#[derive(Clone, Debug, PartialEq)]
struct NodeStamp {
    parent: Option<Entity>,
    // Component removal changes Option to None; replacement changes its tick.
    ticks: [Option<Tick>; 6],
}

#[derive(Clone, Debug, PartialEq)]
struct GeometryStamp {
    ticks: [Option<Tick>; 9],
}

#[derive(Clone, Debug, PartialEq)]
struct CameraStamp {
    entity: Entity,
    clip_from_view: Mat4,
    logical_size: Vec2,
    physical_size: UVec2,
    physical_position: UVec2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrameRoute {
    Canonical,
    Resident,
}

/// A revision from one fence can never authorize the other route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FrameRevision {
    pub(super) route: FrameRoute,
    pub(super) revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ResidentGeometryProof {
    binding: u64,
    canonical: Option<super::rectangle_selection::CanonicalFrameStamp>,
    progressive: Option<u64>,
    mesh_assets: Tick,
    sources: HashMap<Entity, GeometryStamp>,
}

#[derive(Clone, Debug, PartialEq)]
enum GeometryProof {
    // Only constructed with complete canonical authority, built-in routes,
    // default layers, no packed draws, and no active clipping.
    Canonical {
        source: super::rectangle_selection::CanonicalFrameStamp,
        visibility_revision: u64,
    },
    Resident(ResidentGeometryProof),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameStamp {
    scene: u64,
    hierarchy: Option<u64>,
    stage: Option<u64>,
    selection: u64,
    clipping: Option<(u64, bool)>,
    section: Option<u64>,
    camera: CameraStamp,
    geometry: GeometryProof,
    // Canonical: camera ancestry only. Resident: camera and source ancestry.
    nodes: HashMap<Entity, NodeStamp>,
}

fn changed<T: DetectChanges>(value: Option<T>) -> Option<Tick> {
    value.map(|value| value.last_changed())
}

impl FrameStamp {
    /// Static CPU triangles describe only an ordinary, unskinned, unmorphed
    /// resident mesh source. Qualify the hit entity itself so unrelated
    /// deformed siblings do not block a valid static hit, while hits on
    /// deformed, packed, generated-LOD, canonical, or untracked entities fail
    /// closed.
    pub(crate) fn static_surface_alignment_ready_for(&self, entity: Entity) -> bool {
        match &self.geometry {
            GeometryProof::Resident(proof) => proof.sources.get(&entity).is_some_and(|source| {
                source.ticks[0].is_some()
                    && source.ticks[1].is_none()
                    && source.ticks[2].is_none()
                    && source.ticks[6].is_none()
                    && source.ticks[7].is_none()
            }),
            GeometryProof::Canonical { .. } => false,
        }
    }

    pub(super) fn route(&self) -> FrameRoute {
        match &self.geometry {
            GeometryProof::Canonical { .. } => FrameRoute::Canonical,
            GeometryProof::Resident(_) => FrameRoute::Resident,
        }
    }

    fn recent_geometry_change(&self, boundary: Tick, now: Tick) -> bool {
        let recent = |tick: Tick| tick.is_newer_than(boundary, now);
        let resident_changed = match &self.geometry {
            GeometryProof::Canonical { .. } => false,
            GeometryProof::Resident(proof) => {
                recent(proof.mesh_assets)
                    || proof
                        .sources
                        .values()
                        .any(|source| source.ticks.iter().flatten().copied().any(recent))
            }
        };
        resident_changed
            || self
                .nodes
                .values()
                .any(|node| node.ticks.iter().flatten().copied().any(recent))
    }
}

#[derive(SystemParam)]
pub(crate) struct FrameSources<'w, 's> {
    meshes: Option<Res<'w, Assets<Mesh>>>,
    index: Option<Res<'w, SceneAnchorIndex>>,
    hierarchy: Option<Res<'w, CurrentHierarchyProjection>>,
    stage: Option<Res<'w, StageInfo>>,
    selection: Option<Res<'w, SelectedTargets>>,
    clip: Option<Res<'w, SectionClipProjectionState>>,
    section: Option<Res<'w, SectionBoxState>>,
    readiness: SourceReadiness<'w>,
    cameras:
        Query<'w, 's, (Entity, &'static Camera, Option<&'static RenderLayers>), With<Camera3d>>,
    // Only explicit layer components can disqualify the canonical default-layer
    // route. No enumeration of ordinary resident mesh/source ancestry.
    source_layers: Query<
        'w,
        's,
        &'static RenderLayers,
        (
            With<Mesh3d>,
            Or<(
                With<UsdPrimRef>,
                With<UsdPrototypePart>,
                With<UsdMeshSubsetPart>,
                With<SceneResidencyOccurrence>,
                With<GeneratedLodSource>,
            )>,
        ),
    >,
    packed_sources: Query<'w, 's, Entity, With<UsdInstancedDraw>>,
    sources: Query<
        'w,
        's,
        (
            Entity,
            Option<Ref<'static, Mesh3d>>,
            Option<Ref<'static, UsdInstancedDraw>>,
            Option<Ref<'static, GeneratedLodSource>>,
            Option<Ref<'static, UsdPrimRef>>,
            Option<Ref<'static, UsdPrototypePart>>,
            Option<Ref<'static, UsdMeshSubsetPart>>,
            Option<Ref<'static, SceneResidencyOccurrence>>,
            Option<Ref<'static, SkinnedMesh>>,
            Option<Ref<'static, MeshMorphWeights>>,
        ),
        (
            Or<(With<Mesh3d>, With<UsdInstancedDraw>)>,
            Or<(
                With<UsdPrimRef>,
                With<UsdPrototypePart>,
                With<UsdMeshSubsetPart>,
                With<SceneResidencyOccurrence>,
                With<GeneratedLodSource>,
                With<UsdInstancedDraw>,
            )>,
        ),
    >,
    nodes: Query<
        'w,
        's,
        (
            Option<Ref<'static, ChildOf>>,
            Option<Ref<'static, Transform>>,
            Option<Ref<'static, GlobalTransform>>,
            Option<Ref<'static, Visibility>>,
            Option<Ref<'static, InheritedVisibility>>,
            Option<Ref<'static, RenderLayers>>,
        ),
    >,
}

impl FrameSources<'_, '_> {
    pub(super) fn selection_revision(&self) -> Option<u64> {
        self.selection
            .as_ref()
            .map(|selection| selection.revision())
    }

    pub(super) fn scene_index(&self) -> Option<&SceneAnchorIndex> {
        self.index.as_deref()
    }

    pub(super) fn hierarchy_projection(&self) -> Option<&CurrentHierarchyProjection> {
        self.hierarchy.as_deref()
    }

    pub(super) fn execution_view(
        &self,
        view: &crate::viewport::navigation::interaction::InteractionView<'_, '_>,
    ) -> Option<(
        viewport_protocol::viewport::interaction::InteractionStamp,
        bool,
    )> {
        Some(
            view.stamp(
                self.stage
                    .as_ref()
                    .map_or(0, |stage| stage.activation_generation),
                self.index.as_ref()?.revision(),
                self.hierarchy
                    .as_ref()
                    .map_or(0, |projection| projection.revision()),
                self.selection_revision()?,
                self.section.as_deref(),
            ),
        )
    }

    pub(super) fn snapshot(&self, route: FrameRoute) -> Option<FrameStamp> {
        let index = self.index.as_ref()?;
        if self
            .clip
            .as_ref()
            .is_some_and(|clip| clip.crop_unsupported_count != 0)
            || (self
                .section
                .as_ref()
                .is_some_and(|section| section.enabled && section.visible)
                && self.clip.is_none())
        {
            return None;
        }
        let mut cameras = self
            .cameras
            .iter()
            .filter(|(_, camera, _)| camera.is_active);
        let (camera_entity, camera, camera_layers) = cameras.next()?;
        if cameras.next().is_some() {
            return None;
        }
        let logical_size = camera.logical_viewport_size()?;
        let physical_size = camera.physical_viewport_size()?;
        let physical_position = camera
            .viewport
            .as_ref()
            .map_or(UVec2::ZERO, |viewport| viewport.physical_position);
        let camera = CameraStamp {
            entity: camera_entity,
            clip_from_view: camera.clip_from_view(),
            logical_size,
            physical_size,
            physical_position,
        };
        let clipping = self
            .clip
            .as_ref()
            .map(|clip| (clip.pick_revision(), clip.active_volumes()));
        let mut nodes = HashMap::new();
        self.record_ancestry(camera_entity, &mut nodes)?;
        let geometry = match route {
            FrameRoute::Canonical => {
                let default_layers = RenderLayers::default();
                // The existing source owner certifies source, population,
                // purpose, time and built-in routes. Check the explicitly
                // represented runtime exclusions on each qualification.
                if clipping.is_some_and(|(_, active)| active)
                    || camera_layers.is_some_and(|layers| layers != &default_layers)
                    || self
                        .source_layers
                        .iter()
                        .any(|layers| layers != &default_layers)
                    || self.packed_sources.iter().next().is_some()
                {
                    return None;
                }
                GeometryProof::Canonical {
                    source: self.readiness.canonical_route_stamp(index)?,
                    visibility_revision: index.selection_visibility_revision(),
                }
            }
            FrameRoute::Resident => {
                if !self.readiness.complete(index) {
                    return None;
                }
                let mut sources = HashMap::new();
                for (entity, mesh, packed, lod, prim, part, subset_part, resident, skin, morph) in
                    &self.sources
                {
                    if sources.len() >= MAX_FRAME_NODES {
                        return None;
                    }
                    let (_, _, global, _, visible, _) = self.nodes.get(entity).ok()?;
                    if global.is_none() || visible.is_none() {
                        return None;
                    }
                    sources.insert(
                        entity,
                        GeometryStamp {
                            ticks: [
                                changed(mesh),
                                changed(packed),
                                changed(lod),
                                changed(prim),
                                changed(part),
                                changed(resident),
                                changed(skin),
                                changed(morph),
                                changed(subset_part),
                            ],
                        },
                    );
                    self.record_ancestry(entity, &mut nodes)?;
                }
                GeometryProof::Resident(ResidentGeometryProof {
                    binding: index.resident_binding_revision(),
                    canonical: self.readiness.canonical_stamp(index),
                    progressive: self.readiness.progressive_generation(),
                    mesh_assets: self.meshes.as_ref()?.last_changed(),
                    sources,
                })
            }
        };
        Some(FrameStamp {
            scene: index.revision(),
            hierarchy: self.hierarchy.as_ref().map(|value| value.revision()),
            stage: self.stage.as_ref().map(|stage| stage.activation_generation),
            selection: self.selection.as_ref()?.revision(),
            clipping,
            section: self
                .section
                .as_ref()
                .filter(|section| section.enabled)
                .map(|section| section.revision),
            camera,
            geometry,
            nodes,
        })
    }

    fn record_ancestry(
        &self,
        mut entity: Entity,
        nodes: &mut HashMap<Entity, NodeStamp>,
    ) -> Option<()> {
        // Insert each support ancestor once, sharing ancestry across parts.
        // A missing or cyclic ancestry fails closed, not a guessed transform.
        let mut path = Vec::new();
        for _ in 0..256 {
            if path.contains(&entity) {
                return None;
            }
            if nodes.contains_key(&entity) {
                return Some(());
            }
            if nodes.len() >= MAX_FRAME_NODES {
                return None;
            }
            let (parent, local, global, visibility, inherited, layers) =
                self.nodes.get(entity).ok()?;
            let parent_entity = parent.as_ref().map(|parent| parent.parent());
            nodes.insert(
                entity,
                NodeStamp {
                    parent: parent_entity,
                    ticks: [
                        changed(parent),
                        changed(local),
                        changed(global),
                        changed(visibility),
                        changed(inherited),
                        changed(layers),
                    ],
                },
            );
            path.push(entity);
            let Some(parent) = parent_entity else {
                return Some(());
            };
            entity = parent;
        }
        None
    }
}

/// One active press/FIFO transaction observes metadata changes monotonically.
/// A→B→A observations still retire the original press. The snapshot is released
/// when the last rectangle/press is retired; it is not a second scene index.
#[derive(Default)]
pub(super) struct FrameFence {
    revision: u64,
    observed: Option<Arc<FrameStamp>>,
    last_frame: Option<Tick>,
    prior_frame: Option<Tick>,
}

impl FrameFence {
    pub(super) fn observe(&mut self, snapshot: Option<FrameStamp>) -> Option<u64> {
        if self.observed.as_deref() != snapshot.as_ref() {
            self.revision = self.revision.wrapping_add(1);
            self.observed = snapshot.map(Arc::new);
        }
        self.observed.as_ref().map(|_| self.revision)
    }

    pub(super) fn press_revision(&self, now: Tick) -> Option<u64> {
        let stamp = self.observed.as_ref()?;
        // With clipping active require two completed presentation
        // boundaries since a source change, allowing its Update classifier to
        // see the propagated transforms and asset events on a subsequent frame.
        let boundary = if stamp.clipping.is_some_and(|(_, active)| active) {
            self.prior_frame?
        } else {
            self.last_frame?
        };
        (!stamp.recent_geometry_change(boundary, now)).then_some(self.revision)
    }

    pub(super) fn matches(&self, revision: Option<u64>) -> bool {
        self.observed.is_some() && revision == Some(self.revision)
    }

    pub(super) fn snapshot(&self) -> Option<Arc<FrameStamp>> {
        self.observed.clone()
    }

    pub(super) fn active(&self) -> bool {
        self.observed.is_some()
    }

    pub(super) fn finish_frame(&mut self, tick: Tick, snapshot: Option<FrameStamp>) -> bool {
        self.prior_frame = self.last_frame.replace(tick);
        if !self.active() {
            return false;
        }
        let matched = self.observed.as_deref() == snapshot.as_ref();
        self.observe(snapshot);
        matched
    }

    pub(super) fn retire(&mut self) {
        if self.observed.take().is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/rectangle_frame_tests.rs"]
pub(super) mod tests;
