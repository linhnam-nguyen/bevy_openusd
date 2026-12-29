//! Non-destructive live comparison styling, translucent historical ghost
//! management, overlay pick consumption, and authoritative read-model emission.

use std::collections::{HashMap, HashSet};

use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::{
    ColorRgb8, ComparisonLegendRole, ComparisonSide, ViewportEvent, ViewportEventEnvelope,
};

use super::ComparisonPresentationState;
use crate::api::ViewportEventOutbox;
use crate::viewport::navigation::interaction::ControllerAuthority;
use crate::viewport::navigation::section_box::{
    OverlayClipCandidate, SectionClipUnderlyingMaterial,
};
use crate::viewport::navigation::selection::{
    ClickedOverlayPick, OverlayPickTarget, SelectionBaseMaterial, collect_mesh_descendants,
    color_from_rgb8, select_point_click,
};
use crate::viewport::presentation::{PresentationOverlaySet, ProductMaterialOverride};
use crate::viewport::rendering::scene::SceneAnchorIndex;

/// System set grouping live comparison styling inside
/// [`PresentationOverlaySet::ProductStyle`].
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ComparisonLiveStyleSet;

/// System set grouping comparison ghost synchronization inside
/// [`PresentationOverlaySet::PostOverlay`].
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ComparisonGhostSet;

/// Cache of comparison-owned `StandardMaterial` handles so authored scene
/// materials are never mutated in place.
#[derive(Resource, Debug, Default)]
struct ComparisonMaterialCache {
    opaque: HashMap<(u8, u8, u8), Handle<StandardMaterial>>,
    ghost: HashMap<(u8, u8, u8, u8), Handle<StandardMaterial>>,
}

impl ComparisonMaterialCache {
    fn opaque_material(
        &mut self,
        color: ColorRgb8,
        materials: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let key = (color.r, color.g, color.b);
        if let Some(handle) = self.opaque.get(&key) {
            return handle.clone();
        }
        let handle = materials.add(StandardMaterial {
            base_color: color_from_rgb8(color),
            perceptual_roughness: 1.0,
            ..default()
        });
        self.opaque.insert(key, handle.clone());
        handle
    }

    fn ghost_material(
        &mut self,
        color: ColorRgb8,
        opacity_percent: u8,
        materials: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let clamped_opacity = opacity_percent.min(100);
        let key = (color.r, color.g, color.b, clamped_opacity);
        if let Some(handle) = self.ghost.get(&key) {
            return handle.clone();
        }
        let alpha = f32::from(clamped_opacity) / 100.0;
        let handle = materials.add(StandardMaterial {
            base_color: Color::srgba(
                f32::from(color.r) / 255.0,
                f32::from(color.g) / 255.0,
                f32::from(color.b) / 255.0,
                alpha,
            ),
            alpha_mode: AlphaMode::Blend,
            cull_mode: None,
            perceptual_roughness: 1.0,
            ..default()
        });
        self.ghost.insert(key, handle.clone());
        handle
    }
}

/// The material handle retained prior to comparison presentation tinting.
#[derive(Component, Debug, Clone)]
struct ComparisonBaseMaterial(Handle<StandardMaterial>);

/// Marker identifying a live scene mesh currently tinted by comparison mode.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
struct ComparisonColorOverride;

/// Original [`Visibility`] saved prior to presentation-only comparison hiding.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
struct ComparisonVisibilityOverride(Visibility);

/// Presentation-only historical ghost mesh entity.
///
/// Intentionally carries neither `UsdPrimRef`, `UsdEntityKey`, nor authoring
/// components so live scene editing paths can never target it.
#[derive(Component, Debug, Clone)]
struct ComparisonGhostEntity {
    comparison_generation: u64,
    occurrence_key: String,
    side: ComparisonSide,
    source_revision_id: String,
    prim_path: String,
    mesh_digest: [u8; 32],
}

