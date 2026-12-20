//! Owned input and revision-checked publication for canonical mesh preparation.

use bevy::prelude::*;

use super::{LiveRevision, LiveStage, ProgressiveProjectionState, VisualContextId};
use crate::read::geom::{ReadMesh, read_mesh};
use crate::route::geom::{DeferredSourceMesh, MeshRoute, deferred_mesh_supported};
use crate::route::{PrimRoute, RouteCtx, StageTime, cache::intern_mesh, material::MaterialRoute};

/// Identity of an immutable canonical read, independent of the disposable
/// visual projection and of any render entity or camera residency reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CanonicalSourceRevision {
    stage: (u64, u64),
    composed: LiveRevision,
    authoring: LiveRevision,
}

impl CanonicalSourceRevision {
    pub fn capture(live: &LiveStage) -> Option<Self> {
        if live.is_authoring_frozen() {
            return None;
        }
        // Canonical source is independent of queued visual payload/LOD
        // notices. The synchronous authored generation fences source edits.
        Some(Self {
            stage: live.stage_identity(),
            composed: live.current_revision(),
            authoring: live.authoring_generation(),
        })
    }
}

/// Transaction-owned, revision-qualified geometry. The procedural variant
/// reuses the actual built-in projection tessellator. Deformation preserves
/// the source topology and applies evaluated point positions after expansion.
enum CanonicalStaticGeometry {
    Mesh(ReadMesh),
    Deformed {
        read: ReadMesh,
        points: Vec<[f32; 3]>,
    },
    Shape(Mesh),
}

struct SelectionSourceInspection {
    ancestry: Vec<openusd::sdf::Path>,
    mesh: bool,
    animated: bool,
    deformed: bool,
}

fn inspect_selection_source(
    stage: &openusd::usd::Stage,
    path: &openusd::sdf::Path,
) -> Option<SelectionSourceInspection> {
    let context = RouteCtx::at(stage, path, None);
    let kind = context.type_name.as_deref()?;
    if !matches!(
        kind,
        "Mesh" | "Cube" | "Sphere" | "Cylinder" | "Capsule" | "Cone" | "Plane"
    ) {
        return None;
    }
    let mesh = kind == "Mesh";
    let prim = stage.prim(path.clone()).ok()?;
    // Native instance proxies are composed scene occurrences, not the
    // prototype namespace. Require a positive prototype association before
    // reading proxy attributes, but evaluate the proxy ancestry for its pose.
    if prim.is_instance_proxy().ok()? {
        let prototype = prim.prim_in_prototype().ok()??;
        if !prototype.is_loaded().ok()? || prototype.type_name().ok()?.as_deref() != Some(kind) {
            return None;
        }
    }
    let has_weights = prim
        .attribute("primvars:skel:jointWeights")
        .has_authored_value()
        .ok()?;
    let has_indices = prim
        .attribute("primvars:skel:jointIndices")
        .has_authored_value()
        .ok()?;
    let has_shapes = prim
        .attribute("skel:blendShapes")
        .has_authored_value()
        .ok()?;
    if has_weights != has_indices || (!mesh && (has_weights || has_shapes)) {
        return None;
    }
    let deformed = has_weights || has_shapes;
    let mut animated = deformed;
    let mut ancestry = Vec::new();
    let mut current = Some(path.clone());
    while let Some(ancestor_path) = current {
        if ancestor_path.as_str() == "/" {
            break;
        }
        if ancestry.len() >= 1024 {
            return None;
        }
        let ancestor = stage.prim(ancestor_path.clone()).ok()?;
        if !ancestor.is_loaded().ok()?
            || !matches!(ancestor.authored_api_schemas(), Ok(schemas) if schemas.iter().all(|schema| {
                schema.as_str() == "MaterialBindingAPI" || (mesh && schema.as_str() == "SkelBindingAPI")
            }))
            || !matches!(ancestor.authored_attributes_in_namespace("bevy"), Ok(attrs) if attrs.is_empty())
        {
            return None;
        }
        // An inherited binding that is not explicitly represented by this
        // mesh's own deformation attributes cannot establish static geometry.
        if ancestor_path != path.clone() {
            for name in [
                "primvars:skel:jointWeights",
                "primvars:skel:jointIndices",
                "skel:blendShapes",
            ] {
                if ancestor.attribute(name).has_authored_value().ok()? {
                    return None;
                }
            }
        }
        if !deformed
            && ancestor
                .authored_api_schemas()
                .ok()?
                .iter()
                .any(|schema| schema.as_str() == "SkelBindingAPI")
        {
            return None;
        }
        // Do not infer visibility, material, topology, or custom animation
        // from the rest pose. Only authored xform samples use this path.
        for attr in ancestor.attributes().ok()? {
            if attr.num_time_samples().ok()? == 0 {
                continue;
            }
            let attr_path = attr.path();
            let property = attr_path.as_str().rsplit_once('.')?.1;
            if !property.starts_with("xformOp:") {
                return None;
            }
            animated = true;
        }
        current = ancestor_path.parent();
        ancestry.push(ancestor_path);
    }
    Some(SelectionSourceInspection {
        ancestry,
        mesh,
        animated,
        deformed,
    })
}

