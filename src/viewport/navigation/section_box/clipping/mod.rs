//! Renderer-only six-plane clipping through a compositional Extended StandardMaterial.

use crate::viewport::presentation::ProductMaterialOverride;
use crate::viewport::presentation::material::SurfaceVariants;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use usd_bevy::route::material::ProjectedSourceMaterial;

use bevy::asset::{AssetEvent, Handle, load_internal_asset, uuid_handle};
use bevy::ecs::system::SystemParam;
use bevy::mesh::MeshVertexBufferLayoutRef;
use bevy::pbr::{
    ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline,
    MeshMaterial3d, MeshPipelineKey, StandardMaterial,
};
use bevy::prelude::*;
use bevy::render::render_resource::{
    AsBindGroup, RenderPipelineDescriptor, ShaderType, SpecializedMeshPipelineError,
};
use bevy::shader::{Shader, ShaderRef};
use viewport_protocol::{ColorRgb8, RenderMode, SceneAnchor};

use super::super::selection::{
    HoverColorMaterial, SelectedRenderableProjection, SelectionBaseMaterial,
    SelectionBoundaryFallback, SelectionColorMaterial, SelectionColorOverride,
};
use crate::viewport::rendering::scene::visualization::{
    OriginalRenderMaterial, UniformRenderMaterial,
};

mod candidates;
pub(crate) mod caps;
mod geometry_commit;
mod inspection;
mod material_fence;
mod mesh_bounds;
mod ownership;
mod support;
mod transition;
mod work;

pub(crate) use inspection::InspectionTransparency;
pub(crate) use ownership::register_surface_observers;
use ownership::{RetainedAuthored, SurfaceDependencies};
pub(crate) use support::inspection_material_supported;
use work::{PendingSurfaceWork, SurfaceRefresh};

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/section_box/surface_variant_tests.rs"]
mod surface_variant_tests;

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/section_box/clipping_tests.rs"]
mod tests;

mod sync;

pub(crate) use sync::sync_section_box_clipping;

pub(crate) const SECTION_CLIP_SHADER_HANDLE: Handle<Shader> =
    uuid_handle!("d4f7b9a1-4c2e-4f8a-9b12-5d8e3a1c7f01");
pub(crate) const SECTION_CLIP_PREPASS_SHADER_HANDLE: Handle<Shader> =
    uuid_handle!("d4f7b9a1-4c2e-4f8a-9b12-5d8e3a1c7f02");

pub(crate) fn register_embedded_shaders(app: &mut App) {
    if !app.world().contains_resource::<Assets<Shader>>() {
        app.init_asset::<Shader>();
    }
    load_internal_asset!(
        app,
        SECTION_CLIP_SHADER_HANDLE,
        "../../../../../assets/shaders/section_box_clipping.wesl",
        Shader::from_wesl
    );
    load_internal_asset!(
        app,
        SECTION_CLIP_PREPASS_SHADER_HANDLE,
        "../../../../../assets/shaders/section_box_clipping_prepass.wesl",
        Shader::from_wesl
    );
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect, ShaderType)]
struct SectionClipUniform {
    world_to_box: Mat4,
    enabled: u32,
    _padding: Vec3,
    world_to_crop: Mat4,
    crop_enabled: u32,
    _crop_padding: Vec3,
}

#[derive(Clone, Copy, Debug, PartialEq, Reflect, ShaderType)]
struct SurfacePresentationUniform {
    tint: Vec4,
    opacity: f32,
    inspection: u32,
    tint_enabled: u32,
    _padding: u32,
}

