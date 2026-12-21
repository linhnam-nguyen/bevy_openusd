//! Restricted material/mesh compatibility, evaluated against actual current bindings.
use crate::viewport::navigation::section_box::SectionClipMaterial;
use bevy::camera::visibility::{NoCpuCulling, RenderLayers};
use bevy::ecs::{resource::IsResource, system::SystemParam, world::EntityRef};
use bevy::mesh::{PrimitiveTopology, skinning::SkinnedMesh};
use bevy::pbr::{
    DefaultOpaqueRendererMethod, MaterialRouteRegistry, MeshMaterial3d, StandardMaterial,
    wireframe::Wireframe,
};
use bevy::prelude::*;
use std::collections::HashMap;

pub(super) fn standard_opaque_forward(
    material: &StandardMaterial,
    default_method: &DefaultOpaqueRendererMethod,
) -> bool {
    default_method.standard_material_is_forward(material)
        && matches!(material.alpha_mode, AlphaMode::Opaque)
        && material.specular_transmission == 0.0
        && material.diffuse_transmission == 0.0
        && material.depth_bias == 0.0
}

#[derive(SystemParam)]
pub(super) struct MeshCompatibility<'w, 's> {
    meshes: Query<
        'w,
        's,
        (
            EntityRef<'static>,
            &'static Mesh3d,
            Option<&'static MeshMaterial3d<StandardMaterial>>,
            Has<SkinnedMesh>,
            Has<NoCpuCulling>,
            Has<Wireframe>,
            Has<MeshMaterial3d<SectionClipMaterial>>,
            Option<&'static RenderLayers>,
        ),
        Without<IsResource>,
    >,
    assets: Option<Res<'w, Assets<Mesh>>>,
    materials: Option<Res<'w, Assets<StandardMaterial>>>,
    routes: Option<Res<'w, MaterialRouteRegistry>>,
    default_method: Option<Res<'w, DefaultOpaqueRendererMethod>>,
}

impl MeshCompatibility<'_, '_> {
    pub(super) fn qualified(&self) -> bool {
        let (Some(assets), Some(materials), Some(routes), Some(default_method)) = (
            &self.assets,
            &self.materials,
            &self.routes,
            &self.default_method,
        ) else {
            return false;
        };
        // Per-admission memoization only: shared assets checked once, no stale
        // persistent proof across replacements or in-place asset mutations.
        let mut mesh_results = HashMap::new();
        let mut material_results = HashMap::new();
        let mut any = false;
        for (entity, mesh, material, skinned, no_culling, wireframe, clipped, layers) in
            &self.meshes
        {
            any = true;
            if skinned
                || no_culling
                || wireframe
                || clipped
                || !routes.is_standard_only(&entity)
                || layers.is_some_and(|layers| *layers != RenderLayers::default())
            {
                return false;
            }
            let Some(material) = material else {
                return false;
            };
            if !*mesh_results.entry(mesh.0.id()).or_insert_with(|| {
                assets.get(&mesh.0).is_some_and(|asset| {
                    asset.primitive_topology() == PrimitiveTopology::TriangleList
                        && asset.try_has_morph_targets().ok() == Some(false)
                })
            }) {
                return false;
            }
            if !*material_results.entry(material.0.id()).or_insert_with(|| {
                materials
                    .get(&material.0)
                    .is_some_and(|asset| standard_opaque_forward(asset, default_method))
            }) {
                return false;
            }
        }
        any
    }
}