pub struct CanonicalStaticMeshInput {
    revision: CanonicalSourceRevision,
    world_from_local: Mat4,
    geometry: CanonicalStaticGeometry,
    local_bounds: (Vec3, Vec3),
    work: usize,
    evaluation_time: Option<u64>,
}

impl CanonicalStaticMeshInput {
    /// Classify without decoding points or sampling a pose. Animated sources
    /// have no static exclusion envelope and enter the dynamic candidate ledger.
    pub fn requires_evaluation(
        live: &LiveStage,
        revision: CanonicalSourceRevision,
        path: &str,
    ) -> Option<bool> {
        if CanonicalSourceRevision::capture(live) != Some(revision) {
            return None;
        }
        let path = openusd::sdf::path(path).ok()?;
        let inspection = inspect_selection_source(&live.stage, &path)?;
        (CanonicalSourceRevision::capture(live) == Some(revision)).then_some(inspection.animated)
    }

    pub fn capture(
        live: &LiveStage,
        revision: CanonicalSourceRevision,
        path: &str,
        max_work: usize,
    ) -> Option<Self> {
        Self::capture_at(live, revision, path, None, max_work)
    }

    pub fn capture_at(
        live: &LiveStage,
        revision: CanonicalSourceRevision,
        path: &str,
        time: Option<f64>,
        max_work: usize,
    ) -> Option<Self> {
        if CanonicalSourceRevision::capture(live) != Some(revision)
            || max_work == 0
            || time.is_some_and(|time| !time.is_finite())
        {
            return None;
        }
        let path = openusd::sdf::path(path).ok()?;
        let stage = &live.stage;
        let context = RouteCtx::at(stage, &path, None);
        let inspection = inspect_selection_source(stage, &path)?;
        let evaluated_time = if inspection.animated {
            Some(time?)
        } else {
            None
        };
        let basis = Mat4::from_quat(live.stage_orientation());
        let mut world_from_local = basis;
        let mut remaining = max_work.checked_sub(inspection.ancestry.len().checked_mul(16)?)?;
        for path in inspection.ancestry.iter().rev() {
            let evaluation =
                crate::read::xform::read_local_xform_at(stage, path, evaluated_time).ok()?;
            if let Some(evaluation) = evaluation {
                if evaluation.resets_xform_stack {
                    world_from_local = basis;
                }
                world_from_local *= evaluation.matrix;
                if !world_from_local.is_finite() {
                    return None;
                }
            }
        }
        let (geometry, local_bounds) = if inspection.mesh {
            let read = read_mesh(stage, &path).ok()??;
            let work = selection_mesh_work(&read, remaining)?;
            remaining = remaining.checked_sub(work)?;
            if inspection.deformed {
                // GPU routes preserve rest triangulation while the CPU route
                // re-tessellates deformed positions. Reserve a second build
                // and comparison for nontriangles; prepare_at verifies that
                // the two surfaces have the same source-index triangles.
                if read.face_vertex_counts.iter().any(|&n| n != 3) {
                    remaining = remaining.checked_sub(work.checked_mul(2)?)?;
                }
                let points = crate::read::skel::selection_deformed_points(
                    stage,
                    &path,
                    &read.points,
                    evaluated_time?,
                    &mut remaining,
                )?;
                if points.len() != read.points.len() {
                    return None;
                }
                remaining =
                    remaining.checked_sub(read.points.len().max(read.face_vertex_indices.len()))?;
                let bounds = finite_point_bounds(&points)?;
                (CanonicalStaticGeometry::Deformed { read, points }, bounds)
            } else {
                let bounds = finite_point_bounds(&read.points)?;
                (CanonicalStaticGeometry::Mesh(read), bounds)
            }
        } else {
            let mesh = crate::route::shapes::qualified_selection_shape_mesh(&context)?;
            let points = mesh
                .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
                .ok()??
                .as_float3()?;
            let index_count = mesh.indices().map_or(points.len(), |indices| indices.len());
            remaining = remaining.checked_sub(points.len().checked_add(index_count)?)?;
            let bounds = finite_point_bounds(points)?;
            (CanonicalStaticGeometry::Shape(mesh), bounds)
        };
        (CanonicalSourceRevision::capture(live) == Some(revision)).then_some(Self {
            revision,
            world_from_local,
            geometry,
            local_bounds,
            work: max_work - remaining,
            evaluation_time: evaluated_time.map(f64::to_bits),
        })
    }

