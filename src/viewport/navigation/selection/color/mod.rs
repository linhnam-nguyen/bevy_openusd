//! Renderer-owned selection and hover color overrides.
//!
//! Selection and hover colors are temporary material rebinds on projected mesh
//! entities. The authoritative USD material is retained in
//! [`SelectionBaseMaterial`] and restored when no presentation owns the mesh.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use bevy::asset::AssetId;
use bevy::ecs::hierarchy::ChildOf;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::material::ProjectedSourceMaterial;
use viewport_protocol::{ColorRgb8, SceneAnchor};

use crate::viewport::navigation::selection::{
    SelectedRenderableProjection, SelectedTargets, SelectionPresentationPolicy,
};
use crate::viewport::presentation::material::SurfaceVariants;
use crate::viewport::presentation::{
    ProductMaterialOverride, UniformRenderMaterial, ViewerSettingsState,
};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::stage::StageInfo;

use super::hover::HoveredTarget;
use super::outline::SelectionBoundaryFallback;

mod apply;
mod hover_membership;
mod work;
use apply::apply_pending_color_work;
use hover_membership::{HoverCleanup, HoverDiscovery, HoverNode};
use work::ColorRefresh;
pub(super) use work::register_color_source_observers;

/// Marks a mesh whose material is currently owned by selection presentation.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectionColorOverride;

/// Material route underneath [`SelectionColorOverride`].
#[derive(Component, Debug, Clone)]
pub(crate) struct SelectionBaseMaterial(pub(crate) Handle<StandardMaterial>);

pub(crate) const MAX_PRESENTATION_ENTITIES_PER_UPDATE: usize = 256;
type PresentationKey = (
    bool,
    ColorRgb8,
    bool,
    ColorRgb8,
    Option<SceneAnchor>,
    bool,
    bool,
);

#[derive(Debug, Clone, PartialEq)]
struct ColorWorkKey {
    selection_revision: u64,
    projection_generation: u64,
    fallback_revision: u64,
    stage_generation: Option<u64>,
    presentation: PresentationKey,
}

/// Separate producer and consumer counters; observer notifications measure
/// upstream lifecycle delivery, not a loop performed by the color system.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ColorWorkDiagnostics {
    pub(crate) source_notifications: usize,
    pub(crate) material_mismatches: usize,
    pub(crate) hover_topology_notifications: usize,
    pub(crate) hover_topology_relevant: usize,
    pub(crate) hover_discovery_steps: usize,
    pub(crate) hover_cleanup_steps: usize,
    pub(crate) hover_ancestry_steps: usize,
    pub(crate) priority_attempts: usize,
    pub(crate) coalesced_admissions: usize,
    pub(crate) hover_steps: usize,
    pub(crate) selection_delta_examined: usize,
    pub(crate) coalesced_selection_deltas: usize,
    pub(crate) audit_examined: usize,
    pub(crate) refresh_examined: usize,
    pub(crate) direct_attempts: usize,
    pub(crate) retirement_checks: usize,
    pub(crate) cached_variants: usize,
    pub(crate) backlog: usize,
    pub(crate) refresh_pending: bool,
    pub(crate) hover_pending: bool,
}

#[derive(Resource, Debug, Clone)]
pub(crate) struct SelectionColorMaterial(pub(crate) Handle<StandardMaterial>);

#[derive(Resource, Debug, Default, Clone)]
pub(crate) struct SelectionColorOverrideState {
    // Last admitted intent, not the completion of a pending sweep.
    last_key: Option<ColorWorkKey>,
    // Hover rows are tagged with user/root intent, not topology passes.
    // Old intent is retired by bounded work; same-root repair preserves tint.
    hovered_meshes: BTreeMap<Entity, u64>,
    hover_roots: BTreeSet<Entity>,
    hover_generation: u64,
    hover_discovery: Option<HoverDiscovery>,
    // Derived visited membership, never a second hierarchy: used only to
    // identify relevant topology notifications and validate missed members.
    hover_nodes: BTreeMap<Entity, HoverNode>,
    hover_pass: u64,
    hover_topology_revision: u64,
    hover_topology_dirty: bool,
    hover_cleanup: Option<HoverCleanup>,
    hover_topology_notifications: usize,
    hover_topology_relevant: usize,
    // One immediate direct-root opportunity, superseded by newer intent.
    priority_hover: Option<Entity>,
    applied_owners: HashMap<Entity, PresentationOwner>,
    applied_order: BTreeSet<Entity>,
    refresh: ColorRefresh,
    variants: SurfaceVariants,
    // A small targeted FIFO. Overflow requests a coalesced live-member sweep.
    source_refresh: VecDeque<Entity>,
    queued_source_refresh: HashSet<Entity>,
    source_notifications: usize,
    coalesced_admissions: usize,
    // Dependency index of accepted ordinary tint users only. The bounded
    // route audit also catches in-place source-handle edits without an Insert.
    source_routes: HashMap<Entity, AssetId<StandardMaterial>>,
    route_audit_cursor: Option<Entity>,
    pub(crate) last_affected_entities: usize,
    pub(crate) last_work: ColorWorkDiagnostics,
}

