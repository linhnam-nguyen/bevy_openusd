use std::io::{Cursor, Write};
use std::path::Path;

use bevy::image::Image;
use bevy::pbr::StandardMaterial;
use bevy::prelude::*;
use bevy::render::render_resource::TextureFormat;

use crate::read::shade::ReadPreviewMaterial;

use super::material_cache::intern_material_for_geometry;
use super::texture_cache::resolve_sampled_texture;
use super::*;

pub(super) fn resolve_texture(
    world: &mut World,
    path: &str,
    is_srgb: bool,
) -> Option<Handle<Image>> {
    resolve_sampled_texture(world, path, is_srgb, false, [0, 0])
}

fn write_archive_fixture(path: &Path, texture_names: &[&str]) {
    let mut bytes = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut bytes));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("scene.usda", options).unwrap();
        writer.write_all(b"#usda 1.0").unwrap();
        for texture_name in texture_names {
            writer.start_file(texture_name, options).unwrap();
            writer.write_all(b"not an image").unwrap();
        }
        writer.finish().unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn stats_distinguish_texture_hit_and_failed_miss() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());

    let handle = world.resource_mut::<Assets<Image>>().add(Image::default());
    world
        .resource_mut::<UsdTextureCache>()
        .textures
        .insert(TextureCacheKey::new("cached.png", true), handle.clone());

    assert_eq!(
        resolve_texture(&mut world, "cached.png", true),
        Some(handle)
    );
    assert!(resolve_texture(&mut world, "definitely-missing-texture.png", true).is_none());
    assert_eq!(
        world.resource::<UsdTextureCache>().stats(),
        TextureCacheStats {
            lookups: 2,
            hits: 1,
            misses: 1,
            stale_handles: 0,
            load_failures: 1,
            decode_calls: 0,
            color_space_misses: 0,
            ..Default::default()
        }
    );
}

#[test]
fn stale_texture_handle_is_not_returned() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());

    let handle = world.resource_mut::<Assets<Image>>().add(Image::default());
    world
        .resource_mut::<UsdTextureCache>()
        .textures
        .insert(TextureCacheKey::new("removed.png", true), handle.clone());
    world.resource_mut::<Assets<Image>>().remove(handle.id());

    assert!(resolve_texture(&mut world, "removed.png", true).is_none());
    let stats = world.resource::<UsdTextureCache>().stats();
    assert_eq!(stats.lookups, 1);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.stale_handles, 1);
    assert_eq!(stats.load_failures, 1);
    assert_eq!(stats.decode_calls, 0);
}

#[test]
fn repository_texture_decode_is_cached() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());
    let path = usd_support::resolve_asset_path(
        "external/franka/panda/DetailedProps/Materials/Textures/normal.png",
    );
    let path = path.to_string_lossy().into_owned();

    let first = resolve_texture(&mut world, &path, false).expect("repository texture loads");
    let second =
        resolve_texture(&mut world, &path, false).expect("cached repository texture loads");

    assert_eq!(first, second);
    assert_eq!(
        world.resource::<UsdTextureCache>().stats(),
        TextureCacheStats {
            lookups: 2,
            hits: 1,
            misses: 1,
            stale_handles: 0,
            load_failures: 0,
            decode_calls: 1,
            color_space_misses: 0,
            ..Default::default()
        }
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("odd.png");
    image::save_buffer(
        &path,
        &[0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255],
        3,
        1,
        image::ColorType::Rgba8,
    )
    .unwrap();
    for (srgb, expected) in [(true, [213, 213, 213, 170]), (false, [170; 4])] {
        let handle = super::texture_cache::resolve_sampled_texture(
            &mut world,
            path.to_str().unwrap(),
            srgb,
            false,
            [1, 2],
        )
        .unwrap();
        let images = world.resource::<Assets<Image>>();
        let texture = images.get(&handle).unwrap();
        assert_eq!(texture.texture_descriptor.mip_level_count, 2);
        assert_eq!(&texture.data.as_ref().unwrap()[12..], &expected);
        let bevy::image::ImageSampler::Descriptor(sampler) = &texture.sampler else {
            panic!("imported image should have an explicit sampler");
        };
        assert_eq!(
            sampler.address_mode_u,
            bevy::image::ImageAddressMode::MirrorRepeat
        );
        assert_eq!(
            sampler.address_mode_v,
            bevy::image::ImageAddressMode::ClampToEdge
        );
    }
}