    pub fn world_from_local(&self) -> Mat4 {
        self.world_from_local
    }
    pub fn source_work(&self) -> usize {
        self.work
    }
    pub fn local_bounds(&self) -> (Vec3, Vec3) {
        self.local_bounds
    }

    pub fn prepare(self, live: &LiveStage) -> Option<Mesh> {
        self.prepare_at(live, None)
    }

    pub fn prepare_at(self, live: &LiveStage, time: Option<f64>) -> Option<Mesh> {
        if CanonicalSourceRevision::capture(live) != Some(self.revision)
            || self
                .evaluation_time
                .is_some_and(|bits| Some(bits) != time.map(f64::to_bits))
        {
            return None;
        }
        let mesh = match self.geometry {
            CanonicalStaticGeometry::Mesh(read) => crate::mesh::mesh_from_usd(&read),
            CanonicalStaticGeometry::Deformed { read, points } => {
                let output = crate::mesh::output_point_indices(&read)
                    .into_iter()
                    .map(|index| points.get(index).copied())
                    .collect::<Option<Vec<_>>>()?;
                let mut mesh = crate::mesh::mesh_from_usd(&read);
                if read.face_vertex_counts.iter().any(|&n| n != 3) {
                    // The CPU compatibility route drops authored normals and
                    // may choose different corner expansion or diagonals.
                    // Compare in source point space, not expanded buffer IDs.
                    let rest_triangles = source_triangles(&mesh, &read)?;
                    let mut evaluated = read.clone();
                    evaluated.points = points;
                    evaluated.normals = None;
                    let cpu_mesh = crate::mesh::mesh_from_usd(&evaluated);
                    if rest_triangles != source_triangles(&cpu_mesh, &evaluated)? {
                        return None;
                    }
                }
                let positions = mesh
                    .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
                    .ok()??
                    .as_float3()?;
                if positions.len() != output.len() {
                    return None;
                }
                mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, output);
                mesh
            }
            CanonicalStaticGeometry::Shape(mesh) => mesh,
        };
        (CanonicalSourceRevision::capture(live) == Some(self.revision)).then_some(mesh)
    }
}

