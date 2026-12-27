//! Derived StandardMaterial variants for the existing mode and color owners.
//! No USD state is mutated; an authored handle remains the restoration source.

use std::collections::{HashMap, HashSet, VecDeque};

use bevy::asset::{AssetEvent, AssetId};
use bevy::ecs::system::{SystemParam, SystemState};
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;

use crate::cache::render_derivative::RenderDerivativeIndex;

#[derive(Clone, Debug, Default)]
pub(crate) struct SurfaceVariants {
    entries:
        HashMap<(AssetId<StandardMaterial>, AssetId<StandardMaterial>), Handle<StandardMaterial>>,
    owned: HashSet<AssetId<StandardMaterial>>,
    retirement_order: VecDeque<(AssetId<StandardMaterial>, AssetId<StandardMaterial>)>,
}

impl SurfaceVariants {
    /// Resolve only the face/alpha policy over a presentation color template.
    /// Non-opaque base textures retain their original alpha sampling and UVs.
    /// Opaque geometry uses the existing flat-color template without textures.
    pub(crate) fn resolve(
        &mut self,
        assets: &mut Assets<StandardMaterial>,
        source: &Handle<StandardMaterial>,
        template: &Handle<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        if let Some(handle) = self.current_variant(assets, source, template) {
            return handle.clone();
        }
        let (Some(authored), Some(tint)) = (assets.get(source), assets.get(template)) else {
            return source.clone();
        };
        let (color, texture) = composed_color_and_texture(authored, tint);
        let key = (source.id(), template.id());
        let cached = self.entries.get(&key).cloned();
        let variant = composed_variant(authored, tint, color, texture);
        // A strong handle in another owner keeps the variant alive. Update
        // only after the actual effective inputs differ.
        let handle = if let Some(handle) = cached
            && let Some(mut material) = assets.get_mut(&handle)
        {
            *material = variant;
            handle
        } else {
            assets.add(variant)
        };
        self.record_variant(key, &handle);
        handle
    }

