use std::collections::HashSet;
use std::sync::Arc;

use bevy::asset::Assets;
use bevy::ecs::hierarchy::Children;
use bevy::pbr::{ExtendedMaterial, StandardMaterial};
use bevy::prelude::*;
use viewport_protocol::{RenderMode, SceneAnchor};

use super::super::super::selection::{SelectionBaseMaterial, collect_mesh_descendants};
use crate::viewport::presentation::material::same_material_content;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::visualization::OriginalRenderMaterial;

use super::ownership::RetainedAuthored;
use super::{
    SectionClipDiagnostics, SectionClipExtension, SectionClipMaterial, SectionClipProjectionState,
    SectionClipUniform, SurfacePresentationUniform, SurfaceVariantKey,
};

pub(super) fn clear_recovered_clip_diagnostics(
    diagnostics: &mut SectionClipDiagnostics,
    entity: Entity,
) {
    diagnostics.unsupported_entities.remove(&entity);
    diagnostics.missing_material_entities.remove(&entity);
    diagnostics.foreign_owned_entities.remove(&entity);
}

pub(super) fn selected_meshes(
    targets: &[SceneAnchor],
    scene_index: &SceneAnchorIndex,
    mesh_hierarchy: &Query<(Option<&Mesh3d>, Option<&Children>)>,
) -> HashSet<Entity> {
    let mut selected = HashSet::new();
    for target in targets {
        let Some(root) = scene_index.resolve(target) else {
            continue;
        };
        collect_mesh_descendants(root, mesh_hierarchy, &mut selected);
    }
    selected
}

#[derive(Debug, Clone)]
pub(super) struct ComposedClipRoute {
    pub(super) route: Handle<StandardMaterial>,
    pub(super) original: Option<Handle<StandardMaterial>>,
    pub(super) selection_base: Option<Handle<StandardMaterial>>,
    pub(super) selection_override: bool,
}

impl ComposedClipRoute {
    pub(super) fn from_current(route: Handle<StandardMaterial>) -> Self {
        Self {
            route,
            original: None,
            selection_base: None,
            selection_override: false,
        }
    }
}

// Independent authored, selection, hover and mode inputs are supplied by their
// existing owners; this function composes them without owning additional state.
#[allow(clippy::too_many_arguments)]
pub(super) fn compose_clipped_route(
    current_route: Handle<StandardMaterial>,
    original: Option<&OriginalRenderMaterial>,
    selection_base: Option<&SelectionBaseMaterial>,
    selection_override: bool,
    selection_enabled: bool,
    selection_handle: Option<&Handle<StandardMaterial>>,
    selected: bool,
    hover_enabled: bool,
    hover_handle: Option<&Handle<StandardMaterial>>,
    hovered: bool,
    render_mode: RenderMode,
    uniform_handle: Option<&Handle<StandardMaterial>>,
) -> ComposedClipRoute {
    let mut route = current_route;
    let mut original = original.map(|material| material.0.clone());
    let mut selection_base = selection_base.map(|material| material.0.clone());
    let mut selection_override = selection_override;

    match render_mode {
        RenderMode::UniformColor => {
            if let Some(uniform) = uniform_handle {
                if selection_override {
                    if original.is_none() {
                        original = Some(selection_base.clone().unwrap_or_else(|| route.clone()));
                    }
                    selection_base = Some(uniform.clone());
                } else if route != *uniform {
                    original = Some(route.clone());
                    route = uniform.clone();
                }
            }
        }
        RenderMode::Shaded | RenderMode::Wireframe | RenderMode::RayTraced => {
            if let Some(original_route) = original.clone() {
                if selection_override {
                    selection_base = Some(original_route);
                } else {
                    route = original_route;
                    original = None;
                }
            }
        }
    }

    let desired_owner = if selection_enabled && selected {
        selection_handle.cloned()
    } else if hover_enabled && hovered {
        hover_handle.cloned()
    } else {
        None
    };
    if let Some(owner) = desired_owner {
        if !selection_override || selection_base.is_none() {
            selection_base = Some(route.clone());
            selection_override = true;
        } else if selection_handle.is_none_or(|handle| route != *handle)
            && hover_handle.is_none_or(|handle| route != *handle)
            && selection_base.as_ref() != Some(&route)
        {
            selection_base = Some(route.clone());
        }
        route = owner;
    } else if selection_override {
        if let Some(base) = selection_base.take() {
            route = base;
        }
        selection_override = false;
        if render_mode != RenderMode::UniformColor && original.as_ref() == Some(&route) {
            original = None;
        }
    }

    ComposedClipRoute {
        route,
        original,
        selection_base,
        selection_override,
    }
}

