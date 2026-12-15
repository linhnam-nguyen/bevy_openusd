use bevy::prelude::*;
use bevy::render::render_resource::Face;

use crate::read::geom::read_double_sided;

use crate::read::shade::{
    ReadPreviewMaterial, material_network_dependencies, read_material_binding,
    read_preview_material,
};

use super::super::{PrimRoute, ProjectionSeed, RouteCtx, mark_render_projection_dirty};
use super::consumers::MaterialConsumerIndex;
use super::material_cache::{
    InitialMaterialMemo, InitialMaterialRead, intern_material_for_geometry,
};
use super::provenance::MaterialProjectionProvenance;
use super::texture_cache::resolve_sampled_texture;

/// Maps a bound Material → the entity's [`MeshMaterial3d`].
pub struct MaterialRoute;

fn is_material_network_prim(ctx: &RouteCtx) -> bool {
    matches!(ctx.type_name.as_deref(), Some("Material" | "Shader"))
}

fn material_patch_relevant(ctx: &RouteCtx, changed: &[&str]) -> bool {
    if changed.is_empty()
        || changed
            .iter()
            .any(|p| *p == "doubleSided" || p.starts_with("material:binding"))
    {
        return true;
    }
    if !is_material_network_prim(ctx) {
        return false;
    }
    changed.iter().any(|property| {
        property.starts_with("inputs:")
            || property.starts_with("outputs:")
            || property.starts_with("info:")
    })
}

fn apply_bound_material(ctx: &RouteCtx, world: &mut World, entity: Entity) {
    let double_sided = read_double_sided(ctx.stage, ctx.path).unwrap_or(false);
    let binding_path = read_material_binding(ctx.stage, ctx.path).ok().flatten();
    let binding = binding_path.as_ref().map(|path| path.as_str().to_owned());
    if world
        .get_resource::<MaterialProjectionProvenance>()
        .is_none()
    {
        world.init_resource::<MaterialProjectionProvenance>();
    }
    if world.get_resource::<MaterialConsumerIndex>().is_none() {
        world.init_resource::<MaterialConsumerIndex>();
    }
    let memo_key = binding
        .as_ref()
        .map(|path| (path.clone(), ctx.time.map(f64::to_bits)));
    // A prepared seed can outlive cache qualification while progressive
    // projection is in flight. Validate it against the current composed
    // descriptor and dependencies, not an earlier projection memo.
    let seed = world
        .get_resource_mut::<ProjectionSeed>()
        .and_then(|mut seeds| seeds.take_authoritative_material(ctx.prim_str()));
    if seed.is_some()
        && let Some(key) = memo_key.as_ref()
        && let Some(mut memo) = world.get_resource_mut::<InitialMaterialMemo>()
    {
        memo.entries.remove(key);
    }
    let memoized = memo_key.as_ref().and_then(|key| {
        world
            .get_resource::<InitialMaterialMemo>()?
            .entries
            .get(key)
            .cloned()
    });
    let (dependencies, network_resolved) = if let Some(read) = &memoized {
        (read.dependencies.clone(), true)
    } else if let Some(path) = &binding_path {
        match material_network_dependencies(ctx.stage, path) {
            Ok(dependencies) => (dependencies, true),
            Err(_) => (vec![path.as_str().to_owned()], false),
        }
    } else {
        (Vec::new(), false)
    };
    world.resource_mut::<MaterialConsumerIndex>().update(
        ctx.prim_str(),
        binding.as_deref(),
        &dependencies,
        entity,
    );

    let material = binding_path.as_ref().and_then(|binding_path| {
        let descriptor = if let Some(read) = memoized {
            read.descriptor
        } else {
            super::record_descriptor_read(world);
            let descriptor = read_preview_material(ctx.stage, binding_path)
                .ok()
                .flatten()?;
            if network_resolved
                && let Some(key) = memo_key
                && let Some(mut memo) = world.get_resource_mut::<InitialMaterialMemo>()
                && memo.entries.len() < 256
                && static_untextured_material(ctx, &descriptor, &dependencies)
            {
                memo.entries.insert(
                    key,
                    InitialMaterialRead {
                        descriptor: descriptor.clone(),
                        dependencies,
                    },
                );
            }
            descriptor
        };
        let handle = seed
            .filter(|handle| {
                world
                    .resource::<Assets<StandardMaterial>>()
                    .get(handle)
                    .is_some_and(|material| {
                        material_seed_matches(material, &descriptor, double_sided)
                    })
            })
            .or_else(|| {
                intern_material_for_geometry(
                    world,
                    binding_path.as_str(),
                    &descriptor,
                    double_sided,
                )
            });
        if handle.is_some() {
            world
                .resource_mut::<MaterialProjectionProvenance>()
                .mark_authored(ctx.prim_str());
        }
        handle
    });
    if material.is_none() {
        world
            .resource_mut::<MaterialProjectionProvenance>()
            .mark_fallback(ctx.prim_str());
    }
    let Some(handle) = material.or_else(|| {
        world
            .get::<Mesh3d>(entity)
            .is_some()
            .then(|| crate::route::fallback_material_for_geometry(world, double_sided))
    }) else {
        return;
    };
    if world
        .get::<crate::extended_skin::ExtendedSkinMesh>(entity)
        .is_some()
    {
        if let Some(base) = world
            .resource::<Assets<StandardMaterial>>()
            .get(&handle)
            .cloned()
        {
            if crate::extended_skin::set_extended_material(world, entity, base) {
                if world
                    .get::<super::ProjectedSourceMaterial>(entity)
                    .is_none_or(|source| source.0 != handle)
                {
                    world
                        .entity_mut(entity)
                        .insert(super::ProjectedSourceMaterial(handle.clone()));
                }
                mark_render_projection_dirty(world, entity);
                return;
            }
        }
    }
    let changed = super::project_authored_material(world, entity, handle);
    if changed {
        mark_render_projection_dirty(world, entity);
    }
}