/// Exact connectivity comparison across the renderer's native and CPU
/// deformation tessellators. Triangle order is immaterial for through
/// selection; winding is retained by cyclic normalisation (no reflection).
fn source_triangles(mesh: &Mesh, read: &ReadMesh) -> Option<Vec<[usize; 3]>> {
    let output = crate::mesh::output_point_indices(read);
    let positions = mesh
        .try_attribute_option(Mesh::ATTRIBUTE_POSITION)
        .ok()??
        .as_float3()?;
    if positions.len() != output.len() {
        return None;
    }
    let indices = mesh.indices()?;
    if indices.len() == 0 || indices.len() % 3 != 0 {
        return None;
    }
    let mut triangles = Vec::with_capacity(indices.len() / 3);
    let mut indices = indices.iter();
    while let Some(a) = indices.next() {
        let b = indices.next()?;
        let c = indices.next()?;
        let t = [*output.get(a)?, *output.get(b)?, *output.get(c)?];
        let cyclic = [t, [t[1], t[2], t[0]], [t[2], t[0], t[1]]];
        triangles.push(*cyclic.iter().min()?);
    }
    triangles.sort_unstable();
    Some(triangles)
}

fn finite_point_bounds(points: &[[f32; 3]]) -> Option<(Vec3, Vec3)> {
    if points.is_empty() {
        return None;
    }
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for &point in points {
        let point = Vec3::from_array(point);
        if !point.is_finite() {
            return None;
        }
        min = min.min(point);
        max = max.max(point);
    }
    Some((min, max))
}

