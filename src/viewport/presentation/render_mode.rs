//! Renderer-owned mode projection for normal viewport presentation.
//!
//! Uniform Color reuses face/alpha-qualified presentation variants.
//! Shaded restores each mesh's current authored material handle, while
//! Wireframe continues to use Bevy's native wireframe configuration.

use std::collections::HashSet;

use super::material::SurfaceVariants;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use usd_bevy::route::instancer::UsdPrototypePart;
use usd_bevy::route::material::ProjectedSourceMaterial;
use usd_bevy::{UsdMeshSubsetPart, UsdPrimRef};
use viewport_protocol::RenderMode;

use super::{DisplayToggles, ProductMaterialOverride};
use crate::viewport::navigation::selection::SelectionBaseMaterial;
use crate::viewport::rendering::scene::projection_work::{
    DirectProjectionWork, ProjectionBatch, ProjectionWork,
};

pub(crate) const UNIFORM_COLOR: Color = Color::srgb(0.72, 0.72, 0.72);

#[derive(Resource, Debug, Clone)]
pub(crate) struct UniformRenderMaterial(pub(crate) Handle<StandardMaterial>);

#[derive(Component, Debug, Clone)]
pub(crate) struct OriginalRenderMaterial(pub(crate) Handle<StandardMaterial>);

#[derive(Resource, Debug, Clone)]
pub(super) struct RenderModeProjectionState {
    last_mode: RenderMode,
    variants: SurfaceVariants,
}