fn has_texture_inputs(descriptor: &ReadPreviewMaterial) -> bool {
    [
        &descriptor.diffuse_texture,
        &descriptor.normal_texture,
        &descriptor.roughness_texture,
        &descriptor.metallic_texture,
        &descriptor.opacity_texture,
        &descriptor.emissive_texture,
        &descriptor.occlusion_texture,
    ]
    .into_iter()
    .any(Option::is_some)
}

fn static_untextured_material(
    ctx: &RouteCtx,
    descriptor: &ReadPreviewMaterial,
    dependencies: &[String],
) -> bool {
    descriptor.uv_transform.is_none()
        && !has_texture_inputs(descriptor)
        && dependencies.len() <= 64
        && dependencies.iter().all(|path| {
            openusd::sdf::path(path)
                .ok()
                .and_then(|path| ctx.stage.prim(path).ok())
                .and_then(|prim| prim.attributes().ok())
                .is_some_and(|attributes| {
                    attributes.into_iter().all(|attribute| {
                        attribute
                            .time_sample_times()
                            .is_ok_and(|samples| samples.is_empty())
                    })
                })
        })
}

fn reproject_consumers(ctx: &RouteCtx, world: &mut World) {
    let entries = world
        .get_resource::<MaterialConsumerIndex>()
        .map(|index| index.consumer_entities_for(ctx.prim_str()))
        .unwrap_or_default();
    for (path, entity) in entries {
        if world.get_entity(entity).is_err() {
            if let Some(mut index) = world.get_resource_mut::<MaterialConsumerIndex>() {
                index.remove_consumer(&path);
            }
            continue;
        }
        let Ok(path) = openusd::sdf::path(&path) else {
            continue;
        };
        let consumer_ctx = RouteCtx::at(ctx.stage, &path, ctx.time);
        apply_bound_material(&consumer_ctx, world, entity);
    }
}

pub(in crate::route) fn apply_face_policy(material: &mut StandardMaterial, double_sided: bool) {
    material.double_sided = double_sided;
    material.cull_mode = if double_sided { None } else { Some(Face::Back) };
}

fn source_alpha_mode(read: &ReadPreviewMaterial) -> AlphaMode {
    if let Some(cutoff) = read
        .opacity_threshold
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        AlphaMode::Mask(cutoff.clamp(0.0, 1.0))
    } else if read.opacity.is_some_and(|a| a < 1.0) {
        AlphaMode::Blend
    } else {
        AlphaMode::Opaque
    }
}

