//! Complete, atomic directional rectangle query over qualified scene geometry.
use std::collections::{BTreeMap, HashMap};

use bevy::camera::visibility::RenderLayers;
use bevy::ecs::system::SystemParam;
use bevy::math::{DMat4, DVec3, DVec4};
use bevy::mesh::{PrimitiveTopology, morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::prelude::*;
use usd_bevy::route::gpu_instancing::UsdInstancedDraw;
use viewport_protocol::viewport::interaction::{RectangleSelectionIntent, SelectionOperation};
use viewport_protocol::{MAX_SELECTION_TARGETS, SceneAnchor};

use super::SelectedTargets;
use super::rectangle_frame::FrameRoute;
use super::rectangle_geometry::{
    GeometryError, GeometryQuery, OccurrenceCoverage, SelectionRectangle,
};
use crate::viewport::navigation::section_box::{SectionBoxState, SectionClipProjectionState};
use crate::viewport::rendering::residency::{
    CanonicalSpatialStamp, GeneratedLodSource, ResidencyAuthority, VisualStreamingHealth,
};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use usd_bevy::live::source_mesh::CanonicalStaticMeshInput;

pub(super) type CanonicalFrameStamp = (
    CanonicalSpatialStamp,
    usd_bevy::DisplayPurposes,
    Option<u64>,
);

// Explicit rejection rather than truncated coverage. These initial limits
// need profiling against representative engineering models.
const MAX_PRIMITIVES: usize = 8_000_000;
const MAX_SOURCE_VERTICES: usize = 8_000_000;
const MAX_PARTS: usize = 500_000;

#[derive(Debug)]
pub(super) enum RectangleError {
    Geometry(GeometryError),
    IncompleteSource,
    InvalidOccurrence,
    UnsupportedMesh,
    UnsupportedClipping,
    Budget,
    Capacity,
}

impl From<GeometryError> for RectangleError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl std::fmt::Display for RectangleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Geometry(error) => write!(formatter, "Invalid rectangle geometry: {error:?}"),
            Self::IncompleteSource => {
                formatter.write_str("Relevant authoritative geometry or spatial membership is unqualified; selection unchanged")
            }
            Self::InvalidOccurrence => {
                formatter.write_str("Occurrence identity is not current; selection unchanged")
            }
            Self::UnsupportedMesh => formatter.write_str(
                "A candidate has unsupported or unavailable source geometry; selection unchanged",
            ),
            Self::UnsupportedClipping => formatter
                .write_str("Current clipping coverage is not qualified; selection unchanged"),
            Self::Budget => {
                formatter.write_str("Rectangle geometry work limit exceeded; selection unchanged")
            }
            Self::Capacity => {
                formatter.write_str("Rectangle exceeds selection capacity; selection unchanged")
            }
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct RectangleSources<'w, 's> {
    meshes: Option<Res<'w, Assets<Mesh>>>,
    renderables: Query<
        'w,
        's,
        (
            Entity,
            &'static Mesh3d,
            &'static GlobalTransform,
            &'static InheritedVisibility,
            Option<&'static GeneratedLodSource>,
            Has<SkinnedMesh>,
            Has<MeshMorphWeights>,
            Option<&'static RenderLayers>,
            Has<usd_bevy::UsdPrimRef>,
            Has<usd_bevy::route::instancer::UsdPrototypePart>,
        ),
        Or<(
            With<usd_bevy::UsdPrimRef>,
            With<usd_bevy::route::instancer::UsdPrototypePart>,
            With<crate::viewport::rendering::residency::SceneResidencyOccurrence>,
            With<GeneratedLodSource>,
        )>,
    >,
    packed: Query<
        'w,
        's,
        (
            &'static UsdInstancedDraw,
            &'static GlobalTransform,
            &'static InheritedVisibility,
            Option<&'static RenderLayers>,
        ),
    >,
    camera_layers: Query<'w, 's, Option<&'static RenderLayers>, With<Camera3d>>,
    parents: Query<'w, 's, &'static ChildOf>,
    readiness: SourceReadiness<'w>,
}

#[derive(SystemParam)]
pub(super) struct SourceReadiness<'w> {
    residency: Option<Res<'w, ResidencyAuthority>>,
    cached: Option<Res<'w, crate::viewport::rendering::residency::SceneResidencyProjection>>,
    streaming: Option<Res<'w, VisualStreamingHealth>>,
    progressive: Option<Res<'w, usd_bevy::ProgressiveProjectionState>>,
    live: Option<NonSend<'w, usd_bevy::LiveStage>>,
    purposes: Option<Res<'w, usd_bevy::DisplayPurposes>>,
    time: Option<Res<'w, usd_bevy::StageTime>>,
    registry: Option<Res<'w, usd_bevy::SchemaRegistry>>,
}

