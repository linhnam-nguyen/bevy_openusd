use bevy::prelude::*;
use bevy::render::render_resource::Face;
use openusd::sdf::Path;

use crate::read::geom::{is_material_bind_face_subset, read_double_sided};

use crate::read::shade::{
    ReadPreviewMaterial, material_network_dependencies, read_material_binding,
    read_preview_material,
};

use super::super::geom::MeshRoute;
use super::super::geom_subset::{
    MeshSubsetPartPlan, MeshSubsetPlan, UsdMeshSubsetPart, mesh_has_geom_subset_children,
    resolve_mesh_subset_plan, subset_part_children,
};
use super::super::{PrimRoute, ProjectionSeed, RouteCtx, mark_render_projection_dirty};
use super::consumers::MaterialConsumerIndex;
use super::material_cache::{
    InitialMaterialMemo, InitialMaterialRead, intern_material_for_geometry,
};
use super::provenance::MaterialProjectionProvenance;
use super::texture_cache::resolve_sampled_texture;
use super::texture_compose::{
    resolve_base_color_texture, resolve_metallic_roughness_texture, resolve_occlusion_texture,
};

/// Maps a bound Material → the entity's [`MeshMaterial3d`].
pub struct MaterialRoute;

fn is_material_network_prim(ctx: &RouteCtx) -> bool {
    matches!(ctx.type_name.as_deref(), Some("Material" | "Shader"))
}

fn is_geom_subset_prim(ctx: &RouteCtx) -> bool {
    ctx.type_name.as_deref() == Some("GeomSubset")
}