pub(super) fn material_seed_matches(
    material: &StandardMaterial,
    read: &ReadPreviewMaterial,
    double_sided: bool,
) -> bool {
    // A hydrated image handle does not prove which composed texture bytes,
    // sampler or resolver context produced it. The seed contract has no such
    // proof at consumption time; textured inputs use the normal source route.
    if has_texture_inputs(read)
        || material.base_color_texture.is_some()
        || material.normal_map_texture.is_some()
        || material.metallic_roughness_texture.is_some()
        || material.emissive_texture.is_some()
        || material.occlusion_texture.is_some()
    {
        return false;
    }
    let mut expected = build_material_parameters(read);
    apply_face_policy(&mut expected, double_sided);
    material.double_sided == expected.double_sided
        && material.cull_mode == expected.cull_mode
        && material.alpha_mode == expected.alpha_mode
        && material.base_color.to_srgba() == expected.base_color.to_srgba()
        && material.perceptual_roughness == expected.perceptual_roughness
        && material.metallic == expected.metallic
        && material.emissive == expected.emissive
        && material.ior == expected.ior
        && material.uv_transform == expected.uv_transform
        && material.unlit == expected.unlit
}

/// The scalar and UV conversion is shared by seed qualification and normal
/// material construction so defaults and authored-property rules cannot drift.
fn build_material_parameters(read: &ReadPreviewMaterial) -> StandardMaterial {
    let mut m = StandardMaterial::default();
    if let Some(c) = read.diffuse_color {
        let a = read.opacity.unwrap_or(1.0);
        m.base_color = Color::srgba(c[0], c[1], c[2], a);
    } else if let Some(a) = read.opacity {
        m.base_color.set_alpha(a);
    }
    m.alpha_mode = source_alpha_mode(read);
    if let Some(r) = read.roughness {
        m.perceptual_roughness = r;
    }
    if let Some(mtl) = read.metallic {
        m.metallic = mtl;
    }
    if let Some(e) = read.emissive_color {
        m.emissive = LinearRgba::rgb(e[0], e[1], e[2]);
    }
    if let Some(ior) = read.ior {
        m.ior = ior;
    }
    if let Some(uv) = &read.uv_transform {
        m.uv_transform = bevy::math::Affine2::from_scale_angle_translation(
            Vec2::from(uv.scale),
            uv.rotation_deg.to_radians(),
            Vec2::from(uv.translation),
        );
    }

    m
}

pub(super) fn build_standard_material(
    read: &ReadPreviewMaterial,
    world: &mut World,
) -> StandardMaterial {
    let mut m = build_material_parameters(read);
    // Resolve textures from cache/disk/usdz; sampler is part of the source recipe.
    let wrap = |name: &str| read.texture_wraps.get(name).copied().unwrap_or([0, 0]);
    if let Some(p) = &read.diffuse_texture {
        m.base_color_texture = resolve_sampled_texture(world, p, true, false, wrap("diffuseColor"));
    }
    if let Some(p) = &read.normal_texture {
        m.normal_map_texture = resolve_sampled_texture(world, p, false, true, wrap("normal"));
    }
    if let Some(p) = &read.metallic_texture {
        m.metallic_roughness_texture =
            resolve_sampled_texture(world, p, false, false, wrap("metallic"));
    }
    if let Some(p) = &read.emissive_texture {
        m.emissive_texture = resolve_sampled_texture(world, p, true, false, wrap("emissiveColor"));
    }
    if let Some(p) = &read.occlusion_texture {
        m.occlusion_texture = resolve_sampled_texture(world, p, false, false, wrap("occlusion"));
    }

    m
}

impl PrimRoute for MaterialRoute {
    fn telemetry_key(&self) -> Option<&'static str> {
        Some("material")
    }

    fn matches(&self, ctx: &RouteCtx) -> bool {
        ctx.type_name.is_some()
            || read_material_binding(ctx.stage, ctx.path)
                .ok()
                .flatten()
                .is_some()
    }

    fn project(&self, ctx: &RouteCtx, world: &mut World, entity: Entity) {
        if world.get_resource::<Assets<StandardMaterial>>().is_none()
            || world
                .get::<super::super::geom::DeferredSourceMesh>(entity)
                .is_some()
        {
            return;
        }
        apply_bound_material(ctx, world, entity);
    }

    fn patch(&self, ctx: &RouteCtx, world: &mut World, entity: Entity, changed: &[&str]) {
        if !material_patch_relevant(ctx, changed)
            || world
                .get::<super::super::geom::DeferredSourceMesh>(entity)
                .is_some()
        {
            return;
        }
        apply_bound_material(ctx, world, entity);
        if is_material_network_prim(ctx) {
            reproject_consumers(ctx, world);
        }
    }
}