#[test]
fn repository_usdz_texture_scan_is_cached() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    let archive = usd_support::resolve_asset_path("external/usdz_sample.usdz")
        .canonicalize()
        .expect("repository USDZ fixture exists");
    world.insert_resource(UsdTextureCache {
        archive_paths: vec![archive],
        ..Default::default()
    });

    let first = resolve_texture(&mut world, "./textures/checker.png", true)
        .expect("embedded repository texture loads");
    let second = resolve_texture(&mut world, "./textures/checker.png", true)
        .expect("embedded repository texture cache hit");

    assert_eq!(first, second);
    assert_eq!(
        world.resource::<UsdTextureCache>().stats(),
        TextureCacheStats {
            lookups: 2,
            hits: 1,
            misses: 1,
            stale_handles: 0,
            load_failures: 0,
            decode_calls: 1,
            color_space_misses: 0,
            archive_scans: 1,
            archive_entries_scanned: 2,
            archive_hits: 1,
            archive_misses: 0,
            archive_index_builds: 1,
            archive_index_invalidations: 0,
            archive_entries_indexed: 2,
        }
    );
}

#[test]
fn repository_usdz_archive_index_is_reused_across_variants() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    let archive = usd_support::resolve_asset_path("external/usdz_sample.usdz")
        .canonicalize()
        .expect("repository USDZ fixture exists");
    world.insert_resource(UsdTextureCache {
        archive_paths: vec![archive],
        ..Default::default()
    });

    let data_handle = resolve_texture(&mut world, "./textures/checker.png", false)
        .expect("embedded data texture variant loads");
    let color_handle = resolve_texture(&mut world, "./textures/checker.png", true)
        .expect("embedded sRGB texture variant loads");

    assert_ne!(data_handle, color_handle);
    let stats = world.resource::<UsdTextureCache>().stats();
    assert_eq!(stats.lookups, 2);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.color_space_misses, 1);
    assert_eq!(stats.archive_scans, 1);
    assert_eq!(stats.archive_entries_scanned, 2);
    assert_eq!(stats.archive_hits, 2);
    assert_eq!(stats.archive_misses, 0);
    assert_eq!(stats.archive_index_builds, 1);
    assert_eq!(stats.archive_index_invalidations, 0);
    assert_eq!(stats.archive_entries_indexed, 2);
    assert_eq!(stats.decode_calls, 2);
}

#[test]
fn archive_index_invalidates_when_archive_changes() {
    let archive = std::env::temp_dir().join(format!(
        "usd_bevy_archive_index_{}.usdz",
        std::process::id()
    ));
    write_archive_fixture(&archive, &["textures/one.png"]);

    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache {
        archive_paths: vec![archive.clone()],
        ..Default::default()
    });

    assert!(resolve_texture(&mut world, "textures/one.png", true).is_none());
    write_archive_fixture(&archive, &["textures/one.png", "textures/two.png"]);
    assert!(resolve_texture(&mut world, "textures/two.png", true).is_none());

    let stats = world.resource::<UsdTextureCache>().stats();
    assert_eq!(stats.lookups, 2);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.load_failures, 2);
    assert_eq!(stats.decode_calls, 2);
    assert_eq!(stats.archive_scans, 2);
    assert_eq!(stats.archive_entries_scanned, 5);
    assert_eq!(stats.archive_hits, 2);
    assert_eq!(stats.archive_misses, 0);
    assert_eq!(stats.archive_index_builds, 2);
    assert_eq!(stats.archive_index_invalidations, 1);
    assert_eq!(stats.archive_entries_indexed, 5);
}