impl SourceReadiness<'_> {
    pub(super) fn canonical_stamp(&self, index: &SceneAnchorIndex) -> Option<CanonicalFrameStamp> {
        if !self.registry.as_ref()?.has_only_builtin_routes() {
            return None;
        }
        Some((
            self.residency
                .as_ref()?
                .canonical_spatial_stamp(self.live.as_deref()?, index)?,
            self.purposes.as_deref().copied().unwrap_or_default(),
            self.time.as_ref().map(|time| time.current.to_bits()),
        ))
    }

    /// Choose a separately qualified resident proof before the gesture when
    /// the canonical ledger identifies known unsupported visible geometry.
    pub(super) fn canonical_route_stamp(
        &self,
        index: &SceneAnchorIndex,
    ) -> Option<CanonicalFrameStamp> {
        let stamp = self.canonical_stamp(index)?;
        if self
            .residency
            .as_ref()?
            .canonical_requires_resident_route(index, MAX_PARTS)
        {
            return None;
        }
        Some(stamp)
    }

    // Legacy resident/packed/clipped routes retain their proof requirements.
    // Canonical source selection has its own independent membership proof.
    pub(super) fn complete(&self, index: &SceneAnchorIndex) -> bool {
        !(self
            .progressive
            .as_ref()
            .is_some_and(|state| state.readiness() != usd_bevy::ProjectionReadiness::Ready)
            || self.streaming.as_ref().is_some_and(|health| {
                health.incomplete || health.awaiting_payloads || health.lod_error.is_some()
            })
            || self
                .residency
                .as_ref()
                .is_some_and(|authority| !authority.rectangle_source_complete())
            || self
                .cached
                .as_ref()
                .is_some_and(|cache| !cache.rectangle_source_complete())
            || (index.has_logical_authority() && !index.logical_hierarchy_available()))
    }

    pub(super) fn progressive_generation(&self) -> Option<u64> {
        self.progressive.as_ref().map(|state| state.generation())
    }
}

