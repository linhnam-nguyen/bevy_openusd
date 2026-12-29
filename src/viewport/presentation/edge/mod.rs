//! Independent edge and feature-edge presentation pass.
//!
//! Coordinates reference-counted edge mesh caching, qualified camera visibility
//! filtering, tiered visual priority budgeting, progressive ordinary admission,
//! and real grouped-outline fallback rendering.

use std::collections::HashSet;

use bevy::asset::prelude::AssetChanged;
use bevy::camera::primitives::{Aabb, Frustum};
use bevy::camera::visibility::{
    InheritedVisibility, NoCpuCulling, ViewVisibility, VisibleEntities,
};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::system::SystemParam;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::{QualityPolicy, SceneAnchor};

use super::DisplayToggles;
use crate::viewport::navigation::selection::{
    HoverColorMaterial, HoveredTarget, SelectedRenderableProjection, SelectionBaseMaterial,
    SelectionColorOverrideState,
};
use crate::viewport::rendering::governor::ViewQualityGovernor;
use crate::viewport::rendering::scene::SceneAnchorIndex;

mod cache;
mod feature_edges;
mod grouped_outline;
pub(super) mod mesh;
mod ranking;

pub(in crate::viewport::presentation) use cache::EdgeOverlayCache;
use cache::{
    AssetInvalidationKind, EdgeCacheVariant, EdgeOverlayMode, EdgeSegmentCounts, edge_mesh_handle,
};
use feature_edges::{EdgeOverlayCandidate, EdgePinTier};
use grouped_outline::{
    GroupedEdgeOutline, OutlineGroupKey, collect_grouped_outline_boxes,
    hide_grouped_outline_entity, resolve_outline_groups, sync_grouped_outline_entity,
};
use ranking::{
    ActiveCameraSet, EntityVisibilityInputs, WorldAabb, collect_active_cameras, is_descendant_of,
    is_prim_path_match, qualify_entity_for_budget,
};

const BASE_EDGE_OVERLAY_ALPHA: f32 = 0.9;

/// Observable proof that the independent edge pass is enabled and doing work.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct EdgeOverlayStats {
    pub enabled: bool,
    pub feature_edges_active: bool,
    pub cached_meshes: u64,
    pub mesh_builds: u64,
    pub total_segments: u64,
    pub boundary_segments: u64,
    pub non_manifold_segments: u64,
    pub crease_segments: u64,
    pub grouped_outline_fallback: bool,
}

/// Shared edge presentation materials separating fadeable ordinary overlays
/// from crisp full-alpha pinned (selected/hovered) overlays.
#[derive(Resource, Debug, Clone)]
pub(super) struct EdgeOverlayMaterial {
    ordinary: Handle<StandardMaterial>,
    pinned: Handle<StandardMaterial>,
}

impl EdgeOverlayMaterial {
    fn create_standard_material() -> StandardMaterial {
        StandardMaterial {
            base_color: Color::srgba(0.12, 0.80, 1.0, BASE_EDGE_OVERLAY_ALPHA),
            unlit: true,
            alpha_mode: AlphaMode::Blend,
            cull_mode: None,
            // Metal rejects depth bias for the generated LineList topology.
            depth_bias: 0.0,
            ..default()
        }
    }

    fn new(materials: &mut Assets<StandardMaterial>) -> Self {
        Self {
            ordinary: materials.add(Self::create_standard_material()),
            pinned: materials.add(Self::create_standard_material()),
        }
    }
}

/// Marks a child or managed entity as part of the cached edge presentation pass.
#[derive(Component, Debug)]
pub(crate) struct EdgeOverlay {
    source_mesh: AssetId<Mesh>,
}

impl EdgeOverlay {
    pub(super) const fn new(source_mesh: AssetId<Mesh>) -> Self {
        Self { source_mesh }
    }

    pub(super) fn set_source_mesh(&mut self, source_mesh: AssetId<Mesh>) {
        self.source_mesh = source_mesh;
    }
}

pub(super) fn init_edge_overlay_material(
    mut commands: Commands,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing: Option<Res<EdgeOverlayMaterial>>,
) {
    if existing.is_some() {
        return;
    }

    commands.insert_resource(EdgeOverlayMaterial::new(&mut materials));
}

type SourceFilter = Or<(
    With<UsdPrimRef>,
    With<UsdPrototypePart>,
    With<UsdMeshSubsetPart>,
)>;