#[test]
fn texture_cache_separates_color_space_variants() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());
    let path = usd_support::resolve_asset_path(
        "external/franka/panda/DetailedProps/Materials/Textures/normal.png",
    )
    .to_string_lossy()
    .into_owned();

    let data_handle =
        resolve_texture(&mut world, &path, false).expect("data texture variant loads");
    let color_handle =
        resolve_texture(&mut world, &path, true).expect("sRGB texture variant loads");

    assert_ne!(data_handle, color_handle);
    let images = world.resource::<Assets<Image>>();
    assert_eq!(
        images
            .get(&data_handle)
            .expect("data image remains cached")
            .texture_descriptor
            .format,
        TextureFormat::Rgba8Unorm
    );
    assert_eq!(
        images
            .get(&color_handle)
            .expect("sRGB image remains cached")
            .texture_descriptor
            .format,
        TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(
        world.resource::<UsdTextureCache>().stats(),
        TextureCacheStats {
            lookups: 2,
            hits: 0,
            misses: 2,
            stale_handles: 0,
            load_failures: 0,
            decode_calls: 2,
            color_space_misses: 1,
            ..Default::default()
        }
    );
    let alias_directory = tempfile::tempdir().unwrap();
    let alias_path = alias_directory.path().join("identical.png");
    std::fs::copy(&path, &alias_path).unwrap();
    let aliased = resolve_texture(&mut world, alias_path.to_str().unwrap(), true).unwrap();
    assert_eq!(world.resource::<UsdTextureCache>().stats().decode_calls, 2);
    let alias = alias_path.to_str().unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&alias_path)
        .unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .unwrap();
    drop(file);
    world
        .resource_mut::<UsdTextureCache>()
        .replace_active_archives([]);
    let unchanged = resolve_texture(&mut world, alias, true).unwrap();
    assert_eq!(unchanged, aliased);
    assert_eq!(world.resource::<UsdTextureCache>().stats().decode_calls, 2);

    image::save_buffer(
        &alias_path,
        &[12, 34, 56, 255],
        1,
        1,
        image::ColorType::Rgba8,
    )
    .unwrap();
    world
        .resource_mut::<UsdTextureCache>()
        .replace_active_archives([]);
    let replaced = resolve_texture(&mut world, alias, true).unwrap();
    assert_ne!(replaced, aliased);
    let images = world.resource::<Assets<Image>>();
    let replacement = images.get(&replaced).unwrap();
    assert_eq!(replacement.texture_descriptor.mip_level_count, 1);
    assert_eq!(
        replacement.data.as_deref(),
        Some([12, 34, 56, 255].as_slice())
    );
    assert_eq!(world.resource::<UsdTextureCache>().stats().decode_calls, 3);
    assert_eq!(
        aliased, color_handle,
        "equal decoded pixels and layout share an image"
    );
    assert_ne!(
        aliased, data_handle,
        "color-space interpretation remains part of identity"
    );
}

#[test]
fn changed_texture_path_gets_a_distinct_decode() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());
    let first_path = usd_support::resolve_asset_path(
        "external/franka/panda/DetailedProps/Materials/Textures/normal.png",
    )
    .to_string_lossy()
    .into_owned();
    let changed_path = usd_support::resolve_asset_path(
        "external/franka/panda/DetailedProps/Materials/Textures/Logo_Textures_Albedo.png",
    )
    .to_string_lossy()
    .into_owned();

    let first = resolve_texture(&mut world, &first_path, false).expect("first texture loads");
    let changed = resolve_texture(&mut world, &changed_path, false).expect("changed texture loads");

    assert_ne!(
        first, changed,
        "authored path changes must not alias handles"
    );
    let stats = world.resource::<UsdTextureCache>().stats();
    assert_eq!(stats.lookups, 2);
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.decode_calls, 2);
}

#[test]
fn reused_texture_lookup_does_not_decode_again() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());
    let path = usd_support::resolve_asset_path(
        "external/franka/panda/DetailedProps/Materials/Textures/normal.png",
    )
    .to_string_lossy()
    .into_owned();

    let first = resolve_texture(&mut world, &path, false).expect("texture loads");
    world.resource_mut::<UsdTextureCache>().reset_stats();
    let reused = resolve_texture(&mut world, &path, false).expect("texture remains cached");

    assert_eq!(first, reused);
    assert_eq!(
        world.resource::<UsdTextureCache>().stats(),
        TextureCacheStats {
            lookups: 1,
            hits: 1,
            ..Default::default()
        }
    );
}