impl SelectionColorOverrideState {
    /// Resolve the template of the applied ordinary owner, not a pending intent
    /// or the color of a potentially corrupted binding.
    pub(crate) fn accepted_tint_template<'a>(
        &self,
        entity: Entity,
        world: &'a World,
    ) -> Option<&'a Handle<StandardMaterial>> {
        match self.applied_owners.get(&entity)? {
            PresentationOwner::Selection => world
                .get_resource::<SelectionColorMaterial>()
                .map(|material| &material.0),
            PresentationOwner::Hover => world
                .get_resource::<HoverColorMaterial>()
                .map(|material| &material.0),
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.refresh.is_pending()
            || !self.source_refresh.is_empty()
            || self.hover_discovery.is_some()
            || self.hover_topology_dirty
            || self.hover_cleanup.is_some()
            || self.priority_hover.is_some()
    }
}

#[derive(Resource, Debug, Clone)]
pub(crate) struct HoverColorMaterial(pub(crate) Handle<StandardMaterial>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentationOwner {
    Selection,
    Hover,
}

struct SelectionColorPolicy<'a> {
    enabled: bool,
    fallback: Option<&'a SelectionBoundaryFallback>,
    projection: &'a SelectedRenderableProjection,
    uniform: Option<&'a Handle<StandardMaterial>>,
}

fn presentation_owner(selected: bool, hovered: bool) -> Option<PresentationOwner> {
    if selected {
        Some(PresentationOwner::Selection)
    } else if hovered {
        Some(PresentationOwner::Hover)
    } else {
        None
    }
}

pub(crate) fn init_selection_color_material(
    mut commands: Commands,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing: Option<Res<SelectionColorMaterial>>,
    existing_hover: Option<Res<HoverColorMaterial>>,
) {
    if existing.is_none() {
        commands.insert_resource(SelectionColorMaterial(materials.add(StandardMaterial {
            perceptual_roughness: 1.0,
            ..default()
        })));
    }
    if existing_hover.is_none() {
        commands.insert_resource(HoverColorMaterial(materials.add(StandardMaterial {
            perceptual_roughness: 1.0,
            ..default()
        })));
    }
}