/// Tracks applied comparison presentation entities to keep idle frames O(1)
/// and ensure complete restoration on cancel, exit, or stage switch.
#[derive(Resource, Debug, Default)]
struct ComparisonOverlayState {
    last_live_generation: Option<u64>,
    last_scene_revision: Option<u64>,
    last_ghost_generation: Option<u64>,
    applied_material_entities: HashSet<Entity>,
    applied_visibility_entities: HashSet<Entity>,
}

pub(super) fn init_overlay_resources(app: &mut App) {
    app.init_resource::<ComparisonMaterialCache>()
        .init_resource::<ComparisonOverlayState>();
}

pub(super) fn install_overlay_systems(app: &mut App) {
    app.add_systems(
        Update,
        sync_comparison_live_overrides
            .in_set(ComparisonLiveStyleSet)
            .in_set(PresentationOverlaySet::ProductStyle),
    )
    .add_systems(
        Update,
        sync_comparison_ghosts
            .in_set(ComparisonGhostSet)
            .in_set(PresentationOverlaySet::PostOverlay),
    )
    .add_systems(
        Update,
        publish_comparison_presentation_events
            .after(PresentationOverlaySet::PostOverlay)
            .before(crate::api::ViewportBridgeSet::ReduceEvents),
    )
    .add_systems(
        PostUpdate,
        consume_comparison_overlay_picks.after(select_point_click),
    );
}