#[test]
fn material_binding_cache_reuses_and_invalidates_descriptors() {
    let mut world = World::new();
    world.init_resource::<Assets<StandardMaterial>>();
    world.insert_resource(UsdTextureCache::default());
    world.insert_resource(UsdMaterialCache::default());

    let first_descriptor = ReadPreviewMaterial {
        diffuse_color: Some([0.8, 0.1, 0.1]),
        ..Default::default()
    };
    let changed_descriptor = ReadPreviewMaterial {
        diffuse_color: Some([0.1, 0.8, 0.1]),
        ..Default::default()
    };
    let first = intern_material_for_geometry(
        &mut world,
        "/World/Materials/Shared",
        &first_descriptor,
        false,
    )
    .expect("first material should be added");
    let reused = intern_material_for_geometry(
        &mut world,
        "/World/Materials/Shared",
        &first_descriptor,
        false,
    )
    .expect("same material should be reused");
    let changed = intern_material_for_geometry(
        &mut world,
        "/World/Materials/Shared",
        &changed_descriptor,
        false,
    )
    .expect("changed material should be rebuilt");

    assert_eq!(first, reused);
    assert_ne!(first, changed);
    assert_eq!(world.resource::<Assets<StandardMaterial>>().len(), 2);
    assert_eq!(
        world.resource::<UsdMaterialCache>().stats(),
        MaterialCacheStats {
            lookups: 3,
            hits: 1,
            misses: 2,
            stale_handles: 0,
            descriptor_changes: 1,
            retired_assets: 1,
            cleaned_assets: 0,
            cleanup_passes: 0,
            cleanup_entities_scanned: 0,
        }
    );
}

#[test]
fn shared_usd_material_interns_geometry_face_variants_without_mutating_siblings() {
    use bevy::render::render_resource::Face;
    let mut world = World::new();
    world.init_resource::<Assets<StandardMaterial>>();
    world.insert_resource(UsdMaterialCache::default());
    let descriptor = ReadPreviewMaterial {
        opacity: Some(0.4),
        opacity_threshold: Some(0.2),
        ..Default::default()
    };
    let single = super::material_cache::intern_material_for_geometry(
        &mut world,
        "/World/Shared",
        &descriptor,
        false,
    )
    .unwrap();
    let double = super::material_cache::intern_material_for_geometry(
        &mut world,
        "/World/Shared",
        &descriptor,
        true,
    )
    .unwrap();
    let repeated = super::material_cache::intern_material_for_geometry(
        &mut world,
        "/World/Shared",
        &descriptor,
        true,
    )
    .unwrap();
    assert_ne!(single, double);
    assert_eq!(double, repeated);
    let assets = world.resource::<Assets<StandardMaterial>>();
    assert_eq!(assets.get(&single).unwrap().cull_mode, Some(Face::Back));
    assert!(!assets.get(&single).unwrap().double_sided);
    assert_eq!(assets.get(&double).unwrap().cull_mode, None);
    assert!(assets.get(&double).unwrap().double_sided);
    assert_eq!(
        assets.get(&double).unwrap().alpha_mode,
        AlphaMode::Mask(0.2)
    );
}

#[test]
fn old_seed_with_correct_face_but_obsolete_alpha_is_rejected() {
    let read = ReadPreviewMaterial {
        opacity: Some(0.5),
        opacity_threshold: Some(0.3),
        ..Default::default()
    };
    let mut material = StandardMaterial {
        alpha_mode: AlphaMode::Blend,
        ..Default::default()
    };
    material.base_color.set_alpha(0.5);
    assert!(!super::builder::material_seed_matches(
        &material, &read, false
    ));
    material.alpha_mode = AlphaMode::Mask(0.3);
    assert!(super::builder::material_seed_matches(
        &material, &read, false
    ));
}

