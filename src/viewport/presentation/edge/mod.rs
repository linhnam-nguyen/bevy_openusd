use std::collections::{HashMap, HashSet};

use bevy::asset::prelude::AssetChanged;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::UsdPrimRef;
use usd_bevy::route::instancer::UsdPrototypePart;
use viewport_protocol::QualityPolicy;

use super::DisplayToggles;
use crate::viewport::navigation::selection::{HoveredTarget, SelectionBaseMaterial};
use crate::viewport::rendering::governor::ViewQualityGovernor;

pub(super) mod feature_edges;
pub(super) mod mesh;

pub(super) use feature_edges::EdgeSegmentBudget;
use feature_edges::{EdgeOverlayCandidate, extract_feature_edges};

const BASE_EDGE_OVERLAY_ALPHA: f32 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EdgeCacheVariant {
    Wireframe,
    Feature { crease_angle_deg: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeOverlayMode {
    Disabled,
    Wireframe,
    Feature { crease_angle_deg: u8 },
}

#[derive(Debug, Clone)]
struct CachedEdgeMesh {
    handle: Handle<Mesh>,
    segment_count: usize,
    boundary_count: usize,
    non_manifold_count: usize,
    crease_count: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct EdgeSegmentCounts {
    total: usize,
    boundary: usize,
    non_manifold: usize,
    crease: usize,
}

impl EdgeSegmentCounts {
    fn from_cached(cached: Option<&CachedEdgeMesh>) -> Self {
        match cached {
            Some(entry) => Self {
                total: entry.segment_count,
                boundary: entry.boundary_count,
                non_manifold: entry.non_manifold_count,
                crease: entry.crease_count,
            },
            None => Self::default(),
        }
    }
}

/// Cached edge geometry and its shared presentation material.
///
/// Stores entries for at most one active [`EdgeCacheVariant`] at a time so
/// switching modes or crease angles evicts stale variants immediately and
/// per-mesh invalidation stays O(1). Negative extractions are cached as `None`
/// so smooth or non-triangle meshes are not re-extracted on hover/selection.
#[derive(Resource, Debug)]
pub(super) struct EdgeOverlayCache {
    active_variant: Option<EdgeCacheVariant>,
    meshes: HashMap<AssetId<Mesh>, Option<CachedEdgeMesh>>,
    entity_segments: HashMap<Entity, EdgeSegmentCounts>,
    last_total_requested_segments: usize,
    last_mode: Option<EdgeOverlayMode>,
    last_budget_active: bool,
    last_budget_scale: f32,
    last_hovered_prim: Option<String>,
    pub(super) budget: EdgeSegmentBudget,
}

impl Default for EdgeOverlayCache {
    fn default() -> Self {
        Self {
            active_variant: None,
            meshes: HashMap::new(),
            entity_segments: HashMap::new(),
            last_total_requested_segments: 0,
            last_mode: None,
            last_budget_active: false,
            last_budget_scale: 1.0,
            last_hovered_prim: None,
            budget: EdgeSegmentBudget::default(),
        }
    }
}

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

#[derive(Resource, Debug, Clone)]
pub(super) struct EdgeOverlayMaterial(pub(super) Handle<StandardMaterial>);

/// Marks a child entity as the cached edge pass for one USD mesh entity.
#[derive(Component, Debug)]
pub(crate) struct EdgeOverlay {
    source_mesh: AssetId<Mesh>,
}

pub(super) fn init_edge_overlay_material(
    mut commands: Commands,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing: Option<Res<EdgeOverlayMaterial>>,
) {
    if existing.is_some() {
        return;
    }

    commands.insert_resource(EdgeOverlayMaterial(materials.add(StandardMaterial {
        base_color: Color::srgba(0.12, 0.80, 1.0, BASE_EDGE_OVERLAY_ALPHA),
        unlit: true,
        alpha_mode: AlphaMode::Blend,
        cull_mode: None,
        // Metal rejects depth bias for the generated LineList topology.
        depth_bias: 0.0,
        ..default()
    })));
}

/// Synchronizes the independent edge pass only on a renderer-config, mesh,
/// budget-scale, hover, or selection change. The source USD entity owns the
/// transform; the child owns only the cached line-list geometry and material.
#[allow(clippy::too_many_arguments)]
pub(super) fn sync_edge_overlays(
    toggles: Res<DisplayToggles>,
    clipping: Option<Res<crate::viewport::navigation::section_box::SectionClipProjectionState>>,
    volumes: (
        Option<Res<crate::viewport::navigation::section_box::SectionBoxState>>,
        Option<Res<crate::viewport::navigation::section_box::crop::ViewportCrop>>,
    ),
    mut mesh_assets: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    material: Option<Res<EdgeOverlayMaterial>>,
    mut cache: ResMut<EdgeOverlayCache>,
    mut stats: ResMut<EdgeOverlayStats>,
    policy_and_telemetry: (
        Option<Res<ViewQualityGovernor>>,
        Option<Res<HoveredTarget>>,
        Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
    ),
    mut commands: Commands,
    sources: Query<
        (
            Entity,
            &Mesh3d,
            Option<&Children>,
            Option<&SelectionBaseMaterial>,
            Option<&UsdPrimRef>,
        ),
        Or<(With<UsdPrimRef>, With<UsdPrototypePart>)>,
    >,
    changed_sources: Query<
        Entity,
        (
            Or<(With<UsdPrimRef>, With<UsdPrototypePart>)>,
            Or<(Added<Mesh3d>, Changed<Mesh3d>, AssetChanged<Mesh3d>)>,
        ),
    >,
    selection_delta: (
        Query<(), Added<SelectionBaseMaterial>>,
        RemovedComponents<SelectionBaseMaterial>,
    ),
    removal_context: (
        Query<&Children, Or<(With<UsdPrimRef>, With<UsdPrototypePart>)>>,
        RemovedComponents<Mesh3d>,
        Option<MessageReader<AssetEvent<Mesh>>>,
    ),
    mut overlays: Query<
        (Entity, &mut EdgeOverlay, &mut Mesh3d, &mut Visibility),
        (Without<UsdPrimRef>, Without<UsdPrototypePart>),
    >,
) {
    let Some(material) = material else {
        return;
    };

    let (governor, hovered, mut counters) = policy_and_telemetry;
    let (section, crop) = volumes;
    let (added_selection, mut removed_selection) = selection_delta;
    let (source_children, mut removed_meshes, mesh_asset_events) = removal_context;

    if let Some(mut mesh_asset_events) = mesh_asset_events {
        for event in mesh_asset_events.read() {
            if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = event {
                cache.meshes.remove(id);
            }
        }
    }

    // Edge geometry is prepared in Update, before the PostUpdate clip commit.
    // Suppress it on either current intent or still-accepted volume state.
    let clip_active = clipping.as_ref().is_some_and(|clip| clip.active_volumes())
        || section
            .as_ref()
            .is_some_and(|section| section.enabled && section.visible)
        || crop.as_ref().is_some_and(|crop| crop.enabled());

    let mode = if clip_active {
        EdgeOverlayMode::Disabled
    } else if toggles.renderer.edges {
        EdgeOverlayMode::Wireframe
    } else if toggles.renderer.feature_edges {
        EdgeOverlayMode::Feature {
            crease_angle_deg: toggles.renderer.feature_edge_crease_angle_deg,
        }
    } else {
        EdgeOverlayMode::Disabled
    };

    let enabled = mode != EdgeOverlayMode::Disabled;
    stats.enabled = enabled;
    stats.feature_edges_active = matches!(mode, EdgeOverlayMode::Feature { .. });

    let mut any_removed = false;
    for source in removed_meshes.read() {
        any_removed = true;
        cache.entity_segments.remove(&source);
        let Ok(children) = source_children.get(source) else {
            continue;
        };
        for child in children {
            if let Ok((_, overlay, _, _)) = overlays.get(*child) {
                let dead_mesh = overlay.source_mesh;
                cache.meshes.remove(&dead_mesh);
                commands.entity(*child).despawn();
            }
        }
    }

    let budget_active = matches!(mode, EdgeOverlayMode::Feature { .. })
        || (mode == EdgeOverlayMode::Wireframe
            && toggles.renderer.quality_policy == QualityPolicy::Adaptive);
    let raw_budget_scale = governor
        .as_deref()
        .map_or(1.0, ViewQualityGovernor::edge_budget_scale);
    let effective_scale = if budget_active { raw_budget_scale } else { 1.0 };

    let hovered_prim_path = hovered
        .as_deref()
        .and_then(|target| target.anchor.as_ref())
        .map(|anchor| anchor.prim_path.as_str());

    let mode_changed = cache.last_mode != Some(mode) || cache.last_budget_active != budget_active;
    let budget_scale_changed = (cache.last_budget_scale - effective_scale).abs() > f32::EPSILON;
    let hovered_changed = cache.last_hovered_prim.as_deref() != hovered_prim_path;
    let selection_changed = !added_selection.is_empty() || removed_selection.read().count() > 0;

    let active_variant = match mode {
        EdgeOverlayMode::Disabled => None,
        EdgeOverlayMode::Wireframe => Some(EdgeCacheVariant::Wireframe),
        EdgeOverlayMode::Feature { crease_angle_deg } => {
            Some(EdgeCacheVariant::Feature { crease_angle_deg })
        }
    };

    if let Some(variant) = active_variant {
        if cache.active_variant != Some(variant) {
            cache.meshes.clear();
            cache.active_variant = Some(variant);
        }

        let mesh_changed = !changed_sources.is_empty();
        let pinning_changed = hovered_changed || selection_changed;
        let mut full_pass = mode_changed || any_removed || (budget_active && budget_scale_changed);

        if !full_pass && mesh_changed && (!budget_active || !pinning_changed) {
            let mut incremental = Vec::new();
            for entity in &changed_sources {
                let Ok((entity, mesh, children, _, _)) = sources.get(entity) else {
                    continue;
                };
                let cached = edge_mesh_handle(
                    mesh.0.id(),
                    variant,
                    &mut mesh_assets,
                    &mut cache,
                    &mut stats,
                );
                let new_counts = EdgeSegmentCounts::from_cached(cached.as_ref());
                let prev_counts = cache
                    .entity_segments
                    .insert(entity, new_counts)
                    .unwrap_or_default();
                cache.last_total_requested_segments = cache
                    .last_total_requested_segments
                    .saturating_sub(prev_counts.total)
                    .saturating_add(new_counts.total);
                incremental.push((
                    entity,
                    mesh.0.id(),
                    children,
                    cached,
                    prev_counts,
                    new_counts,
                ));
            }

            let needs_budget_reallocation = budget_active
                && (cache.budget.is_in_fallback()
                    || cache.last_total_requested_segments
                        > cache.budget.effective_cap(effective_scale));

            if needs_budget_reallocation {
                full_pass = true;
            } else {
                cache.last_mode = Some(mode);
                cache.last_budget_active = budget_active;
                cache.last_budget_scale = effective_scale;
                cache.last_hovered_prim = hovered_prim_path.map(str::to_owned);

                let fade_alpha = if budget_active {
                    cache
                        .budget
                        .fade_alpha_for_total(cache.last_total_requested_segments, effective_scale)
                } else {
                    1.0
                };
                update_edge_material_alpha(&mut materials, &material.0, fade_alpha);

                for (entity, source_mesh_id, children, cached, prev_counts, new_counts) in
                    incremental
                {
                    stats.total_segments = stats
                        .total_segments
                        .saturating_sub(prev_counts.total as u64)
                        .saturating_add(new_counts.total as u64);
                    stats.boundary_segments = stats
                        .boundary_segments
                        .saturating_sub(prev_counts.boundary as u64)
                        .saturating_add(new_counts.boundary as u64);
                    stats.non_manifold_segments = stats
                        .non_manifold_segments
                        .saturating_sub(prev_counts.non_manifold as u64)
                        .saturating_add(new_counts.non_manifold as u64);
                    stats.crease_segments = stats
                        .crease_segments
                        .saturating_sub(prev_counts.crease as u64)
                        .saturating_add(new_counts.crease as u64);
                    apply_one_edge_overlay(
                        &mut commands,
                        entity,
                        source_mesh_id,
                        children,
                        cached.map(|entry| entry.handle),
                        &mesh_assets,
                        &material.0,
                        &mut cache,
                        &mut overlays,
                    );
                }
                stats.grouped_outline_fallback = false;
            }
        } else if !full_pass && !mesh_changed && budget_active && pinning_changed {
            cache.last_hovered_prim = hovered_prim_path.map(str::to_owned);
            if cache.budget.is_in_fallback()
                || cache.last_total_requested_segments > cache.budget.effective_cap(effective_scale)
            {
                full_pass = true;
            }
        } else if !full_pass && mesh_changed {
            // Both source meshes and pinning state changed in the same frame under budget.
            full_pass = true;
        }

        if full_pass {
            cache.last_mode = Some(mode);
            cache.last_budget_active = budget_active;
            cache.last_budget_scale = effective_scale;
            cache.last_hovered_prim = hovered_prim_path.map(str::to_owned);
            cache.entity_segments.clear();

            let mut prepared = Vec::new();
            let mut total_requested_segments = 0usize;
            for (entity, mesh, children, selection_base, prim_ref) in &sources {
                let cached = edge_mesh_handle(
                    mesh.0.id(),
                    variant,
                    &mut mesh_assets,
                    &mut cache,
                    &mut stats,
                );
                let counts = EdgeSegmentCounts::from_cached(cached.as_ref());
                cache.entity_segments.insert(entity, counts);
                total_requested_segments = total_requested_segments.saturating_add(counts.total);

                let is_hovered = hovered_prim_path
                    .is_some_and(|path| prim_ref.is_some_and(|prim| prim.path == path));
                let pinned = selection_base.is_some() || is_hovered;
                prepared.push((entity, mesh.0.id(), children, cached, pinned));
            }
            cache.last_total_requested_segments = total_requested_segments;

            let (admitted, fade_alpha, grouped_fallback) = if budget_active {
                let candidates: Vec<EdgeOverlayCandidate> = prepared
                    .iter()
                    .map(|(entity, _, _, cached, pinned)| EdgeOverlayCandidate {
                        stable_order: entity.to_bits(),
                        pinned: *pinned,
                        priority_rank: 0,
                        segment_count: cached.as_ref().map_or(0, |entry| entry.segment_count),
                    })
                    .collect();

                let allocation = cache.budget.allocate(&candidates, effective_scale);
                if allocation.grouped_outline_fallback {
                    bevy::log::debug!(
                        "edge segment budget entered grouped-outline fallback: requested={} allocated={}",
                        allocation.total_requested_segments,
                        allocation.allocated_segments
                    );
                }
                (
                    allocation
                        .admitted_indices
                        .into_iter()
                        .collect::<HashSet<_>>(),
                    allocation.fade_alpha,
                    allocation.grouped_outline_fallback,
                )
            } else {
                // Wireframe under Fixed quality policy bypasses budget truncation
                // and dimming so explicit wireframe mode stays unchanged.
                ((0..prepared.len()).collect(), 1.0, false)
            };

            let mut total_segments = 0u64;
            let mut boundary_segments = 0u64;
            let mut non_manifold_segments = 0u64;
            let mut crease_segments = 0u64;

            update_edge_material_alpha(&mut materials, &material.0, fade_alpha);

            for (idx, (entity, source_mesh_id, children, cached, _)) in
                prepared.into_iter().enumerate()
            {
                let edge_handle = if admitted.contains(&idx) {
                    if let Some(entry) = cached {
                        total_segments = total_segments.saturating_add(entry.segment_count as u64);
                        boundary_segments =
                            boundary_segments.saturating_add(entry.boundary_count as u64);
                        non_manifold_segments =
                            non_manifold_segments.saturating_add(entry.non_manifold_count as u64);
                        crease_segments = crease_segments.saturating_add(entry.crease_count as u64);
                        Some(entry.handle)
                    } else {
                        None
                    }
                } else {
                    None
                };
                apply_one_edge_overlay(
                    &mut commands,
                    entity,
                    source_mesh_id,
                    children,
                    edge_handle,
                    &mesh_assets,
                    &material.0,
                    &mut cache,
                    &mut overlays,
                );
            }

            stats.total_segments = total_segments;
            stats.boundary_segments = boundary_segments;
            stats.non_manifold_segments = non_manifold_segments;
            stats.crease_segments = crease_segments;
            stats.grouped_outline_fallback = grouped_fallback;
        }
    } else if mode_changed {
        cache.last_mode = Some(mode);
        cache.last_budget_active = budget_active;
        cache.last_budget_scale = effective_scale;
        cache.last_hovered_prim = hovered_prim_path.map(str::to_owned);
        cache.entity_segments.clear();
        cache.last_total_requested_segments = 0;

        for (_, _, _, mut visibility) in &mut overlays {
            set_edge_visibility(&mut visibility, false);
        }

        stats.total_segments = 0;
        stats.boundary_segments = 0;
        stats.non_manifold_segments = 0;
        stats.crease_segments = 0;
        stats.grouped_outline_fallback = false;
    }

    stats.cached_meshes = cache
        .meshes
        .values()
        .filter(|entry| entry.is_some())
        .count() as u64;
    if let Some(ref mut counters) = counters
        && counters.configuration_edges_enabled != stats.enabled
    {
        counters.configuration_edges_enabled = stats.enabled;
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
    cache: &mut EdgeOverlayCache,
    overlays: &mut Query<
        (Entity, &mut EdgeOverlay, &mut Mesh3d, &mut Visibility),
        (Without<UsdPrimRef>, Without<UsdPrototypePart>),
    >,
) {
    let existing_child =
        children.and_then(|children| children.iter().find(|child| overlays.get(*child).is_ok()));

    if mesh_assets.get(source_mesh_id).is_none() {
        if let Some(child) = existing_child
            && let Ok((_, _, _, mut visibility)) = overlays.get_mut(child)
        {
            set_edge_visibility(&mut visibility, false);
        }
        return;
    }

    if let Some(child) = existing_child {
        let Ok((_, mut overlay, mut edge_mesh, mut visibility)) = overlays.get_mut(child) else {
            return;
        };

        if overlay.source_mesh != source_mesh_id {
            let old = overlay.source_mesh;
            cache.meshes.remove(&old);
            overlay.source_mesh = source_mesh_id;
        }
        if let Some(edge_handle) = edge_handle {
            if edge_mesh.0 != edge_handle {
                edge_mesh.0 = edge_handle;
            }
            set_edge_visibility(&mut visibility, true);
        } else {
            set_edge_visibility(&mut visibility, false);
        }
        return;
    }

    let Some(edge_handle) = edge_handle else {
        return;
    };

    commands.entity(source).with_children(|parent| {
        parent.spawn((
            EdgeOverlay {
                source_mesh: source_mesh_id,
            },
            Mesh3d(edge_handle),
            MeshMaterial3d(material.clone()),
            bevy::pbr::wireframe::NoWireframe,
            Visibility::Inherited,
        ));
    });
}

fn set_edge_visibility(visibility: &mut Visibility, visible: bool) {
    let desired = if visible {
        Visibility::Inherited
    } else {
        Visibility::Hidden
    };
    if *visibility != desired {
        *visibility = desired;
    }
}

fn edge_mesh_handle(
    source_mesh_id: AssetId<Mesh>,
    variant: EdgeCacheVariant,
    mesh_assets: &mut Assets<Mesh>,
    cache: &mut EdgeOverlayCache,
    stats: &mut EdgeOverlayStats,
) -> Option<CachedEdgeMesh> {
    if let Some(cached) = cache.meshes.get(&source_mesh_id) {
        return cached.clone();
    }

    let extracted = {
        let source_mesh = mesh_assets.get(source_mesh_id)?;
        match variant {
            EdgeCacheVariant::Wireframe => mesh::build_edge_mesh(source_mesh).map(|built| {
                let segment_count = built.indices().map_or(0, |indices| indices.len() / 2);
                (built, segment_count, 0, 0, 0)
            }),
            EdgeCacheVariant::Feature { crease_angle_deg } => {
                extract_feature_edges(source_mesh, crease_angle_deg).map(|extracted| {
                    let segment_count = extracted.segments.len();
                    (
                        extracted.mesh,
                        segment_count,
                        extracted.boundary_count,
                        extracted.non_manifold_count,
                        extracted.crease_count,
                    )
                })
            }
        }
    };

    let Some((edge_mesh, segment_count, boundary_count, non_manifold_count, crease_count)) =
        extracted
    else {
        cache.meshes.insert(source_mesh_id, None);
        return None;
    };

    let handle = mesh_assets.add(edge_mesh);
    let entry = CachedEdgeMesh {
        handle,
        segment_count,
        boundary_count,
        non_manifold_count,
        crease_count,
    };
    cache.meshes.insert(source_mesh_id, Some(entry.clone()));
    stats.mesh_builds += 1;
    Some(entry)
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/rendering/presentation/edge_cache_tests.rs"]
mod tests;
