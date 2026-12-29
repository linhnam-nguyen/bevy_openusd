//! Schema routing registry (RETHINK §12 / PLAN P1).
//!
//! The single contract that maps a composed USD prim to the components on its
//! projected Bevy entity. Every projection path — initial [`project_stage`],
//! incremental `changed_info` patching, and full `resynced` reconcile (all in
//! [`crate::live`]) — routes through here instead of hardcoding
//! transform/visibility/mesh handling.
//!
//! A [`PrimRoute`] is one prim-schema → component-set mapping. Built-in routes
//! cover the typed schemas ([`xform`], [`geom`] — Xform/Mesh/Visibility); the
//! reflect route ([`reflect`]) makes *any* registered `Reflect` component
//! authorable from USD via `bevy:`-namespaced attributes, with sparse
//! per-field patch semantics (USD's answer to BSN's `TemplatePatch`).
//!
//! USD composition does the opinion merging (LIVERPS in openusd); a route only
//! ever reads the *already-composed* value and writes it onto the entity. The
//! stage is the source of truth; entities are a projection.

pub mod audio;
pub mod cache;
mod cache_key;
pub mod camera;
pub mod coverage;
pub mod curves;
pub mod dome;
mod fallback_material;
pub mod geom;
pub(crate) mod geom_subset;
pub mod gpu_instancing;
pub mod instancer;
pub mod instancer_dependency;
mod instancer_state;
pub mod light;
pub mod material;
pub mod payload;
pub mod physics;
pub mod points;
pub mod profile;
mod projection_dirty;
mod projection_seed;
pub mod reflect;
pub mod shapes;
pub mod skel;
pub mod volume;
pub mod xform;

pub use projection_dirty::{MeshProjectionConsumers, RenderProjectionDirtySet};
pub use projection_seed::ProjectionSeed;

use std::sync::Arc;

use bevy::ecs::resource::Resource;
use bevy::ecs::world::World;
use bevy::mesh::Mesh;
use bevy::prelude::{Entity, Handle};
use openusd::sdf::Path;
use openusd::usd::Stage;

pub use fallback_material::{FallbackMaterialColor, set_fallback_material_color};
pub(crate) use fallback_material::{
    fallback_material, fallback_material_for_geometry, sync_fallback_material_color,
};

/// The current time to resolve animated attributes at. A plain `Resource`;
/// `current` is a USD time code. Set it (scrub / play) and the reprojection
/// loop resamples animated prims at that time. Absent ⇒ default (static) time.
#[derive(bevy::ecs::resource::Resource, Debug, Clone, Copy, Default)]
pub struct StageTime {
    /// The current USD time code.
    pub current: f64,
    stage_identity: Option<(u64, u64)>,
}

impl StageTime {
    pub(crate) fn stage_identity(&self) -> Option<(u64, u64)> {
        self.stage_identity
    }

    /// Reset the route clock before projecting a new authoritative Stage.
    pub(crate) fn reset_for_stage(&mut self, stage_identity: (u64, u64), start: f64) {
        self.stage_identity = Some(stage_identity);
        self.current = start;
    }

    /// Clear stage-owned time when the Project becomes empty.
    pub fn clear_stage(&mut self) {
        self.stage_identity = None;
        self.current = 0.0;
    }
}

/// Which USD `purpose` classes are displayed (PLAN Phase A). `default` (and any
/// unrecognized token) is always shown; the three optional classes are toggles.
///
/// The interactive default matches USD's convention: show `proxy` (the
/// lightweight stand-in) and hide `render` (the final-quality twin) so that an
/// asset authoring both doesn't draw duplicated geometry, and hide `guide`
/// (viewport annotations). Flip these to switch a viewport to render-quality or
/// to reveal guides. Changing the resource reprojects visibility.
#[derive(bevy::ecs::resource::Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayPurposes {
    /// Show `purpose = "render"` prims (final-quality twins). Off interactively.
    pub render: bool,
    /// Show `purpose = "proxy"` prims (lightweight stand-ins). On by default.
    pub proxy: bool,
    /// Show `purpose = "guide"` prims (annotations). Off by default.
    pub guide: bool,
}

impl Default for DisplayPurposes {
    fn default() -> Self {
        Self {
            render: false,
            proxy: true,
            guide: false,
        }
    }
}

impl DisplayPurposes {
    /// Whether a prim with the given effective `purpose` should be displayed.
    pub fn shows(&self, purpose: &str) -> bool {
        match purpose {
            "render" => self.render,
            "proxy" => self.proxy,
            "guide" => self.guide,
            // `default` and any unrecognized token are always shown.
            _ => true,
        }
    }
}