#[test]
fn material_seed_qualification_uses_live_scalar_and_uv_parameters() {
    use crate::read::shade::UvTransform;

    let mut world = World::new();
    let read = ReadPreviewMaterial {
        diffuse_color: Some([0.2, 0.4, 0.6]),
        opacity: Some(0.7),
        opacity_threshold: Some(0.3),
        metallic: Some(0.2),
        roughness: Some(0.4),
        emissive_color: Some([0.1, 0.2, 0.3]),
        ior: Some(1.7),
        uv_transform: Some(UvTransform {
            translation: [0.2, 0.3],
            rotation_deg: 15.0,
            scale: [2.0, 3.0],
        }),
        ..Default::default()
    };
    let material = super::builder::build_standard_material(&read, &mut world);
    assert!(super::builder::material_seed_matches(
        &material, &read, false
    ));
    let changed = [
        ReadPreviewMaterial {
            diffuse_color: Some([0.8, 0.4, 0.6]),
            ..read.clone()
        },
        ReadPreviewMaterial {
            opacity: Some(0.6),
            ..read.clone()
        },
        ReadPreviewMaterial {
            opacity_threshold: Some(0.5),
            ..read.clone()
        },
        ReadPreviewMaterial {
            metallic: Some(0.7),
            ..read.clone()
        },
        ReadPreviewMaterial {
            roughness: Some(0.9),
            ..read.clone()
        },
        ReadPreviewMaterial {
            emissive_color: Some([0.8, 0.2, 0.3]),
            ..read.clone()
        },
        ReadPreviewMaterial {
            ior: Some(1.2),
            ..read.clone()
        },
        ReadPreviewMaterial {
            uv_transform: Some(UvTransform::default()),
            ..read.clone()
        },
        ReadPreviewMaterial {
            diffuse_texture: Some("changed.png".into()),
            ..read.clone()
        },
    ];
    for descriptor in changed {
        assert!(!super::builder::material_seed_matches(
            &material,
            &descriptor,
            false
        ));
    }
    assert!(!super::builder::material_seed_matches(
        &material, &read, true
    ));
    let mut textured = material;
    textured.base_color_texture = Some(Handle::default());
    assert!(!super::builder::material_seed_matches(
        &textured, &read, false
    ));
}

#[test]
fn explicit_material_binding_claim_controls_source_projection_and_restoration() {
    #[derive(Component)]
    struct ExtensionBinding;
    #[derive(Component)]
    struct ReplacementBinding;

    let mut world = World::new();
    world.init_resource::<Assets<StandardMaterial>>();
    let initial = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let latest = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial::default());
    let entity = world.spawn_empty().id();
    assert!(super::project_authored_material(
        &mut world,
        entity,
        initial.clone()
    ));
    world
        .entity_mut(entity)
        .remove::<MeshMaterial3d<StandardMaterial>>();
    assert!(super::project_authored_material(
        &mut world,
        entity,
        initial.clone()
    ));
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        initial
    );

    world
        .entity_mut(entity)
        .insert((
            ExtensionBinding,
            MaterialBindingOverride::for_component::<ExtensionBinding>(),
        ))
        .remove::<MeshMaterial3d<StandardMaterial>>();
    assert!(super::project_authored_material(
        &mut world,
        entity,
        latest.clone()
    ));
    assert_eq!(
        world.get::<ProjectedSourceMaterial>(entity).unwrap().0,
        latest
    );
    assert!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_none()
    );
    assert!(!super::project_authored_material(
        &mut world,
        entity,
        latest.clone()
    ));
    world
        .entity_mut(entity)
        .remove::<ExtensionBinding>()
        .insert((
            ReplacementBinding,
            MaterialBindingOverride::for_component::<ReplacementBinding>(),
        ));
    assert!(super::project_authored_material(
        &mut world,
        entity,
        initial.clone()
    ));
    assert!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .is_none()
    );
    // Leaving the claim behind cannot suppress ordinary binding recovery.
    world.entity_mut(entity).remove::<ReplacementBinding>();
    assert!(super::project_authored_material(
        &mut world,
        entity,
        initial.clone()
    ));
    assert_eq!(
        world
            .get::<MeshMaterial3d<StandardMaterial>>(entity)
            .unwrap()
            .0,
        initial
    );
    assert!(world.get::<MaterialBindingOverride>(entity).is_none());
}