/// Rebinds selected or hovered projected meshes to shared presentation materials.
///
/// Discovery, source ingestion, ordered recovery and application are bounded
/// independently. The selected-renderable projection remains authoritative.
/// It never edits the USD stage or creates a material per target.
pub(crate) fn sync_selection_color_overrides(
    selection: Res<SelectedTargets>,
    settings: Res<ViewerSettingsState>,
    scene_index: Res<SceneAnchorIndex>,
    policy: Option<Res<SelectionPresentationPolicy>>,
    hovered_target: Res<HoveredTarget>,
    projection: Res<SelectedRenderableProjection>,
    fallback: Option<Res<SelectionBoundaryFallback>>,
    (color_material, hover_material): (
        Option<Res<SelectionColorMaterial>>,
        Option<Res<HoverColorMaterial>>,
    ),
    mut state: ResMut<SelectionColorOverrideState>,
    mut commands: Commands,
    mut material_assets: ResMut<Assets<StandardMaterial>>,
    toggles: Option<Res<DisplayToggles>>,
    uniform: Option<Res<UniformRenderMaterial>>,
    (stage, hierarchy): (
        Option<Res<StageInfo>>,
        Option<Res<crate::viewport::rendering::scene::CurrentHierarchyProjection>>,
    ),
    (mesh_hierarchy, parents): (Query<(Option<&Children>, Option<&Mesh3d>)>, Query<&ChildOf>),
    mut meshes: Query<(
        Entity,
        &mut MeshMaterial3d<StandardMaterial>,
        Option<&SelectionBaseMaterial>,
        Option<&SelectionColorOverride>,
        Option<&ProjectedSourceMaterial>,
        Option<&ProductMaterialOverride>,
    )>,
) {
    let (Some(color_material), Some(hover_material)) = (color_material, hover_material) else {
        return;
    };
    let presentation = settings.selection();
    let selection_color_policy = SelectionColorPolicy {
        enabled: presentation.color_change_enabled,
        fallback: fallback.as_deref(),
        projection: &projection,
        uniform: uniform
            .as_deref()
            .filter(|_| {
                toggles.as_ref().is_some_and(|toggles| {
                    toggles.renderer.render_mode == viewport_protocol::RenderMode::UniformColor
                })
            })
            .map(|uniform| &uniform.0),
    };
    let coarse = policy
        .as_deref()
        .is_some_and(|policy| policy.uses_coarse(projection.renderables().len()));
    let presentation_key: PresentationKey = (
        presentation.color_change_enabled,
        presentation.selection_color,
        presentation.hover_color_change_enabled,
        presentation.hover_color,
        hovered_target.anchor.clone(),
        coarse,
        selection_color_policy.uniform.is_some(),
    );
    let key = ColorWorkKey {
        selection_revision: selection.revision(),
        projection_generation: projection.generation(),
        fallback_revision: fallback
            .as_deref()
            .map_or(0, SelectionBoundaryFallback::revision),
        stage_generation: stage.as_ref().map(|stage| stage.activation_generation),
        presentation: presentation_key,
    };
    state.last_affected_entities = 0;
    state.begin_work_diagnostics();
    let selection_color_changed = state
        .last_key
        .as_ref()
        .is_none_or(|last| last.presentation.1 != presentation.selection_color);
    let hover_color_changed = state
        .last_key
        .as_ref()
        .is_none_or(|last| last.presentation.3 != presentation.hover_color);
    if selection_color_changed
        && let Some(mut material) = material_assets.get_mut(&color_material.0)
    {
        material.base_color = color_from_rgb8(presentation.selection_color);
    }
    if hover_color_changed && let Some(mut material) = material_assets.get_mut(&hover_material.0) {
        material.base_color = color_from_rgb8(presentation.hover_color);
    }
    let stage_changed = state
        .last_key
        .as_ref()
        .is_none_or(|last| last.stage_generation != key.stage_generation);
    if stage_changed {
        state.retire_pending_stage_work();
    }
    let full_refresh = state.last_key.as_ref().is_none_or(|last| {
        last.fallback_revision != key.fallback_revision
            || last.stage_generation != key.stage_generation
            || last.presentation.0 != key.presentation.0
            || last.presentation.1 != key.presentation.1
            || last.presentation.6 != key.presentation.6
    });
    if full_refresh {
        // A superseding intent requests a repeat rather than rewinding a live
        // ordered sweep. Every attempted row resolves the latest selection.
        state.refresh.request_all();
    } else {
        let previous = state
            .last_key
            .as_ref()
            .map(|last| last.projection_generation);
        state.ingest_selection_delta(previous, &projection);
        if hover_color_changed {
            // Local hover policy does not need to rescan the selected population.
            state.refresh.request_hover();
        }
    }
    if state.last_key.as_ref() != Some(&key) {
        state.last_key = Some(key);
    }
    let mut roots = BTreeSet::new();
    if !coarse && presentation.hover_color_change_enabled {
        if let Some(members) = hierarchy.as_deref().and_then(|provider| {
            hovered_target.group_hover_members(scene_index.revision(), provider)
        }) {
            roots.extend(
                members
                    .iter()
                    .filter_map(|anchor| scene_index.resolve(anchor)),
            );
        } else if let Some(root) = hovered_target
            .anchor
            .as_ref()
            .and_then(|anchor| scene_index.resolve(anchor))
        {
            roots.insert(root);
        }
    }
    state.prepare_hover(roots, stage_changed, &mesh_hierarchy, &parents);
    // Audit only live applied users. This is intentionally independent of
    // AssetEvent volume: actual effective dependency changes, not unrelated
    // or self-generated publication events, admit reconciliation work.
    state.audit_source_routes(
        &meshes,
        &material_assets,
        &color_material.0,
        &hover_material.0,
        selection_color_policy.uniform,
    );
    apply_pending_color_work(
        &mut state,
        &mut commands,
        &mut meshes,
        &mut material_assets,
        &color_material.0,
        &hover_material.0,
        &selection_color_policy,
    );
    state.finish_work_diagnostics();
    // Retire ordinary variants even when no presentation request is pending.
    state.last_work.retirement_checks = state.variants.prune();
    state.last_work.cached_variants = state.variants.cached_variant_count();
}

pub(crate) fn color_from_rgb8(color: ColorRgb8) -> Color {
    Color::srgba(
        f32::from(color.r) / 255.0,
        f32::from(color.g) / 255.0,
        f32::from(color.b) / 255.0,
        1.0,
    )
}

#[cfg(test)]
#[path = "../../../../../tests/unit/viewport/selection/color_tests.rs"]
mod tests;
