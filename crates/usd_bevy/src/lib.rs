//! `usd_bevy` — OpenUSD → Bevy as a **live editor**.
//!
//! The composed USD stage is the source of truth: [`live`] projects it into
//! Bevy entities and keeps them in sync off openusd's `StageSink`, [`authoring`]
//! applies edits + persistence, and [`read`] decodes the stage. Entities carry
//! [`UsdPrimRef`] linking them back to their prim path.

// Let the `usd!` macro's generated `::usd_bevy::…` paths resolve inside this
// crate's own tests/examples too.
extern crate self as usd_bevy;

pub mod authoring;
pub mod extended_skin;
pub mod live;
pub mod mesh;
pub mod prim_ref;
pub mod read;
pub mod route;
pub mod snippet;
pub mod sync;

pub use authoring::*;
pub use extended_skin::{
    ExtendedSkinExtension, ExtendedSkinMaterial, ExtendedSkinMesh, ExtendedSkinPlugin,
};
pub use live::{
    AnimatedPrims, AuthoredSuppressionGuard, BINARY_BACKING_RECIPE_ID, BinaryBackingAdmission,
    CpuDeformBinding, DEFAULT_MAX_BINARY_LAYER_BYTES, LAYER_MIRROR_CONTEXT_ID, LiveRevision,
    LiveStage, LiveStagePlugin, LiveStageSet, NativeInstanceDependencyIndex, PathId, PathStore,
    PendingStageChanges, PerformanceCounters, PersistedChangeSnapshot, PrimEntities,
    ProgressiveProjectionState, ProjectOpenReadiness, ProjectOpenReadinessState, ProjectionBudget,
    ProjectionPlan, ProjectionPlanBuilder, ProjectionPlanEntry, ProjectionReadiness,
    ProjectionStats, QualifiedBinaryBacking, QualifiedBinaryLayer, RegistryBinaryAdmission,
    StageChange, StageChangeBatch, TargetedRenderPayload, TransformHistory, VisualContextId,
    apply_change_batch, apply_changes, author_transform, collect_stage_subtree_paths,
    current_transform, extract_render_payloads_for_paths, is_descendant_or_self, layer_mirror_key,
    minimize_resync_roots, normalize_prim_path, prim_of, project_paths, project_stage, property_of,
    stage_root_transform, validate_prim_path,
};
pub use prim_ref::{
    SemanticEntityIndex, USDHUB_HIERARCHY_ROLE_METADATA, USDHUB_TRANSPARENT_SOURCE_ROLE,
    UsdEntityKey, UsdHierarchyTarget, UsdPrimRef, UsdTransparentHierarchyNode,
};
pub use route::audio::UsdSpatialAudio;
pub use route::camera::{Projection, UsdCamera};
pub use route::coverage::UsdProcedural;
pub use route::curves::CurvesRoute;
pub use route::geom::{UsdDisplayName, UsdKind, UsdLocalExtent, UsdMeshSubsetPart, UsdPurpose};
pub use route::instancer::{
    PointInstancerSelection, PointInstancerStats, UsdInstanceId, UsdPointOccurrence,
};
pub use route::instancer_dependency::PointInstancerDependencyIndex;
pub use route::physics::{
    UsdCollider, UsdDrives, UsdJoint, UsdLimits, UsdMass, UsdPhysicsJoint, UsdRigidBody,
};
pub use route::profile::{
    GeometryInterpolation, GeometryProfile, GeometryProfileRecord, GeometryProfileTotals,
    GeometrySubdivisionClass, GeometryTopologyClass,
};
pub use route::skel::{SkinRoute, UsdBlendShapeBinding, UsdSkelAnimDriver};
pub use route::{DisplayPurposes, PrimRoute, RouteCtx, SchemaRegistry, StageTime};
pub use route::{FallbackMaterialColor, set_fallback_material_color};
pub use route::{MeshProjectionConsumers, ProjectionSeed, RenderProjectionDirtySet};
pub use snippet::UsdSnippet;
/// The inline-USD macro (see [`snippet::UsdSnippet`]).
pub use usd_macro::usd;

use bevy::app::{App, Plugin, Update};
use bevy::camera::visibility::VisibilitySystems;
use bevy::ecs::schedule::IntoScheduleConfigs;

/// Registers the [`UsdPrimRef`] reflect type and installs the built-in
/// [`SchemaRegistry`] (transform / visibility / mesh / reflect routes). Pair
/// with [`live::LiveStagePlugin`] (which runs the project + reproject loop).
///
/// Apps that want their own components authorable from USD add routes after
/// this plugin: `app.world_mut().resource_mut::<SchemaRegistry>().register(..)`
/// — or, for the reflect route, just `app.register_type::<MyComponent>()`.
#[derive(Default)]
pub struct UsdPlugin;

impl Plugin for UsdPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<UsdPrimRef>();
        app.init_resource::<SemanticEntityIndex>();
        if !app.world().contains_resource::<SchemaRegistry>() {
            app.insert_resource(SchemaRegistry::builtin());
        }
        // Intern projected meshes so identical prims share one GPU asset (6d).
        app.init_resource::<route::cache::ProjectionCache>();
        // Application-owned persistent assets may seed the normal projection
        // routes; the renderer only sees path-keyed Bevy handles.
        app.init_resource::<route::ProjectionSeed>();
        app.init_resource::<crate::live::PathStore>();
        app.init_resource::<route::instancer::PointInstancerStats>();
        app.init_resource::<route::instancer::PointInstancerSelection>();
        app.init_resource::<route::instancer_dependency::PointInstancerDependencyIndex>();
        // Opt-in mesh/vertex pipeline profiler; disabled on the normal hot path.
        app.init_resource::<route::profile::GeometryProfile>();
        app.init_resource::<route::RenderProjectionDirtySet>();
        app.init_resource::<route::MeshProjectionConsumers>();
        // Texture cache for filesystem and USDZ archives.
        app.init_resource::<route::material::UsdTextureCache>();
        // Decoded StandardMaterial cache keyed by composed USD Material path.
        app.init_resource::<route::material::UsdMaterialCache>();
        app.init_resource::<route::material::MaterialConsumerIndex>();
        app.init_resource::<route::material::MaterialRouteDiagnostics>();
        app.init_resource::<route::material::MaterialProjectionProvenance>();
        app.init_resource::<route::FallbackMaterialColor>();
        app.add_systems(Update, route::sync_fallback_material_color);
        app.add_systems(
            bevy::app::PostUpdate,
            route::xform::propagation::propagate_usd_affine_transforms_system
                .after(bevy::transform::TransformSystems::Propagate)
                // Camera frusta and dynamic skinned bounds both read GlobalTransform.
                .before(VisibilitySystems::UpdateFrusta)
                .before(VisibilitySystems::CalculateBounds),
        );
        // Which USD `purpose` classes are displayed (Phase A). Default: show
        // proxy, hide render + guide.
        app.init_resource::<DisplayPurposes>();
    }
}