impl Default for SurfacePresentationUniform {
    fn default() -> Self {
        Self {
            tint: Vec4::ONE,
            opacity: 1.0,
            inspection: 0,
            tint_enabled: 0,
            _padding: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SectionClipMaterialKey {
    inspection: bool,
}

#[derive(Asset, AsBindGroup, Reflect, Debug, Clone, Default)]
#[bind_group_data(SectionClipMaterialKey)]
pub(crate) struct SectionClipExtension {
    #[uniform(100)]
    clip: SectionClipUniform,
    #[uniform(101)]
    surface: SurfacePresentationUniform,
    base_alpha_is_opaque: bool,
}

impl From<&SectionClipExtension> for SectionClipMaterialKey {
    fn from(extension: &SectionClipExtension) -> Self {
        Self {
            inspection: extension.surface.inspection != 0,
        }
    }
}

impl SectionClipExtension {
    pub(crate) fn keeps_world_point(&self, point: Vec3) -> bool {
        let inside = |matrix: Mat4| {
            let local = matrix.transform_point3(point);
            local.cmpge(Vec3::splat(-0.5)).all() && local.cmple(Vec3::splat(0.5)).all()
        };
        (self.clip.enabled == 0 || inside(self.clip.world_to_box))
            && (self.clip.crop_enabled == 0 || inside(self.clip.world_to_crop))
    }
}

pub(crate) type SectionClipMaterial = ExtendedMaterial<StandardMaterial, SectionClipExtension>;

impl MaterialExtension for SectionClipExtension {
    fn fragment_shader() -> ShaderRef {
        SECTION_CLIP_SHADER_HANDLE.into()
    }

    fn prepass_fragment_shader() -> ShaderRef {
        SECTION_CLIP_PREPASS_SHADER_HANDLE.into()
    }

    fn deferred_fragment_shader() -> ShaderRef {
        SECTION_CLIP_SHADER_HANDLE.into()
    }

    fn alpha_mode_override(&self) -> Option<AlphaMode> {
        if self.surface.inspection != 0 {
            Some(AlphaMode::Blend)
        } else if self.base_alpha_is_opaque
            && (self.clip.enabled != 0 || self.clip.crop_enabled != 0)
        {
            // Opaque clipped surfaces need MAY_DISCARD so depth-only shadow
            // passes execute section_box_clipping_prepass.wesl instead of
            // casting phantom shadows from clipped-away geometry.
            Some(AlphaMode::Mask(0.0))
        } else {
            None
        }
    }

    fn specialize(
        _pipeline: &MaterialExtensionPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        _layout: &MeshVertexBufferLayoutRef,
        key: MaterialExtensionKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        let blend = key.mesh_key & MeshPipelineKey::BLEND_RESERVED_BITS;
        if key.bind_group_data.inspection && blend == MeshPipelineKey::BLEND_ALPHA {
            // Camera-only double-sided inspection. The base cull policy
            // remains intact for the depth-only shadow specialization.
            descriptor.primitive.cull_mode = None;
            if let Some(fragment) = descriptor.fragment.as_mut() {
                if !fragment.shader_defs.contains(&"MAY_DISCARD".into()) {
                    fragment.shader_defs.push("MAY_DISCARD".into());
                }
            }
        }
        Ok(())
    }
}

/// Neutral marker allowing presentation overlays to participate in viewport
/// crop-box clipping without reverse imports from generic viewport modules into
/// product modules.
#[derive(Component, Clone, Copy, Debug, Default)]
pub(crate) struct OverlayClipCandidate;

/// The ordinary material route retained below the composed presentation wrapper.
/// It owns restoration when temporary clipping or inspection ends.
#[derive(Component, Debug, Clone)]
pub(crate) struct SectionClipUnderlyingMaterial(pub(crate) Handle<StandardMaterial>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SurfaceVariantKey {
    authored: AssetId<StandardMaterial>,
    route: AssetId<StandardMaterial>,
    inspection: bool,
    clipped: bool,
    cropped: bool,
    // A missing authoritative asset may use a retained representation. Its
    // identity is deliberately not interchangeable with the live-source key.
    recovery: Option<u64>,
}

#[derive(Resource, Debug, Default)]
pub(crate) struct SectionClipProjectionState {
    active_entities: BTreeSet<Entity>,
    // Only actual clipped membership and plane changes invalidate geometric picking.
    clipped_entities: HashSet<Entity>,
    last_clip_transform: Option<Mat4>,
    last_crop_transform: Option<Mat4>,
    crop_world_to_box: Option<Mat4>,
    section_world_to_box: Option<Mat4>,
    crop_candidates: HashSet<Entity>,
    crop_outside: HashSet<Entity>,
    section_candidates: HashSet<Entity>,
    section_outside: HashSet<Entity>,
    // Candidate classifications are provisional until the exclusive frame fence.
    geometry_checks: HashSet<Entity>,
    geometry_rejected: HashSet<Entity>,
    geometry_pending: HashSet<Entity>,
    geometry_retry: HashSet<Entity>,
    material_boundary: Option<material_fence::MaterialWriteBoundary>,
    bounds_invalidated_during_commit: bool,
    outside_layers: HashMap<Entity, Option<bevy::camera::visibility::RenderLayers>>,
    pub(crate) crop_unsupported_count: u32,
    crop_planes: Option<[Vec4; 6]>,
    section_planes: Option<[Vec4; 6]>,
    last_clip_requested: bool,
    last_effect_enabled: bool,
    last_stage_generation: Option<u64>,
    last_source_stage: Option<(u64, u64)>,
    active_materials: HashMap<Entity, SurfaceVariantKey>,
    // Suppress notifications for this owner's own binding writes. Source and
    // topology observers remain authoritative; commit revalidates the live route.
    committing_surface: Option<Entity>,
    last_queue_totals: (usize, usize),
    active_variant_users: HashMap<SurfaceVariantKey, usize>,
    retired_variants: HashSet<SurfaceVariantKey>,
    retirement_queue: VecDeque<SurfaceVariantKey>,
    dependencies: SurfaceDependencies,
    retained_sources: HashMap<SurfaceVariantKey, RetainedAuthored>,
    next_snapshot: u64,
    route_audit_cursor: Option<Entity>,
    pending: PendingSurfaceWork,
    refresh: SurfaceRefresh,
    membership_refresh: SurfaceRefresh,
    ordinary_variants: SurfaceVariants,
    pick_revision: u64,
    selected_meshes: BTreeSet<Entity>,
    section_meshes: HashSet<Entity>,
    last_selection_targets: Option<Vec<SceneAnchor>>,
    last_section_binding_revision: Option<u64>,
    last_section_contextual: Option<bool>,
    hovered_meshes: HashSet<Entity>,
    hovered_root: Option<Entity>,
    hovered_large: bool,
    hover_revision: u64,
    hover_ancestry: HashMap<Entity, (u64, Entity)>,
    material_cache: HashMap<SurfaceVariantKey, Handle<SectionClipMaterial>>,
    last_targets: Option<Vec<SceneAnchor>>,
    last_hovered_anchor: Option<SceneAnchor>,
    last_hover_enabled: Option<bool>,
    last_state_revision: Option<u64>,
    last_scene_revision: Option<u64>,
    last_resident_binding_revision: Option<u64>,
    last_projection_generation: Option<u64>,
    last_presentation: Option<SectionClipPresentationKey>,
}

impl SectionClipProjectionState {
    fn record_geometric_change(&mut self, membership_changed: bool, transform: Option<Mat4>) {
        if membership_changed || self.last_clip_transform != transform {
            self.pick_revision = self.pick_revision.wrapping_add(1);
        }
        self.last_clip_transform = transform;
    }

    fn take_pending_work(
        &mut self,
        geometry: BTreeSet<Entity>,
        budget: usize,
    ) -> Vec<(Entity, bool)> {
        self.pending.take(geometry, budget)
    }

    fn advance_refresh(&mut self, enabled: bool, budget: usize) -> usize {
        self.refresh.advance(
            &self.active_entities,
            enabled.then_some(&self.selected_meshes),
            &mut self.pending,
            budget,
        )
    }

    pub(crate) fn pick_revision(&self) -> u64 {
        self.pick_revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SectionClipPresentationKey {
    render_mode: RenderMode,
    selection_color_enabled: bool,
    boundary_fallback_revision: u64,
    selection_color: ColorRgb8,
    hover_color_enabled: bool,
    hover_color: ColorRgb8,
    hovered_anchor: Option<SceneAnchor>,
    inspection_opacity_bits: Option<u32>,
}

#[derive(Resource, Debug, Default)]
pub(crate) struct SectionClipDiagnostics {
    pub(crate) unsupported_entities: HashSet<Entity>,
    pub(crate) missing_material_entities: HashSet<Entity>,
    pub(crate) unsupported_inspection_materials: HashSet<AssetId<StandardMaterial>>,
    // Foreign claims can become inactive without removing the marker itself.
    // Track that policy separately from unsupported authored materials.
    foreign_owned_entities: HashSet<Entity>,
    pub(crate) work: SectionClipWorkDiagnostics,
}

/// Per-update work and commit counts distinguish CPU reconciliation pressure
/// from shared asset writes and frame/GPU cost.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SectionClipWorkDiagnostics {
    pub(crate) ordinary_attempts: usize,
    pub(crate) geometric_attempts: usize,
    pub(crate) committed: usize,
    pub(crate) rejected: usize,
    pub(crate) skipped: usize,
    pub(crate) audit_examined: usize,
    pub(crate) selection_membership_examined: usize,
    pub(crate) hover_nodes_examined: usize,
    pub(crate) hover_ancestry_steps: usize,
    pub(crate) deferred_hover_attempts: usize,
    pub(crate) refresh_examined: usize,
    pub(crate) dependency_events: usize,
    pub(crate) dependency_events_examined: usize,
    pub(crate) coalesced_dependency_batches: usize,
    pub(crate) dependency_users_examined: usize,
    pub(crate) variant_preparations: usize,
    pub(crate) shared_variant_writes: usize,
    /// Isolated ordinary assets reserved and then published this update.
    pub(crate) ordinary_variant_allocations: usize,
    pub(crate) ordinary_variant_publications: usize,
    pub(crate) retirement_checks: usize,
    pub(crate) queue_insertions: usize,
    pub(crate) queue_removals: usize,
    pub(crate) pending: usize,
    pub(crate) retirement_pending: usize,
    pub(crate) cached_variants: usize,
    pub(crate) active_users: usize,
    pub(crate) preparation_time: std::time::Duration,
    pub(crate) reconciliation_time: std::time::Duration,
    pub(crate) commit_time: std::time::Duration,
    pub(crate) retirement_time: std::time::Duration,
}

#[derive(SystemParam)]
#[allow(clippy::type_complexity)]
pub(crate) struct SectionClipSystemParam<'w, 's> {
    selection_material: Option<Res<'w, SelectionColorMaterial>>,
    hover_material: Option<Res<'w, HoverColorMaterial>>,
    uniform_material: Option<Res<'w, UniformRenderMaterial>>,
    projection: ResMut<'w, SectionClipProjectionState>,
    selected_projection: Option<Res<'w, SelectedRenderableProjection>>,
    boundary_fallback: Option<Res<'w, SelectionBoundaryFallback>>,
    inspection: Option<ResMut<'w, InspectionTransparency>>,
    stage_info: Option<Res<'w, crate::viewport::stage::StageInfo>>,
    crop: Option<Res<'w, super::crop::ViewportCrop>>,
    crop_geometry: candidates::CropGeometry<'w, 's>,
    commands: Commands<'w, 's>,
    diagnostics: ResMut<'w, SectionClipDiagnostics>,
    standard_materials: ResMut<'w, Assets<StandardMaterial>>,
    sources: Query<'w, 's, &'static ProjectedSourceMaterial>,
    product_overrides: Query<'w, 's, &'static ProductMaterialOverride>,
    clip_materials: ResMut<'w, Assets<SectionClipMaterial>>,
    mesh_hierarchy: Query<'w, 's, (Option<&'static Mesh3d>, Option<&'static Children>)>,
    renderables: Query<
        'w,
        's,
        (
            Entity,
            Option<&'static MeshMaterial3d<StandardMaterial>>,
            Option<&'static MeshMaterial3d<SectionClipMaterial>>,
            Option<&'static SectionClipUnderlyingMaterial>,
            Option<&'static OriginalRenderMaterial>,
            Option<&'static SelectionBaseMaterial>,
            Option<&'static SelectionColorOverride>,
        ),
        With<Mesh3d>,
    >,
    parents: Query<'w, 's, &'static ChildOf>,
    removed_meshes: RemovedComponents<'w, 's, Mesh3d>,
    removed_wrappers: RemovedComponents<'w, 's, MeshMaterial3d<SectionClipMaterial>>,
    standard_material_events: Option<MessageReader<'w, 's, AssetEvent<StandardMaterial>>>,
}