impl Default for RenderModeProjectionState {
    fn default() -> Self {
        Self {
            last_mode: RenderMode::Shaded,
            variants: SurfaceVariants::default(),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/render_mode_test_support.rs"]
pub(super) mod test_support;

pub(super) fn init_uniform_render_material(
    mut commands: Commands,
    mut materials: ResMut<Assets<StandardMaterial>>,
    existing: Option<Res<UniformRenderMaterial>>,
) {
    if existing.is_some() {
        return;
    }

    commands.insert_resource(UniformRenderMaterial(materials.add(StandardMaterial {
        base_color: UNIFORM_COLOR,
        perceptual_roughness: 1.0,
        ..default()
    })));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_render_mode(
    toggles: Res<DisplayToggles>,
    uniform: Option<Res<UniformRenderMaterial>>,
    projection: ResMut<RenderModeProjectionState>,
    commands: Commands,
    materials: ResMut<Assets<StandardMaterial>>,
    sources: Query<&ProjectedSourceMaterial>,
    product_overrides: Query<&ProductMaterialOverride>,
    removed_product_overrides: RemovedComponents<ProductMaterialOverride>,
    prims: ParamSet<(
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                Option<&mut OriginalRenderMaterial>,
                Option<&mut SelectionBaseMaterial>,
            ),
            Or<(
                With<UsdPrimRef>,
                With<UsdPrototypePart>,
                With<UsdMeshSubsetPart>,
            )>,
        >,
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                Option<&mut OriginalRenderMaterial>,
                Option<&mut SelectionBaseMaterial>,
            ),
            (
                Or<(
                    With<UsdPrimRef>,
                    With<UsdPrototypePart>,
                    With<UsdMeshSubsetPart>,
                )>,
                Or<(
                    Added<UsdPrimRef>,
                    Added<UsdPrototypePart>,
                    Added<UsdMeshSubsetPart>,
                    Changed<MeshMaterial3d<StandardMaterial>>,
                )>,
            ),
        >,
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                &OriginalRenderMaterial,
                Option<&mut SelectionBaseMaterial>,
            ),
            With<OriginalRenderMaterial>,
        >,
    )>,
) {
    apply_render_mode_core(
        toggles,
        uniform,
        projection,
        commands,
        prims,
        materials,
        sources,
        product_overrides,
        removed_product_overrides,
        &mut DirectProjectionWork,
    );
}

fn restore_authored_surface(
    entity: Entity,
    mut material: Mut<MeshMaterial3d<StandardMaterial>>,
    original: &OriginalRenderMaterial,
    selection_base: Option<Mut<SelectionBaseMaterial>>,
    source: Option<&ProjectedSourceMaterial>,
    commands: &mut Commands,
) {
    let source = source.map(|source| &source.0).unwrap_or(&original.0);
    if let Some(mut selection_base) = selection_base {
        if selection_base.0 != *source {
            selection_base.0 = source.clone();
        }
    } else if material.0 != *source {
        material.0 = source.clone();
    }
    commands.entity(entity).remove::<OriginalRenderMaterial>();
}

// Keep the borrowed ECS components and asset/command owners explicit: grouping
// them would obscure the independent material restoration responsibilities.
#[allow(clippy::too_many_arguments)]
fn apply_uniform_surface(
    entity: Entity,
    mut material: Mut<MeshMaterial3d<StandardMaterial>>,
    original: Option<Mut<OriginalRenderMaterial>>,
    selection_base: Option<Mut<SelectionBaseMaterial>>,
    source: Option<&ProjectedSourceMaterial>,
    uniform: &UniformRenderMaterial,
    variants: &mut SurfaceVariants,
    materials: &mut Assets<StandardMaterial>,
    commands: &mut Commands,
) {
    let source_handle = source
        .map(|source| source.0.clone())
        .or_else(|| {
            (selection_base.is_none() && material.0 != uniform.0 && !variants.owns(&material.0))
                .then(|| material.0.clone())
        })
        .or_else(|| original.as_ref().map(|original| original.0.clone()))
        .or_else(|| selection_base.as_ref().map(|base| base.0.clone()))
        .unwrap_or_else(|| material.0.clone());
    let desired = variants.resolve(materials, &source_handle, &uniform.0);
    if let Some(mut original) = original {
        if original.0 != source_handle {
            original.0 = source_handle;
        }
    } else if material.0 != desired || selection_base.is_some() {
        commands
            .entity(entity)
            .insert(OriginalRenderMaterial(source_handle));
    }
    if let Some(mut base) = selection_base {
        if base.0 != desired {
            base.0 = desired;
        }
    } else if material.0 != desired {
        material.0 = desired;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_render_mode_core(
    toggles: Res<DisplayToggles>,
    uniform: Option<Res<UniformRenderMaterial>>,
    mut projection: ResMut<RenderModeProjectionState>,
    mut commands: Commands,
    mut prims: ParamSet<(
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                Option<&mut OriginalRenderMaterial>,
                Option<&mut SelectionBaseMaterial>,
            ),
            Or<(
                With<UsdPrimRef>,
                With<UsdPrototypePart>,
                With<UsdMeshSubsetPart>,
            )>,
        >,
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                Option<&mut OriginalRenderMaterial>,
                Option<&mut SelectionBaseMaterial>,
            ),
            (
                Or<(
                    With<UsdPrimRef>,
                    With<UsdPrototypePart>,
                    With<UsdMeshSubsetPart>,
                )>,
                Or<(
                    Added<UsdPrimRef>,
                    Added<UsdPrototypePart>,
                    Added<UsdMeshSubsetPart>,
                    Changed<MeshMaterial3d<StandardMaterial>>,
                )>,
            ),
        >,
        Query<
            (
                Entity,
                &mut MeshMaterial3d<StandardMaterial>,
                &OriginalRenderMaterial,
                Option<&mut SelectionBaseMaterial>,
            ),
            With<OriginalRenderMaterial>,
        >,
    )>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    sources: Query<&ProjectedSourceMaterial>,
    product_overrides: Query<&ProductMaterialOverride>,
    mut removed_product_overrides: RemovedComponents<ProductMaterialOverride>,
    work: &mut impl ProjectionWork,
) {
    // Always drain removals every frame so stale events never accumulate.
    let removed_overrides: HashSet<Entity> = removed_product_overrides.read().collect();
    let desired = toggles.renderer.render_mode;
    let mode_changed = projection.last_mode != desired;

    if mode_changed {
        if desired == RenderMode::UniformColor {
            let Some(uniform) = uniform.as_ref() else {
                return;
            };
            projection.last_mode = desired;
            let mut prims = prims.p0();
            work.execute(
                ProjectionBatch::MaterialTransition,
                &mut prims,
                |(entity, material, original, selection_base)| {
                    if product_overrides.get(entity).is_ok() {
                        return;
                    }
                    apply_uniform_surface(
                        entity,
                        material,
                        original,
                        selection_base,
                        sources.get(entity).ok(),
                        uniform,
                        &mut projection.variants,
                        &mut materials,
                        &mut commands,
                    );
                },
            );
        } else {
            projection.last_mode = desired;
            let mut prims = prims.p2();
            // Ray Traced is rejected by the B2 protocol validator and remains
            // a B3 capability. If an internal caller places it in this state,
            // restore the authored material without claiming ray tracing.
            // Entities still holding ProductMaterialOverride retain their
            // OriginalRenderMaterial marker so they restore cleanly once the
            // override clears.
            work.execute(
                ProjectionBatch::MaterialRestore,
                &mut prims,
                |(entity, material, original, selection_base)| {
                    if product_overrides.get(entity).is_ok() {
                        return;
                    }
                    restore_authored_surface(
                        entity,
                        material,
                        original,
                        selection_base,
                        sources.get(entity).ok(),
                        &mut commands,
                    );
                },
            );
        }
        projection.variants.prune();
        return;
    }

    if desired == RenderMode::UniformColor {
        let Some(uniform) = uniform.as_ref() else {
            return;
        };
        let mut applied_entities = HashSet::new();
        {
            let mut prims = prims.p1();
            work.execute(
                ProjectionBatch::MaterialIncremental,
                &mut prims,
                |(entity, material, original, selection_base)| {
                    if product_overrides.get(entity).is_ok() {
                        return;
                    }
                    applied_entities.insert(entity);
                    apply_uniform_surface(
                        entity,
                        material,
                        original,
                        selection_base,
                        sources.get(entity).ok(),
                        uniform,
                        &mut projection.variants,
                        &mut materials,
                        &mut commands,
                    );
                },
            );
        }
        if !removed_overrides.is_empty() {
            let mut all_prims = prims.p0();
            let pending_removed: Vec<Entity> = removed_overrides
                .into_iter()
                .filter(|entity| {
                    !applied_entities.contains(entity) && product_overrides.get(*entity).is_err()
                })
                .collect();
            for entity in pending_removed {
                if let Ok((entity, material, original, selection_base)) = all_prims.get_mut(entity)
                {
                    work.execute(
                        ProjectionBatch::MaterialIncremental,
                        [(entity, material, original, selection_base)],
                        |(entity, material, original, selection_base)| {
                            apply_uniform_surface(
                                entity,
                                material,
                                original,
                                selection_base,
                                sources.get(entity).ok(),
                                uniform,
                                &mut projection.variants,
                                &mut materials,
                                &mut commands,
                            );
                        },
                    );
                }
            }
        }
        projection.variants.prune();
    } else {
        let mut restore_prims = prims.p2();
        let has_deferred_restore = restore_prims
            .iter()
            .any(|(entity, _, _, _)| product_overrides.get(entity).is_err());
        if has_deferred_restore {
            work.execute(
                ProjectionBatch::MaterialRestore,
                restore_prims
                    .iter_mut()
                    .filter(|(entity, _, _, _)| product_overrides.get(*entity).is_err()),
                |(entity, material, original, selection_base)| {
                    restore_authored_surface(
                        entity,
                        material,
                        original,
                        selection_base,
                        sources.get(entity).ok(),
                        &mut commands,
                    );
                },
            );
            projection.variants.prune();
        }
    }
}

pub(super) fn apply_wireframe_toggle(
    toggles: Res<DisplayToggles>,
    mut config: ResMut<bevy::pbr::wireframe::WireframeConfig>,
) {
    let desired = toggles.renderer.render_mode == RenderMode::Wireframe;
    if config.global != desired {
        config.global = desired;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/render_mode_tests.rs"]
mod tests;