/// The source material remains authoritative for alpha, texture, cutoff and
/// shadow culling. A temporary route contributes only its camera-visible tint.
pub(super) fn authored_handle(composed: &ComposedClipRoute) -> &Handle<StandardMaterial> {
    composed
        .original
        .as_ref()
        .or(composed.selection_base.as_ref())
        .unwrap_or(&composed.route)
}

pub(super) fn surface_variant_key(
    composed: &ComposedClipRoute,
    uniform: SectionClipUniform,
    opacity: Option<f32>,
) -> SurfaceVariantKey {
    SurfaceVariantKey {
        authored: authored_handle(composed).id(),
        route: composed.route.id(),
        inspection: opacity.is_some(),
        clipped: uniform.enabled != 0,
        cropped: uniform.crop_enabled != 0,
        recovery: None,
    }
}

/// Shared admission policy for live authored surfaces and derived variants.
pub(crate) fn inspection_material_supported(source: &StandardMaterial) -> bool {
    matches!(
        source.alpha_mode,
        AlphaMode::Opaque | AlphaMode::Mask(_) | AlphaMode::Blend
    ) && source.specular_transmission == 0.0
}

/// The same construction is used for live assets and immutable recovery
/// representations. Only the caller supplies the source provenance in `key`.
// The independent authored, camera, geometry and asset-store inputs belong to
// the existing owners; grouping them in a second state object adds no authority.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_surface_variant(
    key: SurfaceVariantKey,
    source: &StandardMaterial,
    tint: Option<Color>,
    clip_materials: &mut Assets<SectionClipMaterial>,
    material_cache: &mut std::collections::HashMap<SurfaceVariantKey, Handle<SectionClipMaterial>>,
    uniform: SectionClipUniform,
    opacity: Option<f32>,
    source_changed: bool,
) -> Option<(SurfaceVariantKey, Handle<SectionClipMaterial>)> {
    debug_assert_eq!(key.inspection, opacity.is_some());
    debug_assert_eq!(key.clipped, uniform.enabled != 0);
    let desired = build_surface_material(source, tint, uniform, opacity)?;
    if let Some(handle) = material_cache.get(&key).cloned()
        && let Some(material) = clip_materials.get(&handle)
    {
        let changed = source_changed
            || material.extension.clip != desired.extension.clip
            || material.extension.surface != desired.extension.surface
            || material.extension.base_alpha_is_opaque != desired.extension.base_alpha_is_opaque;
        if changed && let Some(mut material) = clip_materials.get_mut(&handle) {
            if source_changed {
                material.base = desired.base.clone();
            }
            material.extension = desired.extension;
        }
        return Some((key, handle));
    }
    let handle = clip_materials.add(desired);
    material_cache.insert(key, handle.clone());
    Some((key, handle))
}

fn build_surface_material(
    source: &StandardMaterial,
    tint: Option<Color>,
    uniform: SectionClipUniform,
    opacity: Option<f32>,
) -> Option<SectionClipMaterial> {
    let mut surface = SurfacePresentationUniform::default();
    if let Some(opacity) = opacity {
        if !inspection_material_supported(source) {
            // Do not silently approximate unsupported transparency models.
            return None;
        }
        surface.inspection = 1;
        surface.opacity = opacity;
        // Camera normals are derived below; authored shadow cull stays intact.
    }
    if let Some(tint) = tint {
        surface.tint = Vec4::from_array(tint.to_linear().to_f32_array());
        surface.tint_enabled = 1;
    }
    let build_base = || {
        let mut base = source.clone();
        if opacity.is_some() {
            base.double_sided = true;
        }
        base
    };
    Some(ExtendedMaterial {
        base: build_base(),
        extension: SectionClipExtension {
            clip: uniform,
            surface,
            base_alpha_is_opaque: matches!(source.alpha_mode, AlphaMode::Opaque),
        },
    })
}