/// Charge polygon triangulation as well as arrays. Ear clipping can test
/// every remaining vertex against every candidate ear at each iteration.
/// Validate authored topology before the permissive renderer builder can
/// clamp malformed point indices or omit faces.
fn selection_mesh_work(read: &ReadMesh, max_work: usize) -> Option<usize> {
    if read.subdivision_scheme.is_subdivision() || read.points.is_empty() {
        return None;
    }
    let mut work = read
        .points
        .len()
        .checked_add(read.face_vertex_indices.len())?;
    work = work.checked_add(read.face_vertex_counts.len())?;
    if work > max_work {
        return None;
    }
    let mut corners = 0usize;
    for &count in &read.face_vertex_counts {
        let count = usize::try_from(count).ok()?;
        if count < 3 {
            return None;
        }
        corners = corners.checked_add(count)?;
        let face_work = if count > 4 {
            count.checked_mul(count)?.checked_mul(count)?
        } else {
            count
        };
        work = work.checked_add(face_work)?;
        if work > max_work {
            return None;
        }
    }
    if corners == 0 || corners != read.face_vertex_indices.len() {
        return None;
    }
    if read
        .face_vertex_indices
        .iter()
        .any(|&index| usize::try_from(index).map_or(true, |index| index >= read.points.len()))
    {
        return None;
    }
    // These are already decoded by the existing USD API; include their
    // allocation/work cost before generating normals, UVs and tangents.
    let primvar_work = |values: usize, indices: usize| values.checked_add(indices);
    for size in [
        read.normals
            .as_ref()
            .map(|p| primvar_work(p.values.len(), p.indices.len())),
        read.uvs
            .as_ref()
            .map(|p| primvar_work(p.values.len(), p.indices.len())),
        read.display_color
            .as_ref()
            .map(|p| primvar_work(p.values.len(), p.indices.len())),
        read.display_opacity
            .as_ref()
            .map(|p| primvar_work(p.values.len(), p.indices.len())),
    ]
    .into_iter()
    .flatten()
    {
        work = work.checked_add(size?)?;
        if work > max_work {
            return None;
        }
    }
    for subset in &read.subsets {
        work = work.checked_add(subset.indices.len())?;
        if work > max_work
            || subset.indices.iter().any(|&face| {
                usize::try_from(face).map_or(true, |face| face >= read.face_vertex_counts.len())
            })
        {
            return None;
        }
    }
    Some(work)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceMeshIdentity {
    pub entity: Entity,
    context: VisualContextId,
    authoring: LiveRevision,
    projection_generation: u64,
    time: Option<u64>,
}

impl SourceMeshIdentity {
    pub fn capture(world: &World, entity: Entity) -> Option<Self> {
        world.get::<DeferredSourceMesh>(entity)?;
        let live = world.get_non_send::<LiveStage>()?;
        let projection = world.get_resource::<ProgressiveProjectionState>()?;
        if projection.session_id() != Some(live.session_id()) || live.has_changes() {
            return None;
        }
        Some(Self {
            entity,
            context: live.visual_context_id(),
            authoring: live.authoring_generation(),
            projection_generation: projection.generation(),
            time: world
                .get_resource::<StageTime>()
                .map(|clock| clock.current.to_bits()),
        })
    }
}

pub struct SourceMeshInput {
    pub identity: SourceMeshIdentity,
    read: ReadMesh,
}

impl SourceMeshInput {
    pub fn capture(world: &World, identity: SourceMeshIdentity) -> Option<Self> {
        if SourceMeshIdentity::capture(world, identity.entity) != Some(identity) {
            return None;
        }
        let live = world.get_non_send::<LiveStage>()?;
        let stage = live.projection_stage();
        let path =
            openusd::sdf::path(&world.get::<crate::UsdPrimRef>(identity.entity)?.path).ok()?;
        let ctx = RouteCtx::at(&stage, &path, identity.time.map(f64::from_bits));
        if !deferred_mesh_supported(&ctx) {
            return None;
        }
        let read = read_mesh(&stage, &path).ok()??;
        if read.subdivision_scheme.is_subdivision() || !read.subsets.is_empty() {
            return None;
        }
        Some(Self { identity, read })
    }

    pub fn estimated_bytes(&self) -> u64 {
        let read = &self.read;
        fn bytes<T>(values: &Vec<T>) -> u64 {
            (values.capacity() as u64).saturating_mul(std::mem::size_of::<T>() as u64)
        }
        fn primvar_bytes<T>(primvar: &Option<crate::read::geom::MeshPrimvar<T>>) -> u64 {
            primvar.as_ref().map_or(0, |value| {
                bytes(&value.values).saturating_add(bytes(&value.indices))
            })
        }
        [
            bytes(&read.points),
            bytes(&read.face_vertex_counts),
            bytes(&read.face_vertex_indices),
            primvar_bytes(&read.normals),
            primvar_bytes(&read.uvs),
            primvar_bytes(&read.display_color),
            primvar_bytes(&read.display_opacity),
            128u64.saturating_mul(read.points.len().max(read.face_vertex_indices.len()) as u64),
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }

    pub fn prepare(self) -> Mesh {
        crate::mesh::mesh_from_usd(&self.read)
    }
}

/// Publish to the canonical logical prim. An absent prepared mesh uses the stock route.
pub fn publish_source_mesh(world: &mut World, identity: SourceMeshIdentity, mesh: Option<Mesh>) {
    if SourceMeshIdentity::capture(world, identity.entity) != Some(identity) {
        return;
    }
    let entity = identity.entity;
    let stage = world
        .get_non_send::<LiveStage>()
        .expect("current stage")
        .projection_stage();
    let Some(path) = world
        .get::<crate::UsdPrimRef>(entity)
        .and_then(|prim| openusd::sdf::path(&prim.path).ok())
    else {
        return;
    };
    world.entity_mut(entity).remove::<DeferredSourceMesh>();
    let ctx = RouteCtx::at(&stage, &path, identity.time.map(f64::from_bits));
    if let Some(mesh) = mesh {
        let handle = intern_mesh(world, mesh);
        let fallback = crate::route::material::needs_placeholder_material(world, entity)
            .then(|| crate::route::fallback_material(world));
        let mut projected = world.entity_mut(entity);
        projected.insert(Mesh3d(handle.clone()));
        if let Some(fallback) = fallback {
            projected.insert(MeshMaterial3d(fallback));
        }
        crate::route::track_mesh_projection(world, entity, &handle);
    } else {
        MeshRoute.attach(&ctx, world, entity);
    }
    MaterialRoute.project(&ctx, world, entity);
}

#[cfg(test)]
#[path = "../../tests/unit/live/canonical_selection_source_tests.rs"]
mod selection_source_tests;