type SourceQueryItem<'a> = (
    Entity,
    Ref<'a, Mesh3d>,
    Option<&'a Children>,
    Option<&'a SelectionBaseMaterial>,
    Option<&'a UsdPrimRef>,
    Option<&'a MeshMaterial3d<StandardMaterial>>,
    (
        Option<&'a Aabb>,
        Option<Ref<'a, GlobalTransform>>,
        Option<Ref<'a, Transform>>,
    ),
    (
        Option<&'a Visibility>,
        Option<Ref<'a, InheritedVisibility>>,
        Option<Ref<'a, ViewVisibility>>,
        Has<NoCpuCulling>,
    ),
);

type PerEntityOverlayQueryItem<'a> = (
    Entity,
    &'a mut EdgeOverlay,
    &'a mut Mesh3d,
    &'a mut MeshMaterial3d<StandardMaterial>,
    &'a mut Visibility,
    Option<&'a ChildOf>,
);

type PerEntityOverlayFilter = (
    Without<UsdPrimRef>,
    Without<UsdPrototypePart>,
    Without<UsdMeshSubsetPart>,
    Without<GroupedEdgeOutline>,
);

type GroupedOutlineQueryItem<'a> = (
    Entity,
    &'a mut EdgeOverlay,
    &'a mut Mesh3d,
    &'a mut MeshMaterial3d<StandardMaterial>,
    &'a mut Visibility,
);

type GroupedOutlineFilter = (
    With<GroupedEdgeOutline>,
    Without<UsdPrimRef>,
    Without<UsdPrototypePart>,
    Without<UsdMeshSubsetPart>,
);

#[derive(SystemParam)]
pub(super) struct EdgeSyncResources<'w> {
    toggles: Res<'w, DisplayToggles>,
    clipping: Option<Res<'w, crate::viewport::navigation::section_box::SectionClipProjectionState>>,
    section: Option<Res<'w, crate::viewport::navigation::section_box::SectionBoxState>>,
    crop: Option<Res<'w, crate::viewport::navigation::section_box::crop::ViewportCrop>>,
    mesh_assets: ResMut<'w, Assets<Mesh>>,
    materials: ResMut<'w, Assets<StandardMaterial>>,
    material: Option<Res<'w, EdgeOverlayMaterial>>,
    cache: ResMut<'w, EdgeOverlayCache>,
    stats: ResMut<'w, EdgeOverlayStats>,
    governor: Option<Res<'w, ViewQualityGovernor>>,
    hovered: Option<Res<'w, HoveredTarget>>,
    hover_color_material: Option<Res<'w, HoverColorMaterial>>,
    selection_color_state: Option<Res<'w, SelectionColorOverrideState>>,
    selected_projection: Option<Res<'w, SelectedRenderableProjection>>,
    scene_index: Option<Res<'w, SceneAnchorIndex>>,
    counters: Option<ResMut<'w, crate::diagnostics::performance::RendererCounters>>,
}

#[derive(SystemParam)]
pub(super) struct EdgeSyncQueries<'w, 's> {
    sources: Query<'w, 's, SourceQueryItem<'static>, SourceFilter>,
    changed_sources: Query<
        'w,
        's,
        Entity,
        (
            SourceFilter,
            Or<(Added<Mesh3d>, Changed<Mesh3d>, AssetChanged<Mesh3d>)>,
        ),
    >,
    changed_visibility_or_bounds: Query<
        'w,
        's,
        Entity,
        (
            SourceFilter,
            With<Mesh3d>,
            Or<(
                Changed<Visibility>,
                Changed<InheritedVisibility>,
                Changed<ViewVisibility>,
                Changed<Transform>,
                Changed<GlobalTransform>,
                Changed<Aabb>,
            )>,
        ),
    >,
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            Ref<'static, GlobalTransform>,
            Option<Ref<'static, Transform>>,
            &'static Projection,
            Option<&'static Frustum>,
            Option<&'static VisibleEntities>,
        ),
        With<Camera3d>,
    >,
    parents: Query<
        'w,
        's,
        (Option<&'static ChildOf>, Option<&'static Visibility>),
        Without<EdgeOverlay>,
    >,
    added_selection: Query<'w, 's, (), Added<SelectionBaseMaterial>>,
    removed_selection: RemovedComponents<'w, 's, SelectionBaseMaterial>,
    source_children: Query<'w, 's, &'static Children, SourceFilter>,
    removed_meshes: RemovedComponents<'w, 's, Mesh3d>,
    mesh_asset_events: Option<MessageReader<'w, 's, AssetEvent<Mesh>>>,
    overlays: Query<'w, 's, PerEntityOverlayQueryItem<'static>, PerEntityOverlayFilter>,
    grouped_outlines: Query<'w, 's, GroupedOutlineQueryItem<'static>, GroupedOutlineFilter>,
}