/// Applies non-destructive live mesh color and visibility overrides while
/// comparison presentation is active, and restores exact prior material handles
/// and `Visibility` values when inactive or cleared.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn sync_comparison_live_overrides(
    mut state: ResMut<ComparisonPresentationState>,
    scene_index: Res<SceneAnchorIndex>,
    mut overlay_state: ResMut<ComparisonOverlayState>,
    mut materials_cache: ResMut<ComparisonMaterialCache>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut commands: Commands,
    mesh_hierarchy: Query<(Option<&Mesh3d>, Option<&Children>)>,
    child_of: Query<&ChildOf>,
    mut renderables: Query<
        (
            Entity,
            Option<&mut MeshMaterial3d<StandardMaterial>>,
            Option<&mut SectionClipUnderlyingMaterial>,
            Option<&mut SelectionBaseMaterial>,
            Option<&ComparisonBaseMaterial>,
            Option<&ComparisonColorOverride>,
            Option<&mut Visibility>,
            Option<&ComparisonVisibilityOverride>,
            Has<UsdPrimRef>,
            Has<UsdPrototypePart>,
            Has<UsdMeshSubsetPart>,
        ),
        (With<Mesh3d>, Without<ComparisonGhostEntity>),
    >,
) {
    let scene_revision = scene_index.revision();
    let generation = state.generation;

    let Some(plan) = state.active_plan.clone() else {
        if overlay_state.applied_material_entities.is_empty()
            && overlay_state.applied_visibility_entities.is_empty()
            && overlay_state.last_live_generation == Some(generation)
        {
            state.live_overrides_dirty = false;
            return;
        }

        let mut restore_entities = overlay_state.applied_material_entities.clone();
        restore_entities.extend(overlay_state.applied_visibility_entities.iter().copied());
        for (entity, _, _, _, base, _, _, vis_override, _, _, _) in &renderables {
            if base.is_some() || vis_override.is_some() {
                restore_entities.insert(entity);
            }
        }
        let mut restore_entities: Vec<Entity> = restore_entities.into_iter().collect();
        restore_entities.sort_unstable();

        for entity in restore_entities {
            let Ok((
                _,
                mut standard,
                mut underlying,
                mut selection_base,
                base,
                _,
                mut visibility,
                vis_override,
                _,
                _,
                _,
            )) = renderables.get_mut(entity)
            else {
                continue;
            };
            if let Some(base) = base {
                write_material_handle(
                    &base.0,
                    selection_base.as_deref_mut(),
                    underlying.as_deref_mut(),
                    standard.as_deref_mut(),
                );
                commands.entity(entity).remove::<(
                    ComparisonColorOverride,
                    ComparisonBaseMaterial,
                    ProductMaterialOverride,
                )>();
            }
            if let Some(saved_visibility) = vis_override {
                if let Some(visibility) = visibility.as_deref_mut() {
                    *visibility = saved_visibility.0;
                }
                commands
                    .entity(entity)
                    .remove::<ComparisonVisibilityOverride>();
            }
        }

        overlay_state.applied_material_entities.clear();
        overlay_state.applied_visibility_entities.clear();
        overlay_state.last_live_generation = Some(generation);
        overlay_state.last_scene_revision = Some(scene_revision);
        state.live_overrides_dirty = false;
        return;
    };

    if overlay_state.last_live_generation == Some(generation)
        && overlay_state.last_scene_revision == Some(scene_revision)
        && !state.live_overrides_dirty
    {
        return;
    }

    // Resolve each live override to its projected mesh descendants. More
    // specific paths override ancestor paths; ties follow presence-first order.
    let mut desired_live: HashMap<Entity, (usize, ComparisonLegendRole, ColorRgb8, bool)> =
        HashMap::new();
    for (prim_path, entry) in &plan.live_overrides {
        let specificity = prim_path.len();
        let roots = scene_index.resolve_all_by_prim_path(prim_path);
        for root in roots {
            let mut meshes = HashSet::new();
            collect_mesh_descendants(*root, &mesh_hierarchy, &mut meshes);
            for mesh_entity in meshes {
                match desired_live.entry(mesh_entity) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert((specificity, entry.role, entry.color, entry.visible));
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        let (prev_spec, prev_role, _, prev_vis) = *slot.get();
                        if specificity > prev_spec
                            || (specificity == prev_spec && entry.role < prev_role)
                        {
                            slot.insert((
                                specificity,
                                entry.role,
                                entry.color,
                                prev_vis && entry.visible,
                            ));
                        } else if specificity == prev_spec && !entry.visible {
                            slot.get_mut().3 = false;
                        }
                    }
                }
            }
        }
    }

    let mut work_entities: HashSet<Entity> = desired_live.keys().copied().collect();
    work_entities.extend(overlay_state.applied_material_entities.iter().copied());
    work_entities.extend(overlay_state.applied_visibility_entities.iter().copied());
    for (entity, _, _, _, base, _, _, vis_override, has_prim, has_part, has_subset) in &renderables
    {
        if base.is_some()
            || vis_override.is_some()
            || belongs_to_live_scene(
                entity,
                &scene_index,
                &child_of,
                has_prim,
                has_part || has_subset,
            )
        {
            work_entities.insert(entity);
        }
    }
    let mut work_entities: Vec<Entity> = work_entities.into_iter().collect();
    work_entities.sort_unstable();

    let mut next_material_entities = HashSet::new();
    let mut next_visibility_entities = HashSet::new();
    let unchanged_color = ComparisonLegendRole::Unchanged.default_color();

    for entity in work_entities {
        let Ok((
            _,
            mut standard,
            mut underlying,
            mut selection_base,
            base,
            marker,
            mut visibility,
            vis_override,
            has_prim,
            has_part,
            has_subset,
        )) = renderables.get_mut(entity)
        else {
            continue;
        };

        let is_scene_mesh = desired_live.contains_key(&entity)
            || belongs_to_live_scene(
                entity,
                &scene_index,
                &child_of,
                has_prim,
                has_part || has_subset,
            );
        let desired_action = if let Some(&(_, _, color, visible)) = desired_live.get(&entity) {
            if visible {
                LiveMeshAction::Tint(color)
            } else {
                LiveMeshAction::Hide
            }
        } else if is_scene_mesh {
            if plan.show_unchanged {
                LiveMeshAction::Tint(unchanged_color)
            } else {
                LiveMeshAction::Hide
            }
        } else {
            LiveMeshAction::Restore
        };

        match desired_action {
            LiveMeshAction::Tint(color) => {
                if let Some(saved_visibility) = vis_override {
                    if let Some(visibility) = visibility.as_deref_mut() {
                        *visibility = saved_visibility.0;
                    }
                    commands
                        .entity(entity)
                        .remove::<ComparisonVisibilityOverride>();
                }
                let Some(base_route) = base
                    .map(|material| material.0.clone())
                    .or_else(|| selection_base.as_ref().map(|material| material.0.clone()))
                    .or_else(|| underlying.as_ref().map(|material| material.0.clone()))
                    .or_else(|| standard.as_ref().map(|material| material.0.clone()))
                else {
                    continue;
                };
                let color_handle = materials_cache.opaque_material(color, &mut materials);
                if marker.is_none() {
                    commands
                        .entity(entity)
                        .insert((ComparisonColorOverride, ComparisonBaseMaterial(base_route)));
                }
                commands
                    .entity(entity)
                    .insert(ProductMaterialOverride(color_handle.clone()));
                write_material_handle(
                    &color_handle,
                    selection_base.as_deref_mut(),
                    underlying.as_deref_mut(),
                    standard.as_deref_mut(),
                );
                next_material_entities.insert(entity);
            }
            LiveMeshAction::Hide => {
                if let Some(base) = base {
                    write_material_handle(
                        &base.0,
                        selection_base.as_deref_mut(),
                        underlying.as_deref_mut(),
                        standard.as_deref_mut(),
                    );
                    commands.entity(entity).remove::<(
                        ComparisonColorOverride,
                        ComparisonBaseMaterial,
                        ProductMaterialOverride,
                    )>();
                }
                if let Some(visibility) = visibility.as_deref_mut() {
                    if vis_override.is_none() {
                        commands
                            .entity(entity)
                            .insert(ComparisonVisibilityOverride(*visibility));
                    }
                    *visibility = Visibility::Hidden;
                    next_visibility_entities.insert(entity);
                }
            }
            LiveMeshAction::Restore => {
                if let Some(base) = base {
                    write_material_handle(
                        &base.0,
                        selection_base.as_deref_mut(),
                        underlying.as_deref_mut(),
                        standard.as_deref_mut(),
                    );
                    commands.entity(entity).remove::<(
                        ComparisonColorOverride,
                        ComparisonBaseMaterial,
                        ProductMaterialOverride,
                    )>();
                }
                if let Some(saved_visibility) = vis_override {
                    if let Some(visibility) = visibility.as_deref_mut() {
                        *visibility = saved_visibility.0;
                    }
                    commands
                        .entity(entity)
                        .remove::<ComparisonVisibilityOverride>();
                }
            }
        }
    }

    overlay_state.applied_material_entities = next_material_entities;
    overlay_state.applied_visibility_entities = next_visibility_entities;
    overlay_state.last_live_generation = Some(generation);
    overlay_state.last_scene_revision = Some(scene_revision);
    state.live_overrides_dirty = false;
}