#[test]
fn same_path_texture_bytes_are_reloaded_after_authoritative_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("material.png");
    image::save_buffer(&path, &[255, 0, 0, 255], 1, 1, image::ColorType::Rgba8).unwrap();
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.init_resource::<UsdTextureCache>();
    let name = path.to_string_lossy();
    let first = resolve_texture(&mut world, &name, true).unwrap();
    image::save_buffer(&path, &[0, 255, 0, 255], 1, 1, image::ColorType::Rgba8).unwrap();
    world
        .resource_mut::<UsdTextureCache>()
        .invalidate_textures();
    let second = resolve_texture(&mut world, &name, true).unwrap();
    assert_ne!(first, second);
    assert_ne!(
        world.resource::<Assets<Image>>().get(&first).unwrap().data,
        world.resource::<Assets<Image>>().get(&second).unwrap().data
    );
}

#[test]
fn archive_lookup_does_not_discover_unregistered_repository_archives() {
    let mut world = World::new();
    world.init_resource::<Assets<Image>>();
    world.insert_resource(UsdTextureCache::default());

    assert!(resolve_texture(&mut world, "unregistered/texture.png", true).is_none());
    let stats = world.resource::<UsdTextureCache>().stats();
    assert_eq!(stats.archive_scans, 0);
    assert_eq!(stats.archive_entries_scanned, 0);
    assert_eq!(stats.archive_index_builds, 0);
    assert_eq!(stats.archive_entries_indexed, 0);
}

#[test]
fn reads_native_preview_materialx_wrapper_and_standard_surface() {
    let stage = usd_support::open_fixture_stage("materialx.usda");

    let native = crate::read::shade::read_preview_material(
        &stage,
        &openusd::sdf::path("/World/Materials/Native").unwrap(),
    )
    .expect("read ok")
    .expect("native should decode");
    assert_eq!(native.diffuse_color, Some([0.9, 0.1, 0.1]));
    assert_eq!(native.roughness, Some(0.4));
    assert_eq!(native.metallic, Some(0.0));

    let wrapped = crate::read::shade::read_preview_material(
        &stage,
        &openusd::sdf::path("/World/Materials/MtlxWrapped").unwrap(),
    )
    .expect("read ok")
    .expect("wrapped should decode");
    assert_eq!(wrapped.diffuse_color, Some([0.1, 0.8, 0.2]));
    assert_eq!(wrapped.roughness, Some(0.25));
    assert_eq!(wrapped.metallic, Some(0.0));

    let std = crate::read::shade::read_preview_material(
        &stage,
        &openusd::sdf::path("/World/Materials/MtlxStandard").unwrap(),
    )
    .expect("read ok")
    .expect("standard_surface should decode");
    assert_eq!(std.diffuse_color, Some([0.1, 0.25, 0.85]));
    assert_eq!(std.roughness, Some(0.15));
    assert_eq!(std.metallic, Some(0.9));
    assert_eq!(std.emissive_color, Some([0.0, 0.0, 0.5]));
    let opacity = std.opacity.expect("opacity should decode");
    assert!((opacity - 0.4).abs() < 1e-4, "opacity got {opacity}");
}

#[test]
fn rich_materialx_network_resolves_textures_and_constants() {
    let stage = usd_support::open_fixture_stage("materialx_rich.usda");
    let m = crate::read::shade::read_preview_material(
        &stage,
        &openusd::sdf::path("/World/Materials/Rich").unwrap(),
    )
    .expect("read ok")
    .expect("rich material should decode");

    assert!(
        m.diffuse_texture
            .as_deref()
            .is_some_and(|p| p.replace('\\', "/").ends_with("textures/diffuse.png")),
        "expected diffuse texture, got {:?}",
        m.diffuse_texture
    );
    let metal = m.metallic.expect("metalness should decode");
    assert!((metal - 0.85).abs() < 1e-4, "metallic got {metal}");
    assert!(
        m.normal_texture
            .as_deref()
            .is_some_and(|p| p.replace('\\', "/").ends_with("textures/normal.png")),
        "expected normal texture, got {:?}",
        m.normal_texture
    );
}