    /// The ordinary reconciliation audit and resolver share this exact
    /// non-mutating cache qualification. It cannot generate asset events.
    fn current_variant<'a>(
        &'a self,
        assets: &Assets<StandardMaterial>,
        source: &'a Handle<StandardMaterial>,
        template: &'a Handle<StandardMaterial>,
    ) -> Option<&'a Handle<StandardMaterial>> {
        if source == template {
            return Some(source);
        }
        let Some(authored) = assets.get(source) else {
            return Some(template);
        };
        let Some(tint) = assets.get(template) else {
            return Some(source);
        };
        let (color, texture) = composed_color_and_texture(authored, tint);
        let desired = composed_variant(authored, tint, color, texture);
        let matches = |material: &StandardMaterial| same_material_content(material, &desired);
        if matches(tint) {
            return Some(template);
        }
        self.entries
            .get(&(source.id(), template.id()))
            .filter(|handle| assets.get(*handle).is_some_and(matches))
    }

    pub(crate) fn binding_is_current(
        &self,
        assets: &Assets<StandardMaterial>,
        source: &Handle<StandardMaterial>,
        template: &Handle<StandardMaterial>,
        binding: &Handle<StandardMaterial>,
    ) -> bool {
        self.current_variant(assets, source, template) == Some(binding)
    }

    /// Prepare a release route without writing a shared asset or cache entry.
    /// A changed variant gets a new unbound handle. The previous asset remains
    /// owned by any renderer still referencing it, even after cache replacement.
    pub(crate) fn prepare_isolated(
        &self,
        assets: &mut Assets<StandardMaterial>,
        source: &Handle<StandardMaterial>,
        template: &Handle<StandardMaterial>,
    ) -> PreparedOrdinaryVariant {
        let direct = |handle: &Handle<StandardMaterial>| PreparedOrdinaryVariant {
            key: None,
            handle: handle.clone(),
            expected: assets.get(handle).cloned(),
        };
        if source == template || assets.get(source).is_none() {
            return direct(source);
        }
        let Some(tint) = assets.get(template) else {
            return direct(source);
        };
        let Some(authored) = assets.get(source) else {
            return direct(source);
        };
        let (color, texture) = composed_color_and_texture(authored, tint);
        let desired = composed_variant(authored, tint, color, texture);
        if same_material_content(tint, &desired) {
            return direct(template);
        }
        let key = (source.id(), template.id());
        if let Some(handle) = self.entries.get(&key)
            && assets
                .get(handle)
                .is_some_and(|material| same_material_content(material, &desired))
        {
            return direct(handle);
        }
        let handle = assets.add(desired.clone());
        PreparedOrdinaryVariant {
            key: Some(key),
            handle,
            expected: Some(desired),
        }
    }

    /// Only accepted bindings publish a newly prepared entry. No shared
    /// ordinary asset is edited by this transaction; rejected unbound assets
    /// use Bevy's normal strong-handle lifetime and are never interned here.
    pub(crate) fn publish_isolated(&mut self, plan: &PreparedOrdinaryVariant) {
        let Some(key) = plan.key else {
            return;
        };
        self.record_variant(key, &plan.handle);
    }

    fn record_variant(
        &mut self,
        key: (AssetId<StandardMaterial>, AssetId<StandardMaterial>),
        handle: &Handle<StandardMaterial>,
    ) {
        if let Some(previous) = self.entries.insert(key, handle.clone()) {
            self.owned.remove(&previous.id());
        } else {
            self.retirement_order.push_back(key);
        }
        self.owned.insert(handle.id());
    }

    pub(crate) fn owns(&self, handle: &Handle<StandardMaterial>) -> bool {
        self.owned.contains(&handle.id())
    }

    pub(crate) fn cached_variant_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn prune(&mut self) -> usize {
        // Bounded amortized retirement; hover never scans all live variants.
        let mut examined = 0;
        for _ in 0..self.retirement_order.len().min(64) {
            let Some(key) = self.retirement_order.pop_front() else {
                break;
            };
            examined += 1;
            let retained = self.entries.get(&key).is_some_and(|handle| match handle {
                Handle::Strong(strong) => std::sync::Arc::strong_count(strong) > 1,
                _ => false,
            });
            if retained {
                self.retirement_order.push_back(key);
            } else if let Some(handle) = self.entries.remove(&key) {
                self.owned.remove(&handle.id());
            }
        }
        examined
    }
}

/// A short-lived ordinary variant reservation. Its strong handle prevents
/// disposal until the physical transition accepts or rejects it.
#[derive(Debug)]
pub(crate) struct PreparedOrdinaryVariant {
    key: Option<(AssetId<StandardMaterial>, AssetId<StandardMaterial>)>,
    pub(crate) handle: Handle<StandardMaterial>,
    expected: Option<StandardMaterial>,
}

impl PreparedOrdinaryVariant {
    pub(crate) fn newly_allocated(&self) -> bool {
        self.key.is_some()
    }

    pub(crate) fn is_current(&self, assets: &Assets<StandardMaterial>) -> bool {
        matches_material_snapshot(assets.get(&self.handle), self.expected.as_ref())
    }
}

pub(crate) fn matches_material_snapshot(
    current: Option<&StandardMaterial>,
    expected: Option<&StandardMaterial>,
) -> bool {
    match (current, expected) {
        (Some(current), Some(expected)) => same_material_content(current, expected),
        (None, None) => true,
        _ => false,
    }
}

/// Read-only value qualification using the same builder as ordinary allocation.
pub(crate) fn matches_ordinary_variant(
    assets: &Assets<StandardMaterial>,
    source: &Handle<StandardMaterial>,
    template: &Handle<StandardMaterial>,
    binding: &Handle<StandardMaterial>,
) -> bool {
    if source == template {
        return source == binding && assets.contains(source);
    }
    let (Some(authored), Some(tint), Some(actual)) = (
        assets.get(source),
        assets.get(template),
        assets.get(binding),
    ) else {
        return false;
    };
    let (color, texture) = composed_color_and_texture(authored, tint);
    same_material_content(actual, &composed_variant(authored, tint, color, texture))
}