impl RectangleSources<'_, '_> {
    pub(super) fn select(
        &self,
        route: FrameRoute,
        camera_entity: Entity,
        camera: &Camera,
        camera_transform: &GlobalTransform,
        intent: RectangleSelectionIntent,
        index: &SceneAnchorIndex,
        selection: &SelectedTargets,
        clip: Option<&SectionClipProjectionState>,
        section: Option<&SectionBoxState>,
    ) -> Result<Vec<SceneAnchor>, RectangleError> {
        if clip.is_some_and(|clip| clip.crop_unsupported_count != 0) {
            return Err(RectangleError::UnsupportedClipping);
        }
        if section.is_some_and(|state| state.enabled && state.visible) && clip.is_none() {
            return Err(RectangleError::UnsupportedClipping);
        }
        let viewport = camera
            .logical_viewport_size()
            .ok_or(GeometryError::InvalidView)?;
        let input = Vec2::from_array(intent.viewport_size);
        if !viewport.is_finite()
            || viewport.min_element() <= 0.0
            || !input.is_finite()
            || input.min_element() <= 0.0
        {
            return Err(GeometryError::InvalidView.into());
        }
        // Use the point-pick coordinate mapping, including letterbox removal.
        let start = super::hover::map_pointer_to_camera_viewport(
            Vec2::from_array(intent.start),
            input,
            viewport,
        );
        let end = super::hover::map_pointer_to_camera_viewport(
            Vec2::from_array(intent.end),
            input,
            viewport,
        );
        let rectangle = SelectionRectangle::from_content_pixels(
            start.as_dvec2(),
            end.as_dvec2(),
            viewport.as_dvec2(),
        )?;
        let matrix = camera.clip_from_view() * camera_transform.to_matrix().inverse();
        let mut query = GeometryQuery::new(rectangle, matrix.as_dmat4(), MAX_PRIMITIVES)?;
        let default_layers = RenderLayers::default();
        let layers = self
            .camera_layers
            .get(camera_entity)
            .map_err(|_| GeometryError::InvalidView)?
            .unwrap_or(&default_layers);
        // The press chose one proof route. A candidate failure may not use
        // a different route without a separately qualified transaction.
        if route == FrameRoute::Canonical {
            if intent.visible_only
                || clip.is_some_and(SectionClipProjectionState::active_volumes)
                || layers != &default_layers
            {
                return Err(RectangleError::IncompleteSource);
            }
            let stamp = self
                .readiness
                .canonical_stamp(index)
                .ok_or(RectangleError::IncompleteSource)?;
            let targets = self
                .select_canonical(index, stamp, &mut query)?
                .ok_or(RectangleError::IncompleteSource)?;
            return checked_targets(targets, intent.operation, &selection.0.targets);
        }
        // Existing packed, deformed/unqualified, clipping and GPU trial routes
        // do not inherit a canonical-static qualification they do not have.
        if !self.readiness.complete(index) {
            return Err(RectangleError::IncompleteSource);
        }
        let meshes = self
            .meshes
            .as_ref()
            .ok_or(RectangleError::UnsupportedMesh)?;
        let mut work = CoverageWork::default();
        let mut assets = HashMap::new();
        let mut packed_assets = HashMap::new();
        for (entity, mesh, global, visible, full, skinned, morph, entity_layers, prim, prototype) in
            &self.renderables
        {
            if !visible.get()
                || clip.is_some_and(|clip| clip.is_excluded(entity))
                || !layers.intersects(entity_layers.unwrap_or(&default_layers))
            {
                continue;
            }
            // Exactly the same support-child resolution as ordinary point picks.
            let Some(anchor) = super::hover::anchor_for_hit(entity, index, &self.parents) else {
                return Err(RectangleError::InvalidOccurrence);
            };
            if !index.contains_logical_anchor(&anchor) && !index.is_point_target(&anchor) {
                return Err(RectangleError::InvalidOccurrence);
            }
            if !index.visibility_for_anchor(&anchor).is_visible() {
                continue;
            }
            if skinned || morph {
                return Err(RectangleError::UnsupportedMesh);
            }
            // The clipping owner classifies geometry by these source markers.
            // A cache attachment without one cannot inherit an empty plane
            // list as a proof of being inside an active crop.
            if clip.is_some_and(SectionClipProjectionState::active_volumes)
                && !prim
                && !prototype
                && full.is_none()
            {
                return Err(RectangleError::UnsupportedClipping);
            }
            let handle = full.map_or(&mesh.0, |source| &source.0);
            let source = meshes.get(handle).ok_or(RectangleError::UnsupportedMesh)?;
            let planes = match clip {
                Some(clip) => clip
                    .selection_planes(entity)
                    .ok_or(RectangleError::UnsupportedClipping)?,
                None => Vec::new(),
            };
            let id = handle.id();
            let bounds = match assets.get(&id) {
                Some(bounds) => *bounds,
                None => {
                    let bounds = source_bounds(
                        source,
                        &mut work.remaining_vertices,
                        &mut work.remaining_indices,
                    )?;
                    assets.insert(id, bounds);
                    bounds
                }
            };
            let transform = global.to_matrix().as_dmat4();
            work.part(
                &anchor,
                transform,
                bounds,
                &planes,
                &query,
                GeometrySource::Mesh(source),
            )?;
        }
        for (draw, global, visible, entity_layers) in &self.packed {
            if !visible.get() || !layers.intersects(entity_layers.unwrap_or(&default_layers)) {
                continue;
            }
            // Packed instancing is disabled during crop/section. Do not
            // silently use an unclipped packed representation during transition.
            if clip.is_some_and(SectionClipProjectionState::active_volumes) {
                return Err(RectangleError::UnsupportedClipping);
            }
            let vertices = draw.selection_vertices();
            if vertices.is_empty() || vertices.len() % 3 != 0 {
                return Err(RectangleError::UnsupportedMesh);
            }
            let identity = (vertices.as_ptr(), vertices.len());
            let bounds = if let Some(bounds) = packed_assets.get(&identity) {
                *bounds
            } else {
                let (min, max) = draw
                    .selection_bounds()
                    .ok_or(RectangleError::UnsupportedMesh)?;
                let bounds = (min.as_dvec3(), max.as_dvec3());
                packed_assets.insert(identity, bounds);
                bounds
            };
            for (logical_id, local) in draw.selection_rows() {
                let anchor = index
                    .point_anchor(draw.selection_instancer(), logical_id)
                    .ok_or(RectangleError::InvalidOccurrence)?;
                if !index.visibility_for_anchor(&anchor).is_visible() {
                    continue;
                }
                let transform = (global.to_matrix() * local).as_dmat4();
                work.part(
                    &anchor,
                    transform,
                    bounds,
                    &[],
                    &query,
                    GeometrySource::Packed(vertices),
                )?;
            }
        }
        let targets = work.evaluate(&mut query)?;
        // For visible-only, apply operation capacity after GPU visibility, not
        // to the larger through-selection candidate set.
        if intent.visible_only {
            Ok(targets)
        } else {
            checked_targets(targets, intent.operation, &selection.0.targets)
        }
    }