#[test]
fn mip_preallocation_handles_odd_1x9_exact_bytes_and_preserves_base_pixels() {
    use bevy::asset::RenderAssetUsages;
    use bevy::render::render_resource::{Extent3d, TextureDimension};

    let mut base = Vec::with_capacity(9 * 4);
    for row in 0..9 {
        let value = if row == 8 { 255u8 } else { 0u8 };
        base.extend_from_slice(&[value, value, value, 255]);
    }
    let expected_base = base.clone();

    let mut image = Image::new(
        Extent3d {
            width: 1,
            height: 9,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        base,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::default(),
    );

    super::sampling::finalize(&mut image, false, false);

    // 1x9 (36B) + 1x4 (16B) + 1x2 (8B) + 1x1 (4B) = 64 bytes across 4 mip levels.
    assert_eq!(image.texture_descriptor.mip_level_count, 4);
    let data = image.data.as_ref().expect("mip data present");
    assert_eq!(data.len(), 64);
    assert!(data.capacity() >= 64);
    assert_eq!(&data[..36], expected_base.as_slice());
    // Mip 1 (1x4): rows 0..3 are 0, row 3 folds the 9th row (1.0 / 2.25 * 255 = 113.33 -> 113).
    assert_eq!(
        &data[36..52],
        &[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 113, 113, 113, 255]
    );
    // Mip 2 (1x2): row 0 = 0, row 1 = round(113 / 2) = 57.
    assert_eq!(&data[52..60], &[0, 0, 0, 255, 57, 57, 57, 255]);
    // Mip 3 (1x1): round(57 / 2) = 29.
    assert_eq!(&data[60..64], &[29, 29, 29, 255]);
}

#[test]
fn mip_preallocation_handles_large_non_power_of_two_and_preserves_base_level() {
    use bevy::asset::RenderAssetUsages;
    use bevy::render::render_resource::{Extent3d, TextureDimension};

    let width = 257u32;
    let height = 19u32;
    let base_len = (width * height * 4) as usize;
    let mut base = Vec::with_capacity(base_len);
    for _ in 0..(width * height) {
        base.extend_from_slice(&[64, 128, 192, 255]);
    }
    let expected_base = base.clone();

    let mut image = Image::new(
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        base,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::default(),
    );

    super::sampling::finalize(&mut image, true, false);

    let (mut tw, mut th) = (width as usize, height as usize);
    let mut expected_total = base_len;
    let mut expected_levels = 1u32;
    while tw > 1 || th > 1 {
        tw = (tw / 2).max(1);
        th = (th / 2).max(1);
        expected_total += tw * th * 4;
        expected_levels += 1;
    }

    assert_eq!(image.texture_descriptor.mip_level_count, expected_levels);
    let data = image.data.as_ref().expect("mip data present");
    assert_eq!(data.len(), expected_total);
    assert_eq!(&data[..base_len], expected_base.as_slice());
    assert_eq!(&data[expected_total - 4..], &[64, 128, 192, 255]);
}

#[test]
fn mip_preallocation_rejects_overflow_and_over_budget_dimensions_without_mutation() {
    use bevy::asset::RenderAssetUsages;
    use bevy::render::render_resource::{Extent3d, TextureDimension};

    // Case 1: extreme u32 dimensions with mismatched byte buffer fail cleanly without panic.
    let mut overflow_image = Image::new(
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        vec![10, 20, 30, 255],
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::default(),
    );
    overflow_image.texture_descriptor.size.width = u32::MAX;
    overflow_image.texture_descriptor.size.height = u32::MAX;
    super::sampling::finalize(&mut overflow_image, false, false);
    assert_eq!(overflow_image.texture_descriptor.mip_level_count, 1);
    assert_eq!(
        overflow_image.data.as_deref(),
        Some([10, 20, 30, 255].as_slice())
    );

    // Case 2: 8192x8192 base occupies exactly 256 MiB, so mip 1 exceeds MAX_BYTES and is rejected.
    let base_bytes = 8192usize * 8192usize * 4usize;
    let mut over_budget = Image::new(
        Extent3d {
            width: 8192,
            height: 8192,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        vec![7u8; base_bytes],
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::default(),
    );
    super::sampling::finalize(&mut over_budget, false, false);
    assert_eq!(over_budget.texture_descriptor.mip_level_count, 1);
    let data = over_budget.data.as_ref().expect("base data retained");
    assert_eq!(data.len(), base_bytes);
    assert_eq!(data[0], 7);
    assert_eq!(data[base_bytes - 1], 7);
}