/// What a [`PrimRoute`] needs to read the stage for one prim. Built once per
/// prim per projection/patch and shared across every route, so the composed
/// `typeName` is read a single time.
pub struct RouteCtx<'a> {
    /// The live stage (source of truth).
    pub stage: &'a Stage,
    /// The composed absolute prim path.
    pub path: &'a Path,
    /// The prim's composed `typeName` (`"Mesh"`, `"Xform"`, …), if any.
    pub type_name: Option<String>,
    /// The time code to resolve animated attributes at (`None` = default time).
    pub time: Option<f64>,
}

impl<'a> RouteCtx<'a> {
    /// Build a context for `path` at the default (static) time.
    pub fn new(stage: &'a Stage, path: &'a Path) -> Self {
        Self::at(stage, path, None)
    }

    /// Build a context for `path`, resolving animated attributes at `time`.
    pub fn at(stage: &'a Stage, path: &'a Path, time: Option<f64>) -> Self {
        let type_name = stage
            .prim(path.clone())
            .ok()
            .and_then(|prim| prim.type_name().ok().flatten())
            .map(|t| t.as_str().to_string());
        Self {
            stage,
            path,
            type_name,
            time,
        }
    }

    /// The prim path as a string.
    pub fn prim_str(&self) -> &str {
        self.path.as_str()
    }

    /// Whether the prim is or inherits from the given registered USD schema
    /// (`Prim::is_a`), falling back to an exact `type_name` match when the
    /// stage has no schema registry entry for `schema`.
    pub fn is_a(&self, schema: &str) -> bool {
        if self.type_name.as_deref() == Some(schema) {
            return true;
        }
        self.stage
            .prim(self.path.clone())
            .ok()
            .and_then(|prim| prim.is_a(schema).ok())
            .unwrap_or(false)
    }

    /// Whether the prim has the named applied API schema (`Prim::has_api_schema`),
    /// either built-in through its `PrimDefinition` or authored in `apiSchemas`.
    pub fn has_api_schema(&self, schema: &str) -> bool {
        self.stage
            .prim(self.path.clone())
            .ok()
            .and_then(|prim| prim.has_api_schema(schema).ok())
            .unwrap_or(false)
    }

    /// The prim's resolved schema [`openusd::usd::PrimDefinition`].
    pub fn prim_definition(&self) -> Option<std::sync::Arc<openusd::usd::PrimDefinition>> {
        self.stage
            .prim(self.path.clone())
            .ok()
            .and_then(|prim| prim.prim_definition().ok())
    }
}

/// One prim-schema → component mapping. Object-safe so routes can be boxed and
/// stored heterogeneously in the [`SchemaRegistry`].
///
/// Application has two tiers:
/// * [`project`](PrimRoute::project) — full application, run on the initial
///   projection and whenever the prim is `resynced` (composition restructured).
/// * [`patch`](PrimRoute::patch) — sparse in-place update, run on
///   `changed_info` with the set of property names that changed. Defaults to
///   [`project`](PrimRoute::project) for routes that can't refine.
pub trait PrimRoute: Send + Sync + 'static {
    /// Optional stable key used by narrow route diagnostics.
    fn telemetry_key(&self) -> Option<&'static str> {
        None
    }

    /// Does this route apply to the prim? Cheap check off [`RouteCtx`]
    /// (`typeName`, applied API schema, or attribute-namespace presence).
    fn matches(&self, ctx: &RouteCtx) -> bool;

    /// Full application onto `entity` (fresh or being reconciled). Should be
    /// idempotent: inserting-or-overwriting the components it owns.
    fn project(&self, ctx: &RouteCtx, world: &mut World, entity: Entity);

    /// Sparse application given the property names that changed on this prim.
    /// Routes should ignore changes to properties they don't own. The default
    /// re-runs [`project`](PrimRoute::project).
    fn patch(&self, ctx: &RouteCtx, world: &mut World, entity: Entity, _changed: &[&str]) {
        self.project(ctx, world, entity);
    }
}

/// The ordered set of [`PrimRoute`]s. A plain `Resource` (routes are
/// `Send + Sync` behind `Arc`; the `!Send` stage never lives here). Route
/// order is registration order and is significant — later routes may read
/// components earlier routes inserted (e.g. a material route after the mesh
/// route).
///
/// `Clone` is cheap (an `Arc` bump per route), which lets the exclusive
/// projection systems pull a snapshot out of the world and then take `&mut
/// World` freely.
#[derive(Resource, Clone, Default)]
pub struct SchemaRegistry {
    routes: Vec<Arc<dyn PrimRoute>>,
    builtins_only: bool,
}