/// Ordinary color variants preserve the authored face and alpha policy.
fn composed_color_and_texture(
    authored: &StandardMaterial,
    tint: &StandardMaterial,
) -> (Color, Option<Handle<Image>>) {
    let mut color = tint.base_color;
    color.set_alpha(if authored.alpha_mode == AlphaMode::Opaque {
        1.0
    } else {
        authored.base_color.to_srgba().alpha
    });
    let texture = if authored.alpha_mode == AlphaMode::Opaque {
        None
    } else {
        authored.base_color_texture.clone()
    };
    (color, texture)
}

fn composed_variant(
    authored: &StandardMaterial,
    tint: &StandardMaterial,
    color: Color,
    texture: Option<Handle<Image>>,
) -> StandardMaterial {
    let mut variant = tint.clone();
    variant.base_color = color;
    variant.double_sided = authored.double_sided;
    variant.cull_mode = authored.cull_mode;
    variant.alpha_mode = authored.alpha_mode;
    variant.base_color_texture = texture;
    variant.uv_transform = authored.uv_transform;
    variant.base_color_channel = authored.base_color_channel.clone();
    variant
}

/// Content qualification for the pinned project's StandardMaterial fields.
/// Handle equality alone cannot detect an in-place asset edit. Texture handles
/// remain identities: image-content changes use the renderer's Image pipeline.
pub(crate) fn same_material_content(a: &StandardMaterial, b: &StandardMaterial) -> bool {
    a.base_color == b.base_color
        && a.base_color_channel == b.base_color_channel
        && a.base_color_texture == b.base_color_texture
        && a.emissive == b.emissive
        && a.emissive_channel == b.emissive_channel
        && a.emissive_texture == b.emissive_texture
        && a.metallic_roughness_channel == b.metallic_roughness_channel
        && a.metallic_roughness_texture == b.metallic_roughness_texture
        && a.specular_tint == b.specular_tint
        && a.attenuation_color == b.attenuation_color
        && a.normal_map_channel == b.normal_map_channel
        && a.normal_map_texture == b.normal_map_texture
        && a.flip_normal_map_y == b.flip_normal_map_y
        && a.occlusion_channel == b.occlusion_channel
        && a.occlusion_texture == b.occlusion_texture
        && a.double_sided == b.double_sided
        && a.cull_mode == b.cull_mode
        && a.unlit == b.unlit
        && a.fog_enabled == b.fog_enabled
        && a.alpha_mode == b.alpha_mode
        && a.depth_map == b.depth_map
        && a.parallax_mapping_method == b.parallax_mapping_method
        && a.deferred_lighting_pass_id == b.deferred_lighting_pass_id
        && a.uv_transform == b.uv_transform
        && a.emissive_exposure_weight.to_bits() == b.emissive_exposure_weight.to_bits()
        && a.perceptual_roughness.to_bits() == b.perceptual_roughness.to_bits()
        && a.metallic.to_bits() == b.metallic.to_bits()
        && a.reflectance.to_bits() == b.reflectance.to_bits()
        && a.diffuse_transmission.to_bits() == b.diffuse_transmission.to_bits()
        && a.specular_transmission.to_bits() == b.specular_transmission.to_bits()
        && a.thickness.to_bits() == b.thickness.to_bits()
        && a.ior.to_bits() == b.ior.to_bits()
        && a.attenuation_distance.to_bits() == b.attenuation_distance.to_bits()
        && a.clearcoat.to_bits() == b.clearcoat.to_bits()
        && a.clearcoat_perceptual_roughness.to_bits() == b.clearcoat_perceptual_roughness.to_bits()
        && a.anisotropy_strength.to_bits() == b.anisotropy_strength.to_bits()
        && a.anisotropy_rotation.to_bits() == b.anisotropy_rotation.to_bits()
        && a.depth_bias.to_bits() == b.depth_bias.to_bits()
        && a.parallax_depth_scale.to_bits() == b.parallax_depth_scale.to_bits()
        && a.max_parallax_layer_count.to_bits() == b.max_parallax_layer_count.to_bits()
        && a.lightmap_exposure.to_bits() == b.lightmap_exposure.to_bits()
        && std::mem::discriminant(&a.opaque_render_method)
            == std::mem::discriminant(&b.opaque_render_method)
        && a.has_same_optional_texture_inputs(b)
}