/// One plan per distinct variant key in a reconciliation batch. It may
/// reserve a new unbound asset, but never edits an existing shared asset.
/// Material contents are qualified before and after the component writes.
pub(super) struct SurfaceMaterialPlan {
    pub(super) key: SurfaceVariantKey,
    pub(super) handle: Handle<SectionClipMaterial>,
    source: Arc<StandardMaterial>,
    retained: Option<RetainedAuthored>,
    route_color: Option<Color>,
    previous: SectionClipMaterial,
    desired: SectionClipMaterial,
}

impl SurfaceMaterialPlan {
    /// A recovery representation is qualified by continued absence of the
    /// authoritative asset. If it returns, the current authored state wins.
    pub(super) fn is_current(&self, assets: &Assets<StandardMaterial>) -> bool {
        let source_current = match assets.get(self.key.authored) {
            Some(source) => self.retained.is_none() && same_material_content(source, &self.source),
            None => self.retained.is_some(),
        };
        source_current
            && (self.key.route == self.key.authored
                || assets
                    .get(self.key.route)
                    .map(|material| material.base_color)
                    == self.route_color)
    }

    pub(super) fn can_publish(
        &self,
        projection: &SectionClipProjectionState,
        assets: &Assets<SectionClipMaterial>,
    ) -> bool {
        projection.material_cache.get(&self.key) == Some(&self.handle)
            && assets.get(&self.handle).is_some_and(|actual| {
                // A previous member sharing this plan may already have
                // published the same desired contents. Any other same-ID
                // edit invalidates this reservation.
                same_surface_content(actual, &self.previous)
                    || same_surface_content(actual, &self.desired)
            })
    }

    /// Called only after physical ownership acceptance and live dependency
    /// revalidation. Avoid rewriting the shared asset for every logical user.
    pub(super) fn publish(
        &self,
        projection: &mut SectionClipProjectionState,
        assets: &mut Assets<SectionClipMaterial>,
    ) -> bool {
        let Some(existing) = assets.get(&self.handle) else {
            return false;
        };
        let changed = !same_surface_content(existing, &self.desired);
        if changed {
            let Some(mut material) = assets.get_mut(&self.handle) else {
                return false;
            };
            *material = self.desired.clone();
        }
        let authored_changed = projection.dependencies.stale(self.key)
            || projection
                .retained_sources
                .get(&self.key)
                .is_none_or(|old| !same_material_content(&old.material, &self.source));
        projection.dependencies.record_prepared(
            self.key,
            self.route_color,
            self.desired.extension.surface,
        );
        projection.remember_source(
            self.key,
            &self.source,
            self.retained.as_ref(),
            authored_changed,
        );
        changed
    }
}

// Independent material inputs and the existing stores are deliberately kept
// separate; the plan is data, not another asset or ownership service.
#[allow(clippy::too_many_arguments)]
pub(super) fn plan_surface_variant(
    key: SurfaceVariantKey,
    source: &StandardMaterial,
    retained: Option<&RetainedAuthored>,
    route_color: Option<Color>,
    tint: Option<Color>,
    clip_materials: &mut Assets<SectionClipMaterial>,
    material_cache: &mut std::collections::HashMap<SurfaceVariantKey, Handle<SectionClipMaterial>>,
    uniform: SectionClipUniform,
    opacity: Option<f32>,
) -> Option<Arc<SurfaceMaterialPlan>> {
    let desired = build_surface_material(source, tint, uniform, opacity)?;
    let handle = if let Some(handle) = material_cache.get(&key)
        && clip_materials.contains(handle)
    {
        handle.clone()
    } else {
        // No existing asset is edited here. Newly allocated assets are not
        // visible until a binding commits; rejected plans enter retirement.
        prepare_surface_variant(
            key,
            source,
            tint,
            clip_materials,
            material_cache,
            uniform,
            opacity,
            true,
        )?
        .1
    };
    let previous = clip_materials.get(&handle)?.clone();
    let source = retained.map_or_else(
        || Arc::new(source.clone()),
        |snapshot| Arc::clone(&snapshot.material),
    );
    Some(Arc::new(SurfaceMaterialPlan {
        key,
        handle,
        source,
        retained: retained.cloned(),
        route_color,
        previous,
        desired,
    }))
}

fn same_surface_content(a: &SectionClipMaterial, b: &SectionClipMaterial) -> bool {
    same_material_content(&a.base, &b.base)
        && a.extension.clip == b.extension.clip
        && a.extension.surface == b.extension.surface
        && a.extension.base_alpha_is_opaque == b.extension.base_alpha_is_opaque
}