    /// None means the press's canonical proof cannot qualify the population.
    /// Reject atomically; never fall back using a weaker proof.
    fn select_canonical(
        &self,
        index: &SceneAnchorIndex,
        frame_stamp: CanonicalFrameStamp,
        query: &mut GeometryQuery,
    ) -> Result<Option<Vec<SceneAnchor>>, RectangleError> {
        let (stamp, purposes, time_bits) = frame_stamp;
        let time = time_bits.map(f64::from_bits);
        let authority = self
            .readiness
            .residency
            .as_deref()
            .ok_or(RectangleError::IncompleteSource)?;
        let live = self
            .readiness
            .live
            .as_deref()
            .ok_or(RectangleError::IncompleteSource)?;
        let (members, unresolved) = authority
            .canonical_rectangle_candidates(stamp, query.spatial_planes(), MAX_PARTS)
            .ok_or(RectangleError::IncompleteSource)?;
        // An unknown branch may contain a descendant with a later visibility
        // override. A missing bound is not a proof of disjointness. A known
        // source can only be omitted under an explicit current hidden intent.
        if unresolved.iter().any(|row| row.unknown_descendants) {
            return Err(RectangleError::IncompleteSource);
        }
        if unresolved
            .iter()
            .any(|row| index.visibility_override(&row.source) != Some(false))
        {
            return Ok(None);
        }
        // FrameSources independently checks the runtime-layer/packed eligibility
        // at press, preparation, post-propagation and final dispatch.
        let mut work = CoverageWork::default();
        if members.len() > MAX_PARTS {
            return Err(RectangleError::Budget);
        }
        for member in members {
            if !index.contains_logical_anchor(&member.anchor) {
                return Err(RectangleError::InvalidOccurrence);
            }
            for part in &member.parts {
                // The logical forest contains collapsed sources as well as
                // displayed anchors. Do not infer visibility from residency.
                let visible = index
                    .logical_visibility(&part.source)
                    .ok_or(RectangleError::IncompleteSource)?;
                if !visible || !purposes.shows(&part.purpose) {
                    continue;
                }
                if let Some(bounds) = part.bounds
                    && query.direction() == super::rectangle_geometry::Direction::Crossing
                    && !query.may_intersect_bounds(
                        DVec3::from_array(bounds.min),
                        DVec3::from_array(bounds.max),
                        &[],
                    )?
                {
                    continue;
                }
                let source = CanonicalStaticMeshInput::capture_at(
                    live,
                    stamp.source,
                    &part.source.prim_path,
                    time,
                    work.remaining_vertices,
                )
                .ok_or(RectangleError::UnsupportedMesh)?;
                work.remaining_vertices = work
                    .remaining_vertices
                    .checked_sub(source.source_work())
                    .ok_or(RectangleError::Budget)?;
                let transform = source.world_from_local().as_dmat4();
                // A matching cache address/hash and enclosing AABB do not
                // establish geometric equivalence to the canonical mesh.
                // Reuse the canonical source reader until the cache producer
                // can supply that stronger proof.
                let mesh = source
                    .prepare_at(live, time)
                    .ok_or(RectangleError::UnsupportedMesh)?;
                let bounds = source_bounds(
                    &mesh,
                    &mut work.remaining_vertices,
                    &mut work.remaining_indices,
                )?;
                // Independently verify decoded/expanded geometry cannot leave
                // the published envelope. A changed or inconsistent source
                // cannot silently change either broad or narrow phase.
                let (world_min, world_max) = world_bounds(bounds, transform)?;
                if let Some(envelope) = part.bounds
                    && (world_min.cmplt(DVec3::from_array(envelope.min)).any()
                        || world_max.cmpgt(DVec3::from_array(envelope.max)).any())
                {
                    return Err(RectangleError::IncompleteSource);
                }
                work.part(
                    &member.anchor,
                    transform,
                    bounds,
                    &[],
                    query,
                    GeometrySource::OwnedMesh(Box::new(mesh)),
                )?;
            }
        }
        let targets = work.evaluate(query)?;
        if self.readiness.canonical_stamp(index) != Some(frame_stamp) {
            return Err(RectangleError::IncompleteSource);
        }
        Ok(Some(targets))
    }
}