impl SchemaRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry with all built-in typed + reflect routes registered, in
    /// the canonical order (transform, visibility, mesh, reflect).
    pub fn builtin() -> Self {
        let mut r = Self::new();
        r.register(xform::XformRoute);
        r.register(geom::VisibilityRoute);
        r.register(geom::MeshRoute);
        // Primitive shapes (Cube/Sphere/…) → Bevy primitive meshes.
        r.register(shapes::ShapesRoute);
        // Points → PointList mesh, BasisCurves → LineList mesh.
        r.register(points::PointsRoute);
        r.register(curves::CurvesRoute);
        // Material after mesh/shapes: it replaces the placeholder material.
        r.register(material::MaterialRoute);
        // Native UsdSkel projection is installed by the live animation
        // binding pass; the CPU SkinRoute remains opt-in for compatibility.
        r.register(light::LightRoute);
        r.register(dome::DomeLightRoute);
        r.register(camera::CameraRoute);
        r.register(instancer::PointInstancerRoute);
        // Physics schemas → marker components for an app's physics backend.
        r.register(physics::PhysicsRoute);
        // Media/volume schemas → data markers for an app's audio/volume backend.
        r.register(audio::SpatialAudioRoute);
        r.register(audio::VolumeRoute);
        // Render/procedural/UI schemas → data markers (config, evaluator, notes).
        r.register(coverage::RenderSettingsRoute);
        r.register(coverage::ProceduralRoute);
        r.register(coverage::BackdropRoute);
        // Unloaded payloads → placeholder marker.
        r.register(payload::PayloadRoute);
        r.register(reflect::ReflectRoute);
        r.builtins_only = true;
        r
    }

    /// Append a route. This is the analog of "make a component available in
    /// `bsn!`": apps register routes for their own schemas/components.
    pub fn register<R: PrimRoute>(&mut self, route: R) {
        self.builtins_only = false;
        self.routes.push(Arc::new(route));
    }

    /// Whether source-only readers can use the built-in route census. This is
    /// not a guarantee about arbitrary reflect-authored components.
    pub fn has_only_builtin_routes(&self) -> bool {
        self.builtins_only
    }

    /// Number of registered routes.
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Whether the registry has no routes.
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Run every matching route's [`project`](PrimRoute::project) on `entity`,
    /// resolving animated attributes at the world's [`StageTime`] (if any).
    pub fn project_prim(&self, stage: &Stage, path: &Path, world: &mut World, entity: Entity) {
        geom::prepare_hierarchy_metadata(stage, world);
        let ctx = RouteCtx::at(stage, path, time_of(world));
        for route in &self.routes {
            if route.telemetry_key() == Some("material") {
                material::record_match(world);
            }
            if route.matches(&ctx) {
                if route.telemetry_key() == Some("material") {
                    material::record_project(world);
                }
                route.project(&ctx, world, entity);
            }
        }
    }

    /// Run every matching route's [`patch`](PrimRoute::patch) on `entity`,
    /// passing the property names that changed on this prim.
    pub fn patch_prim(
        &self,
        stage: &Stage,
        path: &Path,
        world: &mut World,
        entity: Entity,
        changed: &[&str],
    ) {
        geom::prepare_hierarchy_metadata(stage, world);
        let ctx = RouteCtx::at(stage, path, time_of(world));
        for route in &self.routes {
            if route.telemetry_key() == Some("material") {
                material::record_match(world);
            }
            if route.matches(&ctx) {
                if route.telemetry_key() == Some("material") {
                    material::record_patch(world);
                }
                route.patch(&ctx, world, entity, changed);
            }
        }
    }
}

/// The current [`StageTime`] in `world`, if the resource is present.
fn time_of(world: &World) -> Option<f64> {
    world.get_resource::<StageTime>().map(|t| t.current)
}

/// Record a render-entity change at the USD projection boundary.
pub(crate) fn mark_render_projection_dirty(world: &mut World, entity: Entity) {
    if let Some(mut dirty) = world.get_resource_mut::<projection_dirty::RenderProjectionDirtySet>()
    {
        dirty.mark(entity);
    }
}

/// Track a projected mesh handle and dirty the entity when its handle changes.
pub(crate) fn track_mesh_projection(world: &mut World, entity: Entity, mesh: &Handle<Mesh>) {
    let changed = world
        .get_resource_mut::<projection_dirty::MeshProjectionConsumers>()
        .is_none_or(|mut consumers| consumers.track(entity, mesh.id()));
    if changed {
        mark_render_projection_dirty(world, entity);
    }
}

/// Remove an entity (and any generated subset parts) from the projection dirty
/// state and mesh consumer index.
pub(crate) fn remove_mesh_projection_consumer(world: &mut World, entity: Entity) {
    let subset_children = geom_subset::subset_part_children(world, entity);
    if let Some(mut dirty) = world.get_resource_mut::<projection_dirty::RenderProjectionDirtySet>()
    {
        dirty.remove(entity);
        for child in &subset_children {
            dirty.remove(*child);
        }
    }
    if let Some(mut consumers) =
        world.get_resource_mut::<projection_dirty::MeshProjectionConsumers>()
    {
        consumers.remove(entity);
        for child in &subset_children {
            consumers.remove(*child);
        }
    }
}