#[derive(Clone, Copy)]
enum LiveMeshAction {
    Tint(ColorRgb8),
    Hide,
    Restore,
}

fn write_material_handle(
    handle: &Handle<StandardMaterial>,
    selection_base: Option<&mut SelectionBaseMaterial>,
    underlying: Option<&mut SectionClipUnderlyingMaterial>,
    standard: Option<&mut MeshMaterial3d<StandardMaterial>>,
) {
    let has_selection_base = selection_base.is_some();
    let has_underlying = underlying.is_some();
    if let Some(selection_base) = selection_base {
        selection_base.0 = handle.clone();
    }
    if let Some(underlying) = underlying {
        underlying.0 = handle.clone();
    }
    if !has_selection_base
        && !has_underlying
        && let Some(standard) = standard
    {
        standard.0 = handle.clone();
    }
}

fn belongs_to_live_scene(
    mut entity: Entity,
    scene_index: &SceneAnchorIndex,
    child_of: &Query<&ChildOf>,
    has_prim: bool,
    has_part: bool,
) -> bool {
    if has_prim || has_part {
        return true;
    }
    for _ in 0..256 {
        if scene_index.anchor_for(entity).is_some() {
            return true;
        }
        let Ok(parent) = child_of.get(entity) else {
            break;
        };
        entity = parent.parent();
    }
    false
}