struct PreparedSource<'a> {
    entity: Entity,
    source_mesh_id: AssetId<Mesh>,
    children: Option<&'a Children>,
    cached: Option<cache::CachedEdgeMesh>,
    pin_tier: EdgePinTier,
    priority_rank: u32,
    distance_rank: u32,
    world_aabb: Option<WorldAabb>,
    outline_groups: Vec<OutlineGroupKey>,
}

/// Synchronizes the independent edge pass on renderer-config, mesh, camera,
/// visibility, budget-scale, hover, or selection changes.
pub(super) fn sync_edge_overlays(
    mut res: EdgeSyncResources,
    mut queries: EdgeSyncQueries,
    mut commands: Commands,
) {
    let Some(material) = res.material.as_deref().cloned() else {
        return;
    };

    let mut any_asset_invalidated = false;
    if let Some(mut mesh_asset_events) = queries.mesh_asset_events {
        for event in mesh_asset_events.read() {
            match event {
                AssetEvent::Modified { id } => {
                    any_asset_invalidated |= res
                        .cache
                        .invalidate_asset(*id, AssetInvalidationKind::Modified);
                }
                AssetEvent::Removed { id } => {
                    any_asset_invalidated |= res
                        .cache
                        .invalidate_asset(*id, AssetInvalidationKind::Removed);
                }
                _ => {}
            }
        }
    }

    // Edge geometry is prepared in Update, before the PostUpdate clip commit.
    // Suppress it on either current intent or still-accepted volume state.
    let clip_active = res
        .clipping
        .as_ref()
        .is_some_and(|clip| clip.active_volumes())
        || res
            .section
            .as_ref()
            .is_some_and(|section| section.enabled && section.visible)
        || res.crop.as_ref().is_some_and(|crop| crop.enabled());

    let mode = if clip_active {
        EdgeOverlayMode::Disabled
    } else if res.toggles.renderer.edges {
        EdgeOverlayMode::Wireframe
    } else if res.toggles.renderer.feature_edges {
        EdgeOverlayMode::Feature {
            crease_angle_deg: res.toggles.renderer.feature_edge_crease_angle_deg,
        }
    } else {
        EdgeOverlayMode::Disabled
    };

    let enabled = mode != EdgeOverlayMode::Disabled;
    res.stats.enabled = enabled;
    res.stats.feature_edges_active = matches!(mode, EdgeOverlayMode::Feature { .. });

    let mut any_removed = false;
    for source in queries.removed_meshes.read() {
        let was_bound = res.cache.unbind_consumer(source);
        let had_segments = res.cache.entity_segments.remove(&source).is_some();
        let mut despawned_overlay = false;
        if let Ok(children) = queries.source_children.get(source) {
            for child in children {
                if queries.overlays.get(*child).is_ok() {
                    commands.entity(*child).despawn();
                    despawned_overlay = true;
                }
            }
        }
        if was_bound || had_segments || despawned_overlay {
            any_removed = true;
        }
    }

    let budget_active = matches!(mode, EdgeOverlayMode::Feature { .. })
        || (mode == EdgeOverlayMode::Wireframe
            && res.toggles.renderer.quality_policy == QualityPolicy::Adaptive);
    let raw_budget_scale = res
        .governor
        .as_deref()
        .map_or(1.0, |governor| governor.directives().edge_budget_scale);
    let effective_scale = if budget_active { raw_budget_scale } else { 1.0 };

    let hovered_anchor = res
        .hovered
        .as_deref()
        .and_then(|target| target.anchor.as_ref());
    let hover_root = hovered_anchor.and_then(|anchor| {
        res.scene_index
            .as_deref()
            .and_then(|index| index.resolve(anchor))
    });
    let projection_generation = res
        .selected_projection
        .as_deref()
        .map(SelectedRenderableProjection::generation);

    let mode_changed =
        res.cache.last_mode != Some(mode) || res.cache.last_budget_active != budget_active;
    let budget_scale_changed = (res.cache.last_budget_scale - effective_scale).abs() > f32::EPSILON;
    let hovered_changed = res.cache.last_hovered_anchor.as_ref() != hovered_anchor;
    let projection_changed = res.cache.last_projection_generation != projection_generation;
    let color_override_affected = res
        .selection_color_state
        .as_deref()
        .is_some_and(|state| state.last_affected_entities > 0);
    let selection_changed = !queries.added_selection.is_empty()
        || queries.removed_selection.read().count() > 0
        || projection_changed
        || color_override_affected;

    let active_cameras = if budget_active {
        collect_active_cameras(&queries.cameras)
    } else {
        ActiveCameraSet::default()
    };
    let camera_changed = budget_active
        && res.cache.last_camera_signature.as_ref() != Some(&active_cameras.signature);
    let visibility_or_bounds_changed =
        budget_active && !queries.changed_visibility_or_bounds.is_empty();

    let active_variant = match mode {
        EdgeOverlayMode::Disabled => None,
        EdgeOverlayMode::Wireframe => Some(EdgeCacheVariant::Wireframe),
        EdgeOverlayMode::Feature { crease_angle_deg } => {
            Some(EdgeCacheVariant::Feature { crease_angle_deg })
        }
    };

    if let Some(variant) = active_variant {
        if res.cache.active_variant != Some(variant) {
            res.cache.clear_variant();
            res.cache.active_variant = Some(variant);
        }

        let mesh_changed = !queries.changed_sources.is_empty();
        let pinning_changed = hovered_changed || selection_changed;
        let mut full_pass = mode_changed
            || any_removed
            || any_asset_invalidated
            || (budget_active
                && (budget_scale_changed
                    || pinning_changed
                    || camera_changed
                    || visibility_or_bounds_changed));

        let was_over_cap = budget_active
            && res.cache.last_total_requested_segments
                > res.cache.budget.effective_cap(effective_scale);

        if !full_pass && mesh_changed {
            let any_source_view_visible =
                queries
                    .sources
                    .iter()
                    .any(|(_, _, _, _, _, _, _, (_, _, view_vis, _))| {
                        view_vis.as_ref().is_some_and(|v| v.get())
                    });
            let mut incremental = Vec::new();
            for entity in &queries.changed_sources {
                let Ok((
                    entity,
                    mesh,
                    children,
                    selection_base,
                    prim_ref,
                    entity_material,
                    (local_aabb, global_transform, local_transform),
                    (visibility, inherited_visibility, view_visibility, has_no_cpu_culling),
                )) = queries.sources.get(entity)
                else {
                    continue;
                };
                let mesh_id = mesh.0.id();
                // Ignore deferred `AssetEvent::Added` notifications for meshes
                // already bound and cached on an earlier frame.
                if res.cache.entity_meshes.get(&entity) == Some(&mesh_id)
                    && res.cache.meshes.contains_key(&mesh_id)
                {
                    continue;
                }
                res.cache.bind_consumer(entity, mesh_id);

                let pin_tier = resolve_pin_tier(
                    entity,
                    prim_ref,
                    selection_base,
                    entity_material,
                    hover_root,
                    hovered_anchor,
                    res.hover_color_material.as_deref(),
                    res.selected_projection.as_deref(),
                    &queries.parents,
                );
                let visible = if budget_active {
                    let transform_changed = global_transform.as_ref().is_some_and(Ref::is_changed)
                        || local_transform.as_ref().is_some_and(Ref::is_changed);
                    qualify_entity_for_budget(
                        EntityVisibilityInputs {
                            entity,
                            mesh_id,
                            local_aabb,
                            global_transform,
                            local_transform,
                            visibility,
                            inherited_visibility,
                            view_visibility,
                            has_no_cpu_culling,
                            entity_added: mesh.is_added(),
                            transform_changed,
                            camera_changed,
                            any_source_view_visible,
                        },
                        &active_cameras,
                        &res.mesh_assets,
                        &queries.parents,
                    )
                    .visible
                } else {
                    true
                };

                let cached = if visible {
                    edge_mesh_handle(
                        mesh_id,
                        variant,
                        &mut res.mesh_assets,
                        &mut res.cache,
                        &mut res.stats,
                    )
                } else {
                    None
                };
                let new_counts = EdgeSegmentCounts::from_cached(cached.as_ref());
                let prev_counts = if visible {
                    res.cache
                        .entity_segments
                        .insert(entity, new_counts)
                        .unwrap_or_default()
                } else {
                    res.cache
                        .entity_segments
                        .remove(&entity)
                        .unwrap_or_default()
                };
                res.cache.last_total_requested_segments = res
                    .cache
                    .last_total_requested_segments
                    .saturating_sub(prev_counts.total)
                    .saturating_add(new_counts.total);
                incremental.push((
                    entity,
                    mesh_id,
                    children,
                    cached,
                    pin_tier,
                    prev_counts,
                    new_counts,
                ));
            }

            if !incremental.is_empty() {
                let needs_budget_reallocation = budget_active
                    && (was_over_cap
                        || res.cache.budget.is_in_pinned_fallback()
                        || res.cache.last_total_requested_segments
                            > res.cache.budget.effective_cap(effective_scale));

                if needs_budget_reallocation {
                    full_pass = true;
                } else {
                    res.cache.last_mode = Some(mode);
                    res.cache.last_budget_active = budget_active;
                    res.cache.last_budget_scale = effective_scale;
                    res.cache.last_hovered_anchor = hovered_anchor.cloned();
                    res.cache.last_projection_generation = projection_generation;
                    res.cache.last_camera_signature =
                        budget_active.then(|| active_cameras.signature.clone());

                    let fade_alpha = if budget_active {
                        res.cache.budget.fade_alpha_for_total(
                            res.cache.last_total_requested_segments,
                            effective_scale,
                        )
                    } else {
                        1.0
                    };
                    update_edge_material_alpha(&mut res.materials, &material.ordinary, fade_alpha);
                    update_edge_material_alpha(&mut res.materials, &material.pinned, 1.0);

                    for (
                        entity,
                        source_mesh_id,
                        children,
                        cached,
                        pin_tier,
                        prev_counts,
                        new_counts,
                    ) in incremental
                    {
                        res.stats.total_segments = res
                            .stats
                            .total_segments
                            .saturating_sub(prev_counts.total as u64)
                            .saturating_add(new_counts.total as u64);
                        res.stats.boundary_segments = res
                            .stats
                            .boundary_segments
                            .saturating_sub(prev_counts.boundary as u64)
                            .saturating_add(new_counts.boundary as u64);
                        res.stats.non_manifold_segments = res
                            .stats
                            .non_manifold_segments
                            .saturating_sub(prev_counts.non_manifold as u64)
                            .saturating_add(new_counts.non_manifold as u64);
                        res.stats.crease_segments = res
                            .stats
                            .crease_segments
                            .saturating_sub(prev_counts.crease as u64)
                            .saturating_add(new_counts.crease as u64);
                        let overlay_material = if budget_active && pin_tier.is_pinned() {
                            &material.pinned
                        } else {
                            &material.ordinary
                        };
                        apply_one_edge_overlay(
                            &mut commands,
                            entity,
                            source_mesh_id,
                            children,
                            cached.map(|entry| entry.handle),
                            &res.mesh_assets,
                            overlay_material,
                            &mut queries.overlays,
                        );
                    }
                    hide_grouped_outline_entity(&mut res.cache, &mut queries.grouped_outlines);
                    res.stats.grouped_outline_fallback = false;
                }
            }
        }

        if full_pass {
            res.cache.last_mode = Some(mode);
            res.cache.last_budget_active = budget_active;
            res.cache.last_budget_scale = effective_scale;
            res.cache.last_hovered_anchor = hovered_anchor.cloned();
            res.cache.last_projection_generation = projection_generation;
            res.cache.last_camera_signature =
                budget_active.then(|| active_cameras.signature.clone());
            res.cache.entity_segments.clear();

            let mut live_entities = HashSet::new();
            let mut any_source_view_visible = false;
            for (entity, mesh, _, _, _, _, _, (_, _, view_vis, _)) in &queries.sources {
                live_entities.insert(entity);
                res.cache.bind_consumer(entity, mesh.0.id());
                if view_vis.as_ref().is_some_and(|v| v.get()) {
                    any_source_view_visible = true;
                }
            }
            res.cache.reconcile_consumers(&live_entities);

            // Despawn any orphaned per-entity overlays whose parent lost USD source markers.
            for (overlay_entity, _, _, _, _, parent) in &queries.overlays {
                if let Some(parent) = parent
                    && !live_entities.contains(&parent.0)
                {
                    commands.entity(overlay_entity).despawn();
                }
            }

            let mut prepared = Vec::new();
            let mut total_requested_segments = 0usize;
            for (
                entity,
                mesh,
                children,
                selection_base,
                prim_ref,
                entity_material,
                (local_aabb, global_transform, local_transform),
                (visibility, inherited_visibility, view_visibility, has_no_cpu_culling),
            ) in &queries.sources
            {
                let mesh_id = mesh.0.id();
                let pin_tier = resolve_pin_tier(
                    entity,
                    prim_ref,
                    selection_base,
                    entity_material,
                    hover_root,
                    hovered_anchor,
                    res.hover_color_material.as_deref(),
                    res.selected_projection.as_deref(),
                    &queries.parents,
                );

                let (priority_rank, distance_rank, world_aabb) = if budget_active {
                    let transform_changed = global_transform.as_ref().is_some_and(Ref::is_changed)
                        || local_transform.as_ref().is_some_and(Ref::is_changed);
                    let qual = qualify_entity_for_budget(
                        EntityVisibilityInputs {
                            entity,
                            mesh_id,
                            local_aabb,
                            global_transform,
                            local_transform,
                            visibility,
                            inherited_visibility,
                            view_visibility,
                            has_no_cpu_culling,
                            entity_added: mesh.is_added(),
                            transform_changed,
                            camera_changed,
                            any_source_view_visible,
                        },
                        &active_cameras,
                        &res.mesh_assets,
                        &queries.parents,
                    );
                    if !qual.visible {
                        apply_one_edge_overlay(
                            &mut commands,
                            entity,
                            mesh_id,
                            children,
                            None,
                            &res.mesh_assets,
                            &material.ordinary,
                            &mut queries.overlays,
                        );
                        continue;
                    }
                    (qual.priority_rank, qual.distance_rank, qual.world_aabb)
                } else {
                    (0, 0, None)
                };

                let cached = edge_mesh_handle(
                    mesh_id,
                    variant,
                    &mut res.mesh_assets,
                    &mut res.cache,
                    &mut res.stats,
                );
                let counts = EdgeSegmentCounts::from_cached(cached.as_ref());
                res.cache.entity_segments.insert(entity, counts);
                total_requested_segments = total_requested_segments.saturating_add(counts.total);

                let outline_groups = if budget_active && pin_tier.is_pinned() {
                    resolve_outline_groups(
                        entity,
                        pin_tier,
                        res.selected_projection.as_deref(),
                        hovered_anchor,
                        prim_ref,
                    )
                } else {
                    Vec::new()
                };

                prepared.push(PreparedSource {
                    entity,
                    source_mesh_id: mesh_id,
                    children,
                    cached,
                    pin_tier,
                    priority_rank,
                    distance_rank,
                    world_aabb,
                    outline_groups,
                });
            }
            res.cache.last_total_requested_segments = total_requested_segments;

            let (
                admitted,
                overflow_pinned,
                fade_alpha,
                wants_grouped_fallback,
                reserved_outline_segments,
                collapse_grouped_outline,
            ) = if budget_active {
                let mut distinct_pinned_groups: HashSet<&OutlineGroupKey> = HashSet::new();
                for item in &prepared {
                    if item.pin_tier.is_pinned()
                        && item.cached.as_ref().is_some_and(|c| c.segment_count > 0)
                    {
                        distinct_pinned_groups.extend(item.outline_groups.iter());
                    }
                }
                let candidates: Vec<EdgeOverlayCandidate> = prepared
                    .iter()
                    .map(|item| EdgeOverlayCandidate {
                        stable_order: item.entity.to_bits(),
                        pin_tier: item.pin_tier,
                        priority_rank: item.priority_rank,
                        distance_rank: item.distance_rank,
                        segment_count: item.cached.as_ref().map_or(0, |entry| entry.segment_count),
                    })
                    .collect();

                let allocation = res.cache.budget.allocate(
                    &candidates,
                    effective_scale,
                    distinct_pinned_groups.len(),
                );
                if allocation.grouped_outline_fallback {
                    bevy::log::debug!(
                        "edge segment budget entered grouped-outline fallback: requested={} pinned={} allocated={}",
                        allocation.total_requested_segments,
                        allocation.pinned_requested_segments,
                        allocation.allocated_segments
                    );
                }
                (
                    allocation
                        .admitted_indices
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    allocation.overflow_pinned_indices,
                    allocation.fade_alpha,
                    allocation.grouped_outline_fallback,
                    allocation.reserved_outline_segments,
                    allocation.collapse_grouped_outline_to_aggregate,
                )
            } else {
                // Wireframe under Fixed quality policy bypasses budget truncation,
                // dimming, and grouped-outline fallback completely.
                (
                    (0..prepared.len()).collect(),
                    Vec::new(),
                    1.0,
                    false,
                    0,
                    false,
                )
            };

            let mut total_segments = 0u64;
            let mut boundary_segments = 0u64;
            let mut non_manifold_segments = 0u64;
            let mut crease_segments = 0u64;

            update_edge_material_alpha(&mut res.materials, &material.ordinary, fade_alpha);
            update_edge_material_alpha(&mut res.materials, &material.pinned, 1.0);

            for (idx, item) in prepared.iter().enumerate() {
                let edge_handle = if admitted.contains(&idx) {
                    if let Some(entry) = item.cached.as_ref() {
                        total_segments = total_segments.saturating_add(entry.segment_count as u64);
                        boundary_segments =
                            boundary_segments.saturating_add(entry.boundary_count as u64);
                        non_manifold_segments =
                            non_manifold_segments.saturating_add(entry.non_manifold_count as u64);
                        crease_segments = crease_segments.saturating_add(entry.crease_count as u64);
                        Some(entry.handle.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let overlay_material = if budget_active && item.pin_tier.is_pinned() {
                    &material.pinned
                } else {
                    &material.ordinary
                };
                apply_one_edge_overlay(
                    &mut commands,
                    item.entity,
                    item.source_mesh_id,
                    item.children,
                    edge_handle,
                    &res.mesh_assets,
                    overlay_material,
                    &mut queries.overlays,
                );
            }

            let grouped_segments = if wants_grouped_fallback {
                let boxes = collect_grouped_outline_boxes(
                    overflow_pinned.iter().map(|&idx| {
                        let item = &prepared[idx];
                        (item.outline_groups.as_slice(), item.world_aabb)
                    }),
                    collapse_grouped_outline,
                    reserved_outline_segments,
                );
                sync_grouped_outline_entity(
                    &mut commands,
                    &boxes,
                    &mut res.mesh_assets,
                    &material.pinned,
                    &mut res.cache,
                    &mut queries.grouped_outlines,
                )
            } else {
                hide_grouped_outline_entity(&mut res.cache, &mut queries.grouped_outlines);
                0
            };

            res.stats.total_segments = total_segments.saturating_add(grouped_segments);
            res.stats.boundary_segments = boundary_segments;
            res.stats.non_manifold_segments = non_manifold_segments;
            res.stats.crease_segments = crease_segments;
            res.stats.grouped_outline_fallback = grouped_segments > 0;
        }
    } else if mode_changed {
        res.cache.last_mode = Some(mode);
        res.cache.last_budget_active = budget_active;
        res.cache.last_budget_scale = effective_scale;
        res.cache.last_hovered_anchor = hovered_anchor.cloned();
        res.cache.last_projection_generation = projection_generation;
        res.cache.last_camera_signature = None;
        res.cache.entity_segments.clear();
        res.cache.last_total_requested_segments = 0;

        for (_, _, _, _, mut visibility, _) in &mut queries.overlays {
            set_edge_visibility(&mut visibility, Visibility::Hidden);
        }
        hide_grouped_outline_entity(&mut res.cache, &mut queries.grouped_outlines);

        res.stats.total_segments = 0;
        res.stats.boundary_segments = 0;
        res.stats.non_manifold_segments = 0;
        res.stats.crease_segments = 0;
        res.stats.grouped_outline_fallback = false;
    }

    res.stats.cached_meshes = res
        .cache
        .meshes
        .values()
        .filter(|entry| entry.is_some())
        .count() as u64;
    if let Some(ref mut counters) = res.counters
        && counters.configuration_edges_enabled != res.stats.enabled
    {
        counters.configuration_edges_enabled = res.stats.enabled;
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_pin_tier(
    entity: Entity,
    prim_ref: Option<&UsdPrimRef>,
    selection_base: Option<&SelectionBaseMaterial>,
    entity_material: Option<&MeshMaterial3d<StandardMaterial>>,
    hover_root: Option<Entity>,
    hovered_anchor: Option<&SceneAnchor>,
    hover_color_material: Option<&HoverColorMaterial>,
    selected_projection: Option<&SelectedRenderableProjection>,
    parents: &Query<(Option<&ChildOf>, Option<&Visibility>), Without<EdgeOverlay>>,
) -> EdgePinTier {
    let hovered_by_path = hovered_anchor.is_some_and(|anchor| {
        prim_ref.is_some_and(|prim| is_prim_path_match(&prim.path, &anchor.prim_path))
    });
    let hovered_by_root = hover_root.is_some_and(|root| is_descendant_of(entity, root, parents));
    let hovered_by_material = hover_color_material
        .is_some_and(|hover_mat| entity_material.is_some_and(|mat| mat.0 == hover_mat.0));
    let in_selected_projection =
        selected_projection.is_some_and(|proj| proj.renderables().contains(&entity));
    let hovered_by_color_override = selection_base.is_some()
        && hovered_anchor.is_some()
        && selected_projection.is_some_and(|proj| proj.generation() > 0 && !in_selected_projection);

    if hovered_by_path || hovered_by_root || hovered_by_material || hovered_by_color_override {
        EdgePinTier::Hovered
    } else if in_selected_projection || selection_base.is_some() {
        EdgePinTier::Selected
    } else {
        EdgePinTier::Ordinary
    }
}

fn update_edge_material_alpha(
    materials: &mut Assets<StandardMaterial>,
    handle: &Handle<StandardMaterial>,
    fade_alpha: f32,
) {
    let Some(mut material) = materials.get_mut(handle) else {
        return;
    };
    let desired_alpha = (BASE_EDGE_OVERLAY_ALPHA * fade_alpha).clamp(0.1, 1.0);
    let current = material.base_color.to_srgba();
    if (current.alpha - desired_alpha).abs() > 1.0e-3 {
        material.base_color = Color::srgba(current.red, current.green, current.blue, desired_alpha);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_one_edge_overlay(
    commands: &mut Commands,
    source: Entity,
    source_mesh_id: AssetId<Mesh>,
    children: Option<&Children>,
    edge_handle: Option<Handle<Mesh>>,
    mesh_assets: &Assets<Mesh>,
    material: &Handle<StandardMaterial>,
    overlays: &mut Query<PerEntityOverlayQueryItem<'static>, PerEntityOverlayFilter>,
) {
    let existing_child =
        children.and_then(|children| children.iter().find(|child| overlays.get(*child).is_ok()));

    if mesh_assets.get(source_mesh_id).is_none() {
        if let Some(child) = existing_child
            && let Ok((_, _, _, _, mut visibility, _)) = overlays.get_mut(child)
        {
            set_edge_visibility(&mut visibility, Visibility::Hidden);
        }
        return;
    }

    if let Some(child) = existing_child {
        let Ok((_, mut overlay, mut edge_mesh, mut edge_material, mut visibility, _)) =
            overlays.get_mut(child)
        else {
            return;
        };

        if overlay.source_mesh != source_mesh_id {
            overlay.source_mesh = source_mesh_id;
        }
        if edge_material.0 != *material {
            edge_material.0 = material.clone();
        }
        if let Some(edge_handle) = edge_handle {
            if edge_mesh.0 != edge_handle {
                edge_mesh.0 = edge_handle;
            }
            set_edge_visibility(&mut visibility, Visibility::Inherited);
        } else {
            set_edge_visibility(&mut visibility, Visibility::Hidden);
        }
        return;
    }

    let Some(edge_handle) = edge_handle else {
        return;
    };

    commands.entity(source).with_children(|parent| {
        parent.spawn((
            EdgeOverlay::new(source_mesh_id),
            Mesh3d(edge_handle),
            MeshMaterial3d(material.clone()),
            bevy::pbr::wireframe::NoWireframe,
            Visibility::Inherited,
        ));
    });
}

fn set_edge_visibility(visibility: &mut Visibility, desired: Visibility) {
    if *visibility != desired {
        *visibility = desired;
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/rendering/presentation/edge_cache_tests.rs"]
mod tests;
