//! Renderer-local Section Box bounds resolution for fallback callers.

use std::collections::HashSet;

use bevy::camera::primitives::Aabb;
use bevy::ecs::hierarchy::Children;
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::prelude::*;
use usd_bevy::route::{gpu_instancing::UsdInstancedDraw, instancer::UsdPrototypePart};
use usd_bevy::{UsdLocalExtent, UsdMeshSubsetPart, UsdPointOccurrence};
use viewport_protocol::SceneAnchor;

use super::SectionBoxBounds;
use crate::viewport::rendering::residency::GeneratedLodSource;
use crate::viewport::rendering::scene::SceneAnchorIndex;

/// Upper bound on entities visited while qualifying a contextual scope.
const MAX_CONTEXTUAL_SCOPE_ENTITIES: usize = 500_000;

/// Query components required to prove completeness and finite world bounds for
/// every occurrence in a contextual scope.
pub(crate) type ContextualRenderableItem<'a> = (
    Option<&'a GlobalTransform>,
    Option<&'a Children>,
    Option<&'a Mesh3d>,
    Option<&'a Aabb>,
    Option<&'a UsdLocalExtent>,
    Has<GeneratedLodSource>,
    Has<SkinnedMesh>,
    Has<MeshMorphWeights>,
    Has<UsdPointOccurrence>,
    Has<UsdInstancedDraw>,
    Has<UsdPrototypePart>,
    Has<UsdMeshSubsetPart>,
);

/// Strict complete-scope query for contextual actions.
///
/// Supported ordinary USD geometry prims and resident occurrences attach their
/// `Mesh3d` directly to their bound entity (1-to-1 with `SceneAnchor`). Any
/// unbound logical occurrence, missing required `Mesh3d`, unsupported
/// representation marker, invalid bound, or unindexed non-logical ECS child
/// (for example split multi-part / instancer child entities without an
/// authoritative expected-part manifest) fails closed and returns `None`.
pub(crate) fn contextual_bounds(
    targets: &[SceneAnchor],
    scene_index: &SceneAnchorIndex,
    renderables: &Query<ContextualRenderableItem<'_>>,
) -> Option<SectionBoxBounds> {
    if targets.is_empty() {
        return None;
    }
    let mut result: Option<SectionBoxBounds> = None;
    let mut visited_entities = HashSet::new();
    let mut occurrence_entities = HashSet::new();
    let mut resolved_scope: Vec<(Entity, bool)> = Vec::new();
    for target in targets {
        let scope = scene_index.complete_logical_scope(target)?;
        occurrence_entities.clear();
        resolved_scope.clear();
        resolved_scope.reserve(scope.len());
        for occurrence in scope {
            if scene_index.is_point_target(&occurrence.anchor) {
                return None;
            }
            let entity = scene_index.resolve(&occurrence.anchor)?;
            if occurrence_entities.insert(entity)
                && occurrence_entities.len() > MAX_CONTEXTUAL_SCOPE_ENTITIES
            {
                return None;
            }
            resolved_scope.push((entity, occurrence.requires_geometry));
        }
        let mut target_found = false;
        for &(entity, requires_geometry) in &resolved_scope {
            let (
                global,
                children,
                mesh,
                aabb,
                extent,
                generated_lod,
                skinned,
                morphed,
                point_occurrence,
                instanced_draw,
                prototype_part,
                subset_part,
            ) = renderables.get(entity).ok()?;
            if generated_lod
                || skinned
                || morphed
                || point_occurrence
                || instanced_draw
                || prototype_part
                || subset_part
            {
                return None;
            }
            // Fail closed if a bound occurrence owns unindexed non-logical ECS
            // children (e.g. split multi-part or instancer draw children):
            // enumerating present children cannot prove absent expected parts.
            if children.is_some_and(|children| {
                children
                    .iter()
                    .any(|child| !occurrence_entities.contains(&child))
            }) {
                return None;
            }
            let newly_visited = visited_entities.insert(entity);
            if visited_entities.len() > MAX_CONTEXTUAL_SCOPE_ENTITIES {
                return None;
            }
            if mesh.is_some() {
                let bounds = qualified_world_bounds(global?, aabb, extent)?;
                target_found = true;
                if newly_visited {
                    if let Some(current) = &mut result {
                        current.include(bounds);
                    } else {
                        result = Some(bounds);
                    }
                }
            } else if requires_geometry {
                return None;
            }
        }
        if !target_found {
            return None;
        }
    }
    result
}