fn material_patch_relevant(ctx: &RouteCtx, changed: &[&str]) -> bool {
    if changed.is_empty()
        || changed
            .iter()
            .any(|p| *p == "doubleSided" || p.starts_with("material:binding"))
    {
        return true;
    }
    if is_geom_subset_prim(ctx) {
        return changed
            .iter()
            .any(|p| matches!(*p, "indices" | "familyName" | "elementType"));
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

fn resolve_and_attach_single_binding(
    ctx: &RouteCtx,
    world: &mut World,
    target_entity: Entity,
    binding_path: Option<&Path>,
    double_sided: bool,
    seed: Option<Handle<StandardMaterial>>,
    dependencies_out: &mut Vec<String>,
) -> bool {
    let binding = binding_path.map(|path| path.as_str().to_owned());
    let memo_key = binding
        .as_ref()
        .map(|path| (path.clone(), ctx.time.map(f64::to_bits)));
    // A prepared seed can outlive cache qualification while progressive
    // projection is in flight. Validate it against the current composed
    // descriptor and dependencies, not an earlier projection memo.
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
    } else if let Some(path) = binding_path {
        match material_network_dependencies(ctx.stage, path) {
            Ok(dependencies) => (dependencies, true),
            Err(_) => (vec![path.as_str().to_owned()], false),
        }
    } else {
        (Vec::new(), false)
    };
    if let Some(binding_str) = binding.as_ref() {
        dependencies_out.push(binding_str.clone());
    }
    dependencies_out.extend(dependencies.iter().cloned());

    let material = binding_path.and_then(|binding_path| {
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
        seed.filter(|handle| {
            world
                .resource::<Assets<StandardMaterial>>()
                .get(handle)
                .is_some_and(|material| material_seed_matches(material, &descriptor, double_sided))
        })
        .or_else(|| {
            intern_material_for_geometry(world, binding_path.as_str(), &descriptor, double_sided)
        })
    });

    let authored = material.is_some();
    let Some(handle) = material.or_else(|| {
        world
            .get::<Mesh3d>(target_entity)
            .is_some()
            .then(|| crate::route::fallback_material_for_geometry(world, double_sided))
    }) else {
        return authored;
    };
    if world
        .get::<crate::extended_skin::ExtendedSkinMesh>(target_entity)
        .is_some()
        && let Some(base) = world
            .resource::<Assets<StandardMaterial>>()
            .get(&handle)
            .cloned()
        && crate::extended_skin::set_extended_material(world, target_entity, base)
    {
        if world
            .get::<super::ProjectedSourceMaterial>(target_entity)
            .is_none_or(|source| source.0 != handle)
        {
            world
                .entity_mut(target_entity)
                .insert(super::ProjectedSourceMaterial(handle.clone()));
        }
        mark_render_projection_dirty(world, target_entity);
        return authored;
    }
    let changed = super::project_authored_material(world, target_entity, handle);
    if changed {
        mark_render_projection_dirty(world, target_entity);
    }
    authored
}

fn subset_parts_match_plan(
    world: &World,
    mesh_entity: Entity,
    parts: &[MeshSubsetPartPlan],
) -> bool {
    let children = subset_part_children(world, mesh_entity);
    if children.len() != parts.len() {
        return false;
    }
    parts.iter().all(|plan| {
        let expected_path = plan.subset_path.as_ref().map(Path::as_str);
        children.iter().any(|&child| {
            world.get::<UsdMeshSubsetPart>(child).is_some_and(|part| {
                part.subset_path.as_deref() == expected_path
                    && part.face_indices.as_ref() == plan.face_indices.as_slice()
            })
        })
    })
}

fn apply_split_mesh_materials(
    ctx: &RouteCtx,
    world: &mut World,
    mesh_entity: Entity,
    double_sided: bool,
    parts: &[MeshSubsetPartPlan],
    subset_paths: Vec<String>,
) {
    if let Some(mut seeds) = world.get_resource_mut::<ProjectionSeed>() {
        let _ = seeds.take_authoritative_material(ctx.prim_str());
    }
    if !subset_parts_match_plan(world, mesh_entity, parts) {
        MeshRoute.attach(ctx, world, mesh_entity);
    }
    let children = subset_part_children(world, mesh_entity);
    let mut dependencies = subset_paths;
    let mut all_authored = !parts.is_empty();
    for plan in parts {
        let expected_path = plan.subset_path.as_ref().map(Path::as_str);
        let Some(&part_entity) = children.iter().find(|&&child| {
            world
                .get::<UsdMeshSubsetPart>(child)
                .is_some_and(|part| part.subset_path.as_deref() == expected_path)
        }) else {
            all_authored = false;
            continue;
        };
        let part_authored = resolve_and_attach_single_binding(
            ctx,
            world,
            part_entity,
            plan.material_binding.as_ref(),
            double_sided,
            None,
            &mut dependencies,
        );
        all_authored &= part_authored;
    }
    world
        .resource_mut::<MaterialConsumerIndex>()
        .update(ctx.prim_str(), dependencies, mesh_entity);
    if all_authored {
        world
            .resource_mut::<MaterialProjectionProvenance>()
            .mark_authored(ctx.prim_str());
    } else {
        world
            .resource_mut::<MaterialProjectionProvenance>()
            .mark_fallback(ctx.prim_str());
    }
}

fn reproject_geom_subset_owner(
    ctx: &RouteCtx,
    world: &mut World,
    subset_entity: Entity,
    force_rebuild: bool,
) {
    let mut owners = world
        .get_resource::<MaterialConsumerIndex>()
        .map(|index| index.consumer_entities_for(ctx.prim_str()))
        .unwrap_or_default();
    if owners.is_empty()
        && let Some(parent_entity) = world.get::<ChildOf>(subset_entity).map(ChildOf::parent)
        && let Some(parent_prim) = world.get::<crate::UsdPrimRef>(parent_entity)
        && let Some(expected_parent) = ctx.path.parent()
        && parent_prim.path == expected_parent.as_str()
        && ctx
            .stage
            .prim(expected_parent.clone())
            .ok()
            .and_then(|prim| prim.type_name().ok().flatten())
            .as_deref()
            == Some("Mesh")
    {
        owners.push((expected_parent.as_str().to_owned(), parent_entity));
    }
    for (owner_path, owner_entity) in owners {
        if world.get_entity(owner_entity).is_err() {
            if let Some(mut index) = world.get_resource_mut::<MaterialConsumerIndex>() {
                index.remove_consumer(&owner_path);
            }
            continue;
        }
        let Ok(path) = openusd::sdf::path(&owner_path) else {
            continue;
        };
        let owner_ctx = RouteCtx::at(ctx.stage, &path, ctx.time);
        if force_rebuild {
            MeshRoute.attach(&owner_ctx, world, owner_entity);
        }
        apply_bound_material(&owner_ctx, world, owner_entity);
    }
}

fn apply_bound_material(ctx: &RouteCtx, world: &mut World, entity: Entity) {
    if world
        .get_resource::<MaterialProjectionProvenance>()
        .is_none()
    {
        world.init_resource::<MaterialProjectionProvenance>();
    }
    if world.get_resource::<MaterialConsumerIndex>().is_none() {
        world.init_resource::<MaterialConsumerIndex>();
    }
    if is_geom_subset_prim(ctx) {
        return;
    }

    let double_sided = read_double_sided(ctx.stage, ctx.path).unwrap_or(false);
    let has_split_children = !subset_part_children(world, entity).is_empty();
    let is_mesh = ctx.type_name.as_deref() == Some("Mesh");
    let has_geom_subsets = is_mesh && mesh_has_geom_subset_children(ctx.stage, ctx.path);

    if has_geom_subsets {
        if let Some(plan) = resolve_mesh_subset_plan(ctx.stage, ctx.path) {
            match plan {
                MeshSubsetPlan::Split {
                    parts,
                    subset_paths,
                } => {
                    apply_split_mesh_materials(
                        ctx,
                        world,
                        entity,
                        double_sided,
                        &parts,
                        subset_paths,
                    );
                    return;
                }
                MeshSubsetPlan::Single {
                    effective_binding,
                    subset_paths,
                } => {
                    if has_split_children {
                        MeshRoute.attach(ctx, world, entity);
                    }
                    let seed = world
                        .get_resource_mut::<ProjectionSeed>()
                        .and_then(|mut seeds| seeds.take_authoritative_material(ctx.prim_str()));
                    let mut dependencies = subset_paths;
                    let authored = resolve_and_attach_single_binding(
                        ctx,
                        world,
                        entity,
                        effective_binding.as_ref(),
                        double_sided,
                        seed,
                        &mut dependencies,
                    );
                    world.resource_mut::<MaterialConsumerIndex>().update(
                        ctx.prim_str(),
                        dependencies,
                        entity,
                    );
                    if authored {
                        world
                            .resource_mut::<MaterialProjectionProvenance>()
                            .mark_authored(ctx.prim_str());
                    } else {
                        world
                            .resource_mut::<MaterialProjectionProvenance>()
                            .mark_fallback(ctx.prim_str());
                    }
                    return;
                }
            }
        }
    } else if has_split_children {
        MeshRoute.attach(ctx, world, entity);
    }

    let binding_path = read_material_binding(ctx.stage, ctx.path).ok().flatten();
    let seed = world
        .get_resource_mut::<ProjectionSeed>()
        .and_then(|mut seeds| seeds.take_authoritative_material(ctx.prim_str()));
    let mut dependencies = Vec::new();
    let authored = resolve_and_attach_single_binding(
        ctx,
        world,
        entity,
        binding_path.as_ref(),
        double_sided,
        seed,
        &mut dependencies,
    );
    world
        .resource_mut::<MaterialConsumerIndex>()
        .update(ctx.prim_str(), dependencies, entity);
    if authored {
        world
            .resource_mut::<MaterialProjectionProvenance>()
            .mark_authored(ctx.prim_str());
    } else {
        world
            .resource_mut::<MaterialProjectionProvenance>()
            .mark_fallback(ctx.prim_str());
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
    } else if read.opacity.is_some_and(|a| a < 1.0) || read.opacity_texture.is_some() {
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
    let channel = |name: &str| read.texture_channels.get(name).copied();
    m.base_color_texture = resolve_base_color_texture(
        world,
        read.diffuse_texture.as_deref(),
        wrap("diffuseColor"),
        read.opacity_texture.as_deref(),
        wrap("opacity"),
        channel("opacity"),
    );
    if let Some(p) = &read.normal_texture {
        m.normal_map_texture = resolve_sampled_texture(world, p, false, true, wrap("normal"));
    }
    let (mr_tex, has_roughness_tex, has_metallic_tex) = resolve_metallic_roughness_texture(
        world,
        read.roughness_texture.as_deref(),
        wrap("roughness"),
        channel("roughness"),
        read.metallic_texture.as_deref(),
        wrap("metallic"),
        channel("metallic"),
    );
    m.metallic_roughness_texture = mr_tex;
    if has_roughness_tex {
        m.perceptual_roughness = 1.0;
    }
    if has_metallic_tex {
        m.metallic = 1.0;
    }
    if let Some(p) = &read.emissive_texture {
        m.emissive_texture = resolve_sampled_texture(world, p, true, false, wrap("emissiveColor"));
    }
    if let Some(p) = &read.occlusion_texture {
        m.occlusion_texture =
            resolve_occlusion_texture(world, p, wrap("occlusion"), channel("occlusion"));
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
        if is_geom_subset_prim(ctx) {
            if !is_material_bind_face_subset(ctx.stage, ctx.path) {
                return;
            }
            let already_tracked = world
                .get_resource::<MaterialConsumerIndex>()
                .is_some_and(|index| !index.consumer_entities_for(ctx.prim_str()).is_empty());
            if !already_tracked {
                reproject_geom_subset_owner(ctx, world, entity, true);
            }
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
        if is_geom_subset_prim(ctx) {
            let tracked = world
                .get_resource::<MaterialConsumerIndex>()
                .is_some_and(|index| !index.consumer_entities_for(ctx.prim_str()).is_empty());
            if !tracked && !is_material_bind_face_subset(ctx.stage, ctx.path) {
                return;
            }
            let topology_changed = changed.is_empty()
                || changed
                    .iter()
                    .any(|p| matches!(*p, "indices" | "familyName" | "elementType"));
            reproject_geom_subset_owner(ctx, world, entity, topology_changed);
            return;
        }
        apply_bound_material(ctx, world, entity);
        if is_material_network_prim(ctx) {
            reproject_consumers(ctx, world);
        }
    }
}