struct Part<'a> {
    transform: DMat4,
    planes: &'a [DVec4],
    coverage: &'a mut OccurrenceCoverage,
}

enum GeometrySource<'a> {
    Mesh(&'a Mesh),
    OwnedMesh(Box<Mesh>),
    Packed(&'a [[f32; 4]]),
}

struct QualifiedPart<'a> {
    transform: DMat4,
    planes: Vec<DVec4>,
    possible_overlap: bool,
    source: GeometrySource<'a>,
}

struct CoverageWork<'a> {
    groups: BTreeMap<SceneAnchor, Vec<QualifiedPart<'a>>>,
    remaining_vertices: usize,
    remaining_parts: usize,
    remaining_indices: usize,
}

impl Default for CoverageWork<'_> {
    fn default() -> Self {
        Self {
            groups: BTreeMap::new(),
            remaining_vertices: MAX_SOURCE_VERTICES,
            remaining_parts: MAX_PARTS,
            remaining_indices: MAX_PRIMITIVES * 3,
        }
    }
}

impl<'a> CoverageWork<'a> {
    fn part(
        &mut self,
        anchor: &SceneAnchor,
        transform: DMat4,
        bounds: (DVec3, DVec3),
        planes: &[Vec4],
        query: &GeometryQuery,
        source: GeometrySource<'a>,
    ) -> Result<(), RectangleError> {
        self.remaining_parts = self
            .remaining_parts
            .checked_sub(1)
            .ok_or(RectangleError::Budget)?;
        let planes: Vec<_> = planes.iter().map(|plane| plane.as_dvec4()).collect();
        let (min, max) = world_bounds(bounds, transform)?;
        let possible_overlap = query.may_intersect_bounds(min, max, &planes)?;
        self.groups
            .entry(anchor.clone())
            .or_default()
            .push(QualifiedPart {
                transform,
                planes,
                possible_overlap,
                source,
            });
        Ok(())
    }