/// Spawns, updates, and despawns presentation-only translucent `Before` ghost
/// meshes with deduplicated handles, crop-clipping markers, and exact picking
/// markers.
fn sync_comparison_ghosts(
    mut state: ResMut<ComparisonPresentationState>,
    mut overlay_state: ResMut<ComparisonOverlayState>,
    mut materials_cache: ResMut<ComparisonMaterialCache>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing_ghosts: Query<Entity, With<ComparisonGhostEntity>>,
    mut commands: Commands,
) {
    let generation = state.generation;
    if !state.ghosts_dirty && overlay_state.last_ghost_generation == Some(generation) {
        return;
    }

    for entity in &existing_ghosts {
        commands.entity(entity).despawn();
    }

    if let Some(plan) = &state.active_plan {
        for ghost_req in &plan.before_ghosts {
            let Some(acquired) = state.acquired_ghosts.get(&ghost_req.occurrence_key) else {
                continue;
            };
            let material_handle = materials_cache.ghost_material(
                ghost_req.legend_role.default_color(),
                ghost_req.ghost_opacity_percent,
                &mut materials,
            );
            for part in &acquired.parts {
                commands.spawn((
                    ComparisonGhostEntity {
                        comparison_generation: generation,
                        occurrence_key: ghost_req.occurrence_key.clone(),
                        side: ComparisonSide::Before,
                        source_revision_id: ghost_req.source_revision_id.clone(),
                        prim_path: part.prim_path.clone(),
                        mesh_digest: part.mesh_digest,
                    },
                    Mesh3d(part.mesh_handle.clone()),
                    MeshMaterial3d(material_handle.clone()),
                    Transform::from_matrix(part.world_transform),
                    Visibility::Visible,
                    OverlayClipCandidate,
                    OverlayPickTarget,
                ));
            }
        }
    }

    state.ghosts_dirty = false;
    overlay_state.last_ghost_generation = Some(generation);
}

/// Consumes completed overlay pick events produced by generic viewport click
/// resolution and resolves read-only historical occurrence selection.
fn consume_comparison_overlay_picks(
    mut clicked_overlay: Option<ResMut<ClickedOverlayPick>>,
    mut state: ResMut<ComparisonPresentationState>,
    scene_index: Res<SceneAnchorIndex>,
    authority: ControllerAuthority,
    ghosts: Query<&ComparisonGhostEntity>,
    mut outbox: ResMut<ViewportEventOutbox>,
) {
    let Some(event) = clicked_overlay
        .as_deref_mut()
        .and_then(ClickedOverlayPick::take)
    else {
        return;
    };
    if !authority.is_current(event.origin.session()) {
        return;
    }
    let Ok(ghost) = ghosts.get(event.entity) else {
        return;
    };
    if ghost.comparison_generation != state.generation {
        return;
    }

    bevy::log::debug!(
        target: "comparison::presentation",
        entity = ?event.entity,
        world_point = ?event.world_point,
        occurrence_key = %ghost.occurrence_key,
        prim_path = %ghost.prim_path,
        source_revision_id = %ghost.source_revision_id,
        mesh_digest_prefix = ?&ghost.mesh_digest[..4],
        "selected read-only historical comparison ghost"
    );

    match state.select_historical_occurrence(
        Some(ghost.occurrence_key.clone()),
        Some(ghost.side),
        &scene_index,
    ) {
        Ok(read_model) => {
            outbox.push(ViewportEventEnvelope::new(
                None,
                ViewportEvent::ComparisonPresentationChanged { state: read_model },
            ));
        }
        Err(reason) => {
            bevy::log::warn!(
                target: "comparison::presentation",
                occurrence_key = %ghost.occurrence_key,
                reason = %reason,
                "failed to select clicked historical comparison ghost"
            );
        }
    }
}

/// Publishes deferred comparison presentation read-model updates (such as
/// completed background geometry acquisitions or stage-switch resets).
fn publish_comparison_presentation_events(
    mut state: ResMut<ComparisonPresentationState>,
    mut outbox: ResMut<ViewportEventOutbox>,
) {
    if !state.dirty_read_model {
        return;
    }
    state.dirty_read_model = false;
    outbox.push(ViewportEventEnvelope::new(
        None,
        ViewportEvent::ComparisonPresentationChanged {
            state: state.read_model(),
        },
    ));
}