fn qualified_world_bounds(
    global: &GlobalTransform,
    aabb: Option<&Aabb>,
    extent: Option<&UsdLocalExtent>,
) -> Option<SectionBoxBounds> {
    let mut local = aabb.map(|aabb| {
        let center = Vec3::from(aabb.center);
        let half = Vec3::from(aabb.half_extents);
        SectionBoxBounds {
            min: center - half,
            max: center + half,
        }
    })?;
    if !local.min.is_finite() || !local.max.is_finite() || !local.min.cmple(local.max).all() {
        return None;
    }
    if let Some(extent) = extent {
        let authored = SectionBoxBounds {
            min: Vec3::from_array(extent.min),
            max: Vec3::from_array(extent.max),
        };
        if !authored.min.is_finite()
            || !authored.max.is_finite()
            || !authored.min.cmple(authored.max).all()
        {
            return None;
        }
        local.include(authored);
    }
    let matrix = global.to_matrix();
    if !local.min.is_finite()
        || !local.max.is_finite()
        || !local.min.cmple(local.max).all()
        || !matrix.is_finite()
    {
        return None;
    }
    let bounds = transform_bounds(local, matrix);
    (bounds.min.is_finite() && bounds.max.is_finite() && bounds.min.cmple(bounds.max).all())
        .then_some(bounds)
}

pub(crate) fn aggregate_selection_bounds(
    targets: &[SceneAnchor],
    scene_index: &SceneAnchorIndex,
    renderables: &Query<(
        Option<&GlobalTransform>,
        Option<&Children>,
        Option<&Mesh3d>,
        Option<&Aabb>,
        Option<&UsdLocalExtent>,
    )>,
) -> Option<SectionBoxBounds> {
    let mut aggregate: Option<SectionBoxBounds> = None;
    for target in targets {
        let Some(root) = scene_index.resolve(target) else {
            continue;
        };
        let Some(target_bounds) = target_bounds(root, renderables) else {
            continue;
        };
        if let Some(current) = &mut aggregate {
            current.include(target_bounds);
        } else {
            aggregate = Some(target_bounds);
        }
    }
    aggregate
}

fn target_bounds(
    root: Entity,
    renderables: &Query<(
        Option<&GlobalTransform>,
        Option<&Children>,
        Option<&Mesh3d>,
        Option<&Aabb>,
        Option<&UsdLocalExtent>,
    )>,
) -> Option<SectionBoxBounds> {
    let mut stack = vec![root];
    let mut visited = HashSet::new();
    let mut aggregate: Option<SectionBoxBounds> = None;
    while let Some(entity) = stack.pop() {
        if !visited.insert(entity) {
            continue;
        }
        let Ok((global, children, mesh, aabb, local_extent)) = renderables.get(entity) else {
            continue;
        };
        if let (Some(global), Some(_mesh)) = (global, mesh) {
            let local_bounds = aabb
                .map(|aabb| {
                    let center = Vec3::from(aabb.center);
                    let half_extents = Vec3::from(aabb.half_extents);
                    SectionBoxBounds {
                        min: center - half_extents,
                        max: center + half_extents,
                    }
                })
                .or_else(|| {
                    local_extent.map(|extent| SectionBoxBounds {
                        min: Vec3::from_array(extent.min),
                        max: Vec3::from_array(extent.max),
                    })
                });
            if let Some(local_bounds) = local_bounds {
                let world_bounds = transform_bounds(local_bounds, global.to_matrix());
                if let Some(current) = &mut aggregate {
                    current.include(world_bounds);
                } else {
                    aggregate = Some(world_bounds);
                }
            }
        }
        if let Some(children) = children {
            stack.extend(children.iter());
        }
    }
    aggregate
}

fn transform_bounds(bounds: SectionBoxBounds, matrix: Mat4) -> SectionBoxBounds {
    let mut transformed = SectionBoxBounds {
        min: Vec3::splat(f32::INFINITY),
        max: Vec3::splat(f32::NEG_INFINITY),
    };
    for index in 0..8 {
        let corner = Vec3::new(
            if index & 1 == 0 {
                bounds.min.x
            } else {
                bounds.max.x
            },
            if index & 2 == 0 {
                bounds.min.y
            } else {
                bounds.max.y
            },
            if index & 4 == 0 {
                bounds.min.z
            } else {
                bounds.max.z
            },
        );
        let world = matrix.transform_point3(corner);
        transformed.min = transformed.min.min(world);
        transformed.max = transformed.max.max(world);
    }
    transformed
}