    fn evaluate(self, query: &mut GeometryQuery) -> Result<Vec<SceneAnchor>, RectangleError> {
        let mut targets = Vec::new();
        let direction = query.direction();
        let mut remaining_vertices = self.remaining_vertices;
        let mut packed_seen = std::collections::HashSet::new();
        for (anchor, mut parts) in self.groups {
            if !parts.iter().any(|part| part.possible_overlap) {
                continue;
            }
            // A window needs every part of each possibly intersecting
            // occurrence. Crossing can omit parts proven disjoint.
            if direction == super::rectangle_geometry::Direction::Crossing {
                parts.retain(|part| part.possible_overlap);
            }
            // Qualify every relevant layout before a geometric early exit.
            // A disjoint static source with valid position/index bounds need
            // not support a narrow-phase primitive layout.
            for part in &parts {
                match &part.source {
                    GeometrySource::Mesh(mesh) => {
                        primitive_layout(mesh, source_positions(mesh)?.len())?;
                    }
                    GeometrySource::OwnedMesh(mesh) => {
                        primitive_layout(mesh, source_positions(mesh)?.len())?;
                    }
                    GeometrySource::Packed(vertices) => {
                        if packed_seen.insert((vertices.as_ptr(), vertices.len())) {
                            remaining_vertices = remaining_vertices
                                .checked_sub(vertices.len())
                                .ok_or(RectangleError::Budget)?;
                        }
                    }
                }
            }
            let mut coverage = OccurrenceCoverage::default();
            for source in parts {
                let part = Part {
                    transform: source.transform,
                    planes: &source.planes,
                    coverage: &mut coverage,
                };
                match source.source {
                    GeometrySource::Mesh(mesh) => mesh_relations(mesh, part, query)?,
                    GeometrySource::OwnedMesh(mesh) => mesh_relations(&mesh, part, query)?,
                    GeometrySource::Packed(vertices) => packed_relations(vertices, part, query)?,
                }
                if coverage.decided(direction) {
                    break;
                }
            }
            if coverage.qualifies(direction) {
                targets.push(anchor);
            }
        }
        Ok(targets)
    }
}

fn primitive_width(mesh: &Mesh) -> Result<usize, RectangleError> {
    match mesh.primitive_topology() {
        PrimitiveTopology::TriangleList => Ok(3),
        PrimitiveTopology::LineList => Ok(2),
        _ => Err(RectangleError::UnsupportedMesh),
    }
}

fn source_positions(mesh: &Mesh) -> Result<&[[f32; 3]], RectangleError> {
    mesh.try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .ok()
        .flatten()
        .and_then(|attribute| attribute.as_float3())
        .ok_or(RectangleError::UnsupportedMesh)
}

/// Qualify a potentially contributing source's exact narrow-phase layout.
fn primitive_layout(mesh: &Mesh, vertices: usize) -> Result<(usize, usize), RectangleError> {
    let width = primitive_width(mesh)?;
    let count = mesh.indices().map_or(vertices, |indices| indices.len());
    if count == 0 || count % width != 0 {
        return Err(GeometryError::InvalidGeometry.into());
    }
    Ok((width, count))
}

fn source_bounds(
    mesh: &Mesh,
    budget: &mut usize,
    index_budget: &mut usize,
) -> Result<(DVec3, DVec3), RectangleError> {
    let positions = source_positions(mesh)?;
    *budget = budget
        .checked_sub(positions.len())
        .ok_or(RectangleError::Budget)?;
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    for position in positions {
        let point = Vec3::from_array(*position).as_dvec3();
        if !point.is_finite() {
            return Err(GeometryError::InvalidGeometry.into());
        }
        min = min.min(point);
        max = max.max(point);
    }
    if positions.is_empty() {
        return Err(RectangleError::UnsupportedMesh);
    }
    // Position/index validity is needed even for a disjoint bounds proof;
    // supported primitive layout is needed only for a contributing part.
    let count = mesh
        .indices()
        .map_or(positions.len(), |indices| indices.len());
    if count == 0 {
        return Err(GeometryError::InvalidGeometry.into());
    }
    *index_budget = index_budget
        .checked_sub(count)
        .ok_or(RectangleError::Budget)?;
    if mesh
        .indices()
        .is_some_and(|indices| indices.iter().any(|index| index >= positions.len()))
    {
        return Err(GeometryError::InvalidGeometry.into());
    }
    Ok((min, max))
}

