//! Real rendered grouped-outline fallback for overflowing pinned edge targets.
//!
//! When selected/hovered edge demand exceeds the per-view segment budget,
//! overflowing logical groups are summarized as conservative world-space AABB
//! line-list outlines rendered in a single managed draw call using the crisp
//! pinned edge material.

use std::collections::BTreeMap;

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::SceneAnchor;

use super::EdgeOverlay;
use super::cache::EdgeOverlayCache;
use super::feature_edges::{EdgePinTier, GROUPED_OUTLINE_BOX_SEGMENTS, MAX_GROUPED_OUTLINE_GROUPS};
use super::ranking::WorldAabb;
use crate::viewport::navigation::selection::SelectedRenderableProjection;

/// Marker identifying the single managed entity that renders conservative
/// world-space grouped outlines when pinned edge targets overflow capacity.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GroupedEdgeOutline;

/// Logical group key used to cluster overflowing pinned entities into
/// conservative world-space AABB outlines.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum OutlineGroupKey {
    SelectionAnchor(SceneAnchor),
    HoveredAnchor(SceneAnchor),
    PrimPath(String),
    Entity(u64),
}

/// Resolves the logical outline groups for a pinned entity.
#[must_use]
pub(super) fn resolve_outline_groups(
    entity: Entity,
    pin_tier: EdgePinTier,
    projection: Option<&SelectedRenderableProjection>,
    hovered_anchor: Option<&SceneAnchor>,
    prim_ref: Option<&UsdPrimRef>,
) -> Vec<OutlineGroupKey> {
    match pin_tier {
        EdgePinTier::Hovered => {
            if let Some(anchor) = hovered_anchor {
                vec![OutlineGroupKey::HoveredAnchor(anchor.clone())]
            } else if let Some(prim) = prim_ref {
                vec![OutlineGroupKey::PrimPath(prim.path.clone())]
            } else {
                vec![OutlineGroupKey::Entity(entity.to_bits())]
            }
        }
        EdgePinTier::Selected => {
            if let Some(projection) = projection {
                let mut groups: Vec<OutlineGroupKey> = projection
                    .outline_groups(entity)
                    .cloned()
                    .map(OutlineGroupKey::SelectionAnchor)
                    .collect();
                if !groups.is_empty() {
                    groups.sort();
                    groups.dedup();
                    return groups;
                }
            }
            if let Some(prim) = prim_ref {
                vec![OutlineGroupKey::PrimPath(prim.path.clone())]
            } else {
                vec![OutlineGroupKey::Entity(entity.to_bits())]
            }
        }
        EdgePinTier::Ordinary => Vec::new(),
    }
}

/// Clusters overflowing pinned world AABBs by logical group and collapses to a
/// single aggregate AABB when per-group boxes exceed the outline budget.
#[must_use]
pub(super) fn collect_grouped_outline_boxes<'a>(
    overflow_items: impl IntoIterator<Item = (&'a [OutlineGroupKey], Option<WorldAabb>)>,
    collapse_to_aggregate: bool,
    reserved_outline_segments: usize,
) -> Vec<WorldAabb> {
    let mut by_group: BTreeMap<&'a OutlineGroupKey, WorldAabb> = BTreeMap::new();
    for (groups, world_aabb) in overflow_items {
        let Some(aabb) = world_aabb else {
            continue;
        };
        for group in groups {
            by_group
                .entry(group)
                .and_modify(|existing| existing.union(aabb))
                .or_insert(aabb);
        }
    }

    if by_group.is_empty() {
        return Vec::new();
    }

    let per_group_segments = by_group.len().saturating_mul(GROUPED_OUTLINE_BOX_SEGMENTS);
    let exceeds_reserve = reserved_outline_segments >= GROUPED_OUTLINE_BOX_SEGMENTS
        && per_group_segments > reserved_outline_segments;
    if collapse_to_aggregate || by_group.len() > MAX_GROUPED_OUTLINE_GROUPS || exceeds_reserve {
        let mut iter = by_group.into_values();
        let Some(mut aggregate) = iter.next() else {
            return Vec::new();
        };
        for aabb in iter {
            aggregate.union(aabb);
        }
        return vec![aggregate];
    }

    by_group.into_values().collect()
}

