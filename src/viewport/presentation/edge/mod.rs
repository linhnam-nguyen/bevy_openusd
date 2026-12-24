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

/// Cached edge geometry and its shared presentation material.
#[derive(Resource, Debug)]
pub(super) struct EdgeOverlayCache {
    meshes: HashMap<(AssetId<Mesh>, EdgeCacheVariant), CachedEdgeMesh>,
    last_mode: Option<EdgeOverlayMode>,
    last_budget_active: bool,
    last_budget_scale: f32,
    last_hovered_prim: Option<String>,
    pub(super) budget: EdgeSegmentBudget,
}

impl Default for EdgeOverlayCache {
    fn default() -> Self {
        Self {
            meshes: HashMap::new(),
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
        (),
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
    let (source_children, mut removed_meshes) = removal_context;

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
        let Ok(children) = source_children.get(source) else {
            continue;
        };
        for child in children {
            if let Ok((_, overlay, _, _)) = overlays.get(*child) {
                let dead_mesh = overlay.source_mesh;
                cache.meshes.retain(|(id, _), _| *id != dead_mesh);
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

    let needs_sync = mode_changed
        || any_removed
        || !changed_sources.is_empty()
        || (enabled
            && budget_active
            && (budget_scale_changed || hovered_changed || selection_changed));

    if needs_sync {
        cache.last_mode = Some(mode);
        cache.last_budget_active = budget_active;
        cache.last_budget_scale = effective_scale;
        cache.last_hovered_prim = hovered_prim_path.map(str::to_owned);

        let mut prepared = Vec::new();
        for (entity, mesh, children, selection_base, prim_ref) in &sources {
            let cached = match mode {
                EdgeOverlayMode::Disabled => None,
                EdgeOverlayMode::Wireframe => edge_mesh_handle(
                    mesh.0.id(),
                    EdgeCacheVariant::Wireframe,
                    &mut mesh_assets,
                    &mut cache,
                    &mut stats,
                ),
                EdgeOverlayMode::Feature { crease_angle_deg } => edge_mesh_handle(
                    mesh.0.id(),
                    EdgeCacheVariant::Feature { crease_angle_deg },
                    &mut mesh_assets,
                    &mut cache,
                    &mut stats,
                ),
            };
            let is_hovered = hovered_prim_path
                .is_some_and(|path| prim_ref.is_some_and(|prim| prim.path == path));
            let pinned = selection_base.is_some() || is_hovered;
            prepared.push((entity, mesh.0.id(), children, cached, pinned));
        }

        let (admitted, fade_alpha, grouped_fallback) = if !enabled {
            (HashSet::new(), 1.0, false)
        } else if budget_active {
            let candidates: Vec<EdgeOverlayCandidate> = prepared
                .iter()
                .enumerate()
                .map(
                    |(idx, (entity, _, _, cached, pinned))| EdgeOverlayCandidate {
                        stable_order: entity.to_bits(),
                        pinned: *pinned,
                        priority_rank: idx as u32,
                        segment_count: cached.as_ref().map_or(0, |entry| entry.segment_count),
                    },
                )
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
                allocation.admitted_indices.into_iter().collect(),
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

        if enabled {
            update_edge_material_alpha(&mut materials, &material.0, fade_alpha);
        }

        for (idx, (entity, source_mesh_id, children, cached, _)) in prepared.into_iter().enumerate()
        {
            let edge_handle = if enabled && admitted.contains(&idx) {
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
        stats.grouped_outline_fallback = enabled && grouped_fallback;
    }

    stats.cached_meshes = cache.meshes.len() as u64;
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
            cache.meshes.retain(|(id, _), _| *id != old);
        }
        overlay.source_mesh = source_mesh_id;
        if let Some(edge_handle) = edge_handle {
            edge_mesh.0 = edge_handle;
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
    let key = (source_mesh_id, variant);
    if let Some(cached) = cache.meshes.get(&key) {
        return Some(cached.clone());
    }

    let cached = {
        let source_mesh = mesh_assets.get(source_mesh_id)?;
        match variant {
            EdgeCacheVariant::Wireframe => {
                let built = mesh::build_edge_mesh(source_mesh)?;
                let segment_count = built.indices().map_or(0, |indices| indices.len() / 2);
                (built, segment_count, 0, 0, 0)
            }
            EdgeCacheVariant::Feature { crease_angle_deg } => {
                let extracted = extract_feature_edges(source_mesh, crease_angle_deg)?;
                let segment_count = extracted.segments.len();
                (
                    extracted.mesh,
                    segment_count,
                    extracted.boundary_count,
                    extracted.non_manifold_count,
                    extracted.crease_count,
                )
            }
        }
    };
    let (edge_mesh, segment_count, boundary_count, non_manifold_count, crease_count) = cached;
    let handle = mesh_assets.add(edge_mesh);
    let entry = CachedEdgeMesh {
        handle,
        segment_count,
        boundary_count,
        non_manifold_count,
        crease_count,
    };
    cache.meshes.insert(key, entry.clone());
    stats.mesh_builds += 1;
    Some(entry)
}