fn world_bounds(
    (min, max): (DVec3, DVec3),
    matrix: DMat4,
) -> Result<(DVec3, DVec3), RectangleError> {
    if !matrix.is_finite() || !min.is_finite() || !max.is_finite() || min.cmpgt(max).any() {
        return Err(GeometryError::InvalidGeometry.into());
    }
    let mut low = DVec3::splat(f64::INFINITY);
    let mut high = DVec3::splat(f64::NEG_INFINITY);
    for i in 0..8 {
        let point = DVec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        let world = matrix.transform_point3(point);
        low = low.min(world);
        high = high.max(world);
    }
    // Account for cancellation in affine sums using absolute operand bounds.
    let m = min.abs().max(max.abs());
    let padding = (matrix.x_axis.truncate().abs() * m.x
        + matrix.y_axis.truncate().abs() * m.y
        + matrix.z_axis.truncate().abs() * m.z
        + matrix.w_axis.truncate().abs()
        + DVec3::ONE)
        * (32.0 * f64::EPSILON);
    Ok((low - padding, high + padding))
}

fn mesh_relations(
    mesh: &Mesh,
    part: Part<'_>,
    query: &mut GeometryQuery,
) -> Result<(), RectangleError> {
    let positions = source_positions(mesh)?;
    let indices = mesh.indices();
    let (width, count) = primitive_layout(mesh, positions.len())?;
    for start in (0..count).step_by(width) {
        let vertex = |offset: usize| -> Result<DVec3, RectangleError> {
            let index = match indices {
                Some(bevy::mesh::Indices::U16(values)) => usize::from(
                    *values
                        .get(start + offset)
                        .ok_or(GeometryError::InvalidGeometry)?,
                ),
                Some(bevy::mesh::Indices::U32(values)) => *values
                    .get(start + offset)
                    .ok_or(GeometryError::InvalidGeometry)?
                    as usize,
                None => start + offset,
            };
            let point = positions.get(index).ok_or(GeometryError::InvalidGeometry)?;
            Ok(part
                .transform
                .transform_point3(Vec3::from_array(*point).as_dvec3()))
        };
        let relation = if width == 3 {
            query.triangle([vertex(0)?, vertex(1)?, vertex(2)?], part.planes)?
        } else {
            query.segment([vertex(0)?, vertex(1)?], part.planes)?
        };
        part.coverage.include(relation);
        if part.coverage.decided(query.direction()) {
            break;
        }
    }
    Ok(())
}

fn packed_relations(
    vertices: &[[f32; 4]],
    part: Part<'_>,
    query: &mut GeometryQuery,
) -> Result<(), RectangleError> {
    if vertices.len() % 3 != 0 {
        return Err(GeometryError::InvalidGeometry.into());
    }
    for triangle in vertices.chunks_exact(3) {
        let point = |vertex: [f32; 4]| {
            part.transform
                .transform_point3(Vec4::from_array(vertex).truncate().as_dvec3())
        };
        part.coverage.include(query.triangle(
            [point(triangle[0]), point(triangle[1]), point(triangle[2])],
            part.planes,
        )?);
        if part.coverage.decided(query.direction()) {
            break;
        }
    }
    Ok(())
}

pub(super) fn checked_targets(
    mut targets: Vec<SceneAnchor>,
    operation: SelectionOperation,
    previous: &[SceneAnchor],
) -> Result<Vec<SceneAnchor>, RectangleError> {
    let prior = previous.iter().collect::<std::collections::HashSet<_>>();
    match operation {
        SelectionOperation::Replace => {}
        SelectionOperation::Add => targets.retain(|anchor| !prior.contains(anchor)),
        SelectionOperation::Remove => targets.retain(|anchor| prior.contains(anchor)),
    }
    let total = targets
        .len()
        .checked_add(if operation == SelectionOperation::Add {
            previous.len()
        } else {
            0
        })
        .ok_or(RectangleError::Capacity)?;
    if total > MAX_SELECTION_TARGETS {
        return Err(RectangleError::Capacity);
    }
    Ok(targets)
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/rectangle_selection_tests.rs"]
mod tests;