/// Builds a `PrimitiveTopology::LineList` mesh emitting the 12 wireframe edges
/// for every world-space AABB in `boxes`.
#[must_use]
pub(super) fn build_grouped_outline_mesh(boxes: &[WorldAabb]) -> Mesh {
    let mut positions = Vec::with_capacity(boxes.len().saturating_mul(8));
    let mut indices = Vec::with_capacity(boxes.len().saturating_mul(24));

    for aabb in boxes {
        let base = positions.len() as u32;
        let min = aabb.min;
        let max = aabb.max;
        positions.extend_from_slice(&[
            [min.x, min.y, min.z],
            [max.x, min.y, min.z],
            [max.x, max.y, min.z],
            [min.x, max.y, min.z],
            [min.x, min.y, max.z],
            [max.x, min.y, max.z],
            [max.x, max.y, max.z],
            [min.x, max.y, max.z],
        ]);
        indices.extend_from_slice(&[
            // Bottom face (z = min)
            base,
            base + 1,
            base + 1,
            base + 2,
            base + 2,
            base + 3,
            base + 3,
            base,
            // Top face (z = max)
            base + 4,
            base + 5,
            base + 5,
            base + 6,
            base + 6,
            base + 7,
            base + 7,
            base + 4,
            // Vertical edges
            base,
            base + 4,
            base + 1,
            base + 5,
            base + 2,
            base + 6,
            base + 3,
            base + 7,
        ]);
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::LineList,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

/// Updates or spawns the single managed grouped-outline entity and returns the
/// exact number of rendered line segments.
pub(super) fn sync_grouped_outline_entity(
    commands: &mut Commands,
    boxes: &[WorldAabb],
    mesh_assets: &mut Assets<Mesh>,
    pinned_material: &Handle<StandardMaterial>,
    cache: &mut EdgeOverlayCache,
    grouped_outlines: &mut Query<
        (
            Entity,
            &mut EdgeOverlay,
            &mut Mesh3d,
            &mut MeshMaterial3d<StandardMaterial>,
            &mut Visibility,
        ),
        (
            With<GroupedEdgeOutline>,
            Without<UsdPrimRef>,
            Without<UsdPrototypePart>,
            Without<UsdMeshSubsetPart>,
        ),
    >,
) -> u64 {
    if boxes.is_empty() {
        hide_grouped_outline_entity(cache, grouped_outlines);
        return 0;
    }

    let signature: Vec<[u32; 6]> = boxes.iter().copied().map(box_bits).collect();
    let mesh_handle = match cache.grouped_outline_mesh.clone() {
        Some(existing) if mesh_assets.get(&existing).is_some() => {
            if cache.last_grouped_outline_boxes != signature {
                if let Some(mut asset) = mesh_assets.get_mut(&existing) {
                    *asset = build_grouped_outline_mesh(boxes);
                }
                cache.last_grouped_outline_boxes = signature;
            }
            existing
        }
        _ => {
            let handle = mesh_assets.add(build_grouped_outline_mesh(boxes));
            cache.grouped_outline_mesh = Some(handle.clone());
            cache.last_grouped_outline_boxes = signature;
            handle
        }
    };

    let managed_entity = cache
        .grouped_outline_entity
        .filter(|&entity| grouped_outlines.get(entity).is_ok())
        .or_else(|| {
            grouped_outlines
                .iter()
                .next()
                .map(|(entity, _, _, _, _)| entity)
        });

    if let Some(entity) = managed_entity {
        cache.grouped_outline_entity = Some(entity);
        if let Ok((_, mut overlay, mut edge_mesh, mut edge_material, mut visibility)) =
            grouped_outlines.get_mut(entity)
        {
            overlay.set_source_mesh(mesh_handle.id());
            if edge_mesh.0 != mesh_handle {
                edge_mesh.0 = mesh_handle;
            }
            if edge_material.0 != *pinned_material {
                edge_material.0 = pinned_material.clone();
            }
            if *visibility != Visibility::Inherited {
                *visibility = Visibility::Inherited;
            }
        }
    } else {
        let entity = commands
            .spawn((
                EdgeOverlay::new(mesh_handle.id()),
                GroupedEdgeOutline,
                Mesh3d(mesh_handle),
                MeshMaterial3d(pinned_material.clone()),
                bevy::pbr::wireframe::NoWireframe,
                Visibility::Inherited,
                Transform::IDENTITY,
            ))
            .id();
        cache.grouped_outline_entity = Some(entity);
    }

    (boxes.len().saturating_mul(GROUPED_OUTLINE_BOX_SEGMENTS)) as u64
}

/// Hides the managed grouped-outline entity without despawning it.
pub(super) fn hide_grouped_outline_entity(
    cache: &mut EdgeOverlayCache,
    grouped_outlines: &mut Query<
        (
            Entity,
            &mut EdgeOverlay,
            &mut Mesh3d,
            &mut MeshMaterial3d<StandardMaterial>,
            &mut Visibility,
        ),
        (
            With<GroupedEdgeOutline>,
            Without<UsdPrimRef>,
            Without<UsdPrototypePart>,
            Without<UsdMeshSubsetPart>,
        ),
    >,
) {
    for (entity, _, _, _, mut visibility) in grouped_outlines.iter_mut() {
        cache.grouped_outline_entity = Some(entity);
        if *visibility != Visibility::Hidden {
            *visibility = Visibility::Hidden;
        }
    }
}

fn box_bits(aabb: WorldAabb) -> [u32; 6] {
    let canonical = |value: f32| {
        if value == 0.0 {
            0.0f32.to_bits()
        } else {
            value.to_bits()
        }
    };
    [
        canonical(aabb.min.x),
        canonical(aabb.min.y),
        canonical(aabb.min.z),
        canonical(aabb.max.x),
        canonical(aabb.max.y),
        canonical(aabb.max.z),
    ]
}