/// Returns `true` when a runtime `StandardMaterial` requires canonical
/// intra-mesh triangle draw order (non-opaque alpha or transmissive surface).
#[must_use]
pub(crate) fn requires_canonical_triangle_order(material: &StandardMaterial) -> bool {
    material.alpha_mode != AlphaMode::Opaque
        || material.specular_transmission > 0.0
        || material.diffuse_transmission > 0.0
}

#[derive(SystemParam)]
pub(crate) struct MaterialTransparencyRestoreParams<'w, 's> {
    materials: Option<Res<'w, Assets<StandardMaterial>>>,
    derivatives: Option<Res<'w, RenderDerivativeIndex>>,
    changed_bindings: Query<
        'w,
        's,
        (&'static Mesh3d, &'static MeshMaterial3d<StandardMaterial>),
        Or<(Changed<MeshMaterial3d<StandardMaterial>>, Changed<Mesh3d>)>,
    >,
    all_bindings: Query<'w, 's, (&'static Mesh3d, &'static MeshMaterial3d<StandardMaterial>)>,
    material_events: Option<MessageReader<'w, 's, AssetEvent<StandardMaterial>>>,
}

/// Restores canonical triangle draw order in-place for any reordered render
/// derivative mesh whose runtime `StandardMaterial` binding or material asset
/// became non-opaque or transmissive.
pub(crate) fn restore_transparent_derivative_meshes(
    world: &mut World,
    params: &mut SystemState<MaterialTransparencyRestoreParams<'static, 'static>>,
) {
    let mesh_ids_to_restore: Vec<AssetId<Mesh>> = {
        let Ok(mut state) = params.get_mut(world) else {
            return;
        };
        let mut dirty_materials = HashSet::new();
        let scan_all_bindings = if let Some(events) = state.material_events.as_mut() {
            for event in events.read() {
                if let AssetEvent::Added { id } | AssetEvent::Modified { id } = event {
                    dirty_materials.insert(*id);
                }
            }
            false
        } else {
            true
        };
        let (Some(materials), Some(derivatives)) =
            (state.materials.as_deref(), state.derivatives.as_deref())
        else {
            return;
        };
        if !derivatives.has_any_reordered() {
            return;
        }
        let mut to_restore = HashSet::new();
        if scan_all_bindings {
            for (mesh3d, material_handle) in &state.all_bindings {
                let mesh_id = mesh3d.0.id();
                if derivatives.has_reordered_triangles(mesh_id)
                    && materials
                        .get(&material_handle.0)
                        .is_some_and(requires_canonical_triangle_order)
                {
                    to_restore.insert(mesh_id);
                }
            }
        } else {
            for (mesh3d, material_handle) in &state.changed_bindings {
                let mesh_id = mesh3d.0.id();
                if derivatives.has_reordered_triangles(mesh_id)
                    && materials
                        .get(&material_handle.0)
                        .is_some_and(requires_canonical_triangle_order)
                {
                    to_restore.insert(mesh_id);
                }
            }
            dirty_materials.retain(|id| {
                materials
                    .get(*id)
                    .is_some_and(requires_canonical_triangle_order)
            });
            if !dirty_materials.is_empty() {
                for (mesh3d, material_handle) in &state.all_bindings {
                    let mesh_id = mesh3d.0.id();
                    if dirty_materials.contains(&material_handle.0.id())
                        && derivatives.has_reordered_triangles(mesh_id)
                    {
                        to_restore.insert(mesh_id);
                    }
                }
            }
        }
        to_restore.into_iter().collect()
    };

    if mesh_ids_to_restore.is_empty() {
        return;
    }
    world.resource_scope(|world, mut derivatives: Mut<RenderDerivativeIndex>| {
        if let Some(mut meshes) = world.get_resource_mut::<Assets<Mesh>>() {
            for mesh_id in mesh_ids_to_restore {
                derivatives.restore_canonical_triangle_order(mesh_id, &mut meshes);
            }
        }
    });
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/rendering/presentation/material_variant_tests.rs"]
mod tests;
