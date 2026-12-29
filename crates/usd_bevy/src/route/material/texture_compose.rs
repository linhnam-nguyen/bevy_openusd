//! Derived PBR texture composition and channel packing for USD materials.
//!
//! Handles:
//! - Compositing `opacity_texture` (with its authored `UsdUVTexture` output
//!   channel) into `StandardMaterial::base_color_texture`'s alpha channel.
//! - Packing `roughness_texture` (G) and `metallic_texture` (B) into Bevy's
//!   linear `StandardMaterial::metallic_roughness_texture`.
//! - Swizzling non-Red `occlusion_texture` output channels into Red.

use bevy::asset::RenderAssetUsages;
use bevy::image::Image;
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use image::RgbaImage;
use image::imageops::{FilterType, resize};

use crate::read::shade::TextureChannel;

use super::archive::read_texture_bytes;
use super::sampling;
use super::texture_cache::{
    DerivedTextureEntry, DerivedTextureKey, TextureDeviceConstraints, UsdTextureCache,
    device_constraints, intern_decoded_image, resolve_sampled_texture,
};

fn luma_u8(pixel: [u8; 4]) -> u8 {
    ((u32::from(pixel[0]) * 54 + u32::from(pixel[1]) * 183 + u32::from(pixel[2]) * 19 + 128) >> 8)
        as u8
}

fn extract_channel(pixel: [u8; 4], channel: Option<TextureChannel>, default_alpha: bool) -> u8 {
    match channel {
        Some(TextureChannel::R) => pixel[0],
        Some(TextureChannel::G) => pixel[1],
        Some(TextureChannel::B) => pixel[2],
        Some(TextureChannel::A | TextureChannel::Rgba) => pixel[3],
        Some(TextureChannel::Rgb) => luma_u8(pixel),
        None => {
            if default_alpha {
                pixel[3]
            } else {
                luma_u8(pixel)
            }
        }
    }
}

fn image_has_varying_alpha(rgba: &RgbaImage) -> bool {
    rgba.pixels().any(|p| p.0[3] < 255)
}

fn decode_rgba_source(
    world: &mut World,
    path: &str,
    constraints: TextureDeviceConstraints,
) -> Option<RgbaImage> {
    let (bytes, archive_stats) = read_texture_bytes(world, path);
    if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
        cache.record_archive_stats(archive_stats);
    }
    let Some(bytes) = bytes else {
        if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
            cache.record_load_failure();
        }
        return None;
    };
    if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
        cache.record_decode_call();
    }
    let Ok(img) = image::load_from_memory(&bytes) else {
        if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
            cache.record_load_failure();
        }
        return None;
    };
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
            cache.record_load_failure();
        }
        return None;
    }
    if constraints
        .max_extent
        .is_some_and(|max| width > max || height > max)
    {
        bevy::log::warn!(
            "USD texture {path} ({width}x{height}) exceeds the active device extent; skipping derived composition"
        );
        if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
            cache.record_load_failure();
        }
        return None;
    }
    Some(rgba)
}

fn finalize_derived_image(
    world: &mut World,
    key: DerivedTextureKey,
    width: u32,
    height: u32,
    raw_rgba: Vec<u8>,
    is_srgb: bool,
    wrap: [u8; 2],
    constraints: TextureDeviceConstraints,
    channel_flags: [bool; 2],
) -> Handle<Image> {
    let format = if is_srgb {
        TextureFormat::Rgba8UnormSrgb
    } else {
        TextureFormat::Rgba8Unorm
    };
    let mut bevy_image = Image::new(
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        raw_rgba,
        format,
        RenderAssetUsages::default(),
    );
    sampling::finalize(&mut bevy_image, is_srgb, false);
    sampling::apply_wrap(&mut bevy_image, wrap, constraints.border_supported);

    let handle = intern_decoded_image(world, bevy_image, wrap, false);
    if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
        cache.derived_textures.insert(
            key,
            DerivedTextureEntry {
                handle: handle.clone(),
                channel_flags,
            },
        );
    }
    handle
}

fn synthesize_white_opacity_image(
    world: &mut World,
    key: DerivedTextureKey,
    opacity_img: &RgbaImage,
    opacity_channel: Option<TextureChannel>,
    wrap: [u8; 2],
    constraints: TextureDeviceConstraints,
) -> Option<Handle<Image>> {
    let (width, height) = opacity_img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let default_alpha = opacity_channel.is_none() && image_has_varying_alpha(opacity_img);
    let mut raw = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for px in opacity_img.as_raw().chunks_exact(4) {
        let alpha = extract_channel([px[0], px[1], px[2], px[3]], opacity_channel, default_alpha);
        raw.extend_from_slice(&[255, 255, 255, alpha]);
    }
    Some(finalize_derived_image(
        world,
        key,
        width,
        height,
        raw,
        true,
        wrap,
        constraints,
        [false, false],
    ))
}

fn lookup_derived(
    world: &mut World,
    key: &DerivedTextureKey,
    wrap: [u8; 2],
    constraints: TextureDeviceConstraints,
) -> Option<DerivedTextureEntry> {
    let entry = world
        .get_resource::<UsdTextureCache>()
        .and_then(|cache| cache.derived_textures.get(key).cloned());
    let alive = entry.as_ref().is_some_and(|entry| {
        world
            .get_resource::<Assets<Image>>()
            .and_then(|images| images.get(&entry.handle))
            .is_some_and(|image| constraints.is_compatible(image, wrap))
    });
    if let Some(mut cache) = world.get_resource_mut::<UsdTextureCache>() {
        cache.stats.lookups += 1;
        if alive {
            cache.stats.hits += 1;
            return entry;
        }
        if entry.is_some() {
            cache.stats.stale_handles += 1;
        }
        cache.stats.misses += 1;
    }
    None
}

/// Resolve `StandardMaterial::base_color_texture`, preserving RGBA alpha on
/// same-texture `outputs:a` bindings and compositing separate or diffuse-less
/// `opacity_texture` maps into the alpha channel.
pub(super) fn resolve_base_color_texture(
    world: &mut World,
    diffuse_texture: Option<&str>,
    diffuse_wrap: [u8; 2],
    opacity_texture: Option<&str>,
    opacity_wrap: [u8; 2],
    opacity_channel: Option<TextureChannel>,
) -> Option<Handle<Image>> {
    let Some(opacity_path) = opacity_texture else {
        let diffuse_path = diffuse_texture?;
        return resolve_sampled_texture(world, diffuse_path, true, false, diffuse_wrap);
    };

    // Fast zero-copy path: diffuse and opacity reference the same RGBA asset
    // with opacity sampling its alpha channel and matching sampler wrap.
    if let Some(diffuse_path) = diffuse_texture
        && diffuse_path == opacity_path
        && diffuse_wrap == opacity_wrap
        && matches!(
            opacity_channel,
            Some(TextureChannel::A | TextureChannel::Rgba)
        )
    {
        return resolve_sampled_texture(world, diffuse_path, true, false, diffuse_wrap);
    }

    let target_wrap = if diffuse_texture.is_some() {
        diffuse_wrap
    } else {
        opacity_wrap
    };
    let constraints = device_constraints(world);
    let key = DerivedTextureKey::BaseColorOpacity {
        diffuse_path: diffuse_texture.map(str::to_owned),
        opacity_path: opacity_path.to_owned(),
        opacity_channel,
        wrap: target_wrap,
    };
    if let Some(entry) = lookup_derived(world, &key, target_wrap, constraints) {
        return Some(entry.handle);
    }

    let opacity_rgba = decode_rgba_source(world, opacity_path, constraints);
    match (diffuse_texture, opacity_rgba) {
        (Some(diffuse_path), None) => {
            resolve_sampled_texture(world, diffuse_path, true, false, diffuse_wrap)
        }
        (None, None) => None,
        (None, Some(opacity_img)) => synthesize_white_opacity_image(
            world,
            key,
            &opacity_img,
            opacity_channel,
            target_wrap,
            constraints,
        ),
        (Some(diffuse_path), Some(opacity_img)) => {
            let same_source = diffuse_path == opacity_path;
            let diffuse_img = if same_source {
                opacity_img.clone()
            } else {
                match decode_rgba_source(world, diffuse_path, constraints) {
                    Some(img) => img,
                    None => {
                        return synthesize_white_opacity_image(
                            world,
                            key,
                            &opacity_img,
                            opacity_channel,
                            target_wrap,
                            constraints,
                        );
                    }
                }
            };
            let (dw, dh) = diffuse_img.dimensions();
            let (ow, oh) = opacity_img.dimensions();
            let width = dw.max(ow);
            let height = dh.max(oh);
            if width == 0 || height == 0 {
                return None;
            }
            let aligned_diffuse = if (dw, dh) == (width, height) {
                diffuse_img
            } else {
                resize(&diffuse_img, width, height, FilterType::Triangle)
            };
            let aligned_opacity = if (ow, oh) == (width, height) {
                opacity_img
            } else {
                resize(&opacity_img, width, height, FilterType::Triangle)
            };
            let default_alpha =
                opacity_channel.is_none() && image_has_varying_alpha(&aligned_opacity);
            let mut raw = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for (d_px, o_px) in aligned_diffuse
                .as_raw()
                .chunks_exact(4)
                .zip(aligned_opacity.as_raw().chunks_exact(4))
            {
                let alpha = extract_channel(
                    [o_px[0], o_px[1], o_px[2], o_px[3]],
                    opacity_channel,
                    default_alpha,
                );
                raw.extend_from_slice(&[d_px[0], d_px[1], d_px[2], alpha]);
            }
            Some(finalize_derived_image(
                world,
                key,
                width,
                height,
                raw,
                true,
                target_wrap,
                constraints,
                [false, false],
            ))
        }
    }
}

/// Resolve `StandardMaterial::metallic_roughness_texture` per Bevy/glTF
/// convention: linear RGBA8 with roughness in Green (`G`) and metallic in Blue
/// (`B`), filling any untextured channel with `255` so scalar multipliers stay
/// exact.
///
/// Returns `(handle, roughness_loaded, metallic_loaded)`.
pub(super) fn resolve_metallic_roughness_texture(
    world: &mut World,
    roughness_texture: Option<&str>,
    roughness_wrap: [u8; 2],
    roughness_channel: Option<TextureChannel>,
    metallic_texture: Option<&str>,
    metallic_wrap: [u8; 2],
    metallic_channel: Option<TextureChannel>,
) -> (Option<Handle<Image>>, bool, bool) {
    if roughness_texture.is_none() && metallic_texture.is_none() {
        return (None, false, false);
    }

    // Fast path: already glTF-packed metallicRoughness texture (G=roughness, B=metallic).
    if let (Some(r_path), Some(m_path)) = (roughness_texture, metallic_texture)
        && r_path == m_path
        && roughness_wrap == metallic_wrap
        && roughness_channel == Some(TextureChannel::G)
        && metallic_channel == Some(TextureChannel::B)
    {
        return match resolve_sampled_texture(world, r_path, false, false, roughness_wrap) {
            Some(handle) => (Some(handle), true, true),
            None => (None, false, false),
        };
    }

    let target_wrap = if roughness_texture.is_some() {
        roughness_wrap
    } else {
        metallic_wrap
    };
    let constraints = device_constraints(world);
    let key = DerivedTextureKey::MetallicRoughness {
        roughness_path: roughness_texture.map(str::to_owned),
        roughness_channel,
        metallic_path: metallic_texture.map(str::to_owned),
        metallic_channel,
        wrap: target_wrap,
    };
    if let Some(entry) = lookup_derived(world, &key, target_wrap, constraints) {
        return (
            Some(entry.handle),
            entry.channel_flags[0],
            entry.channel_flags[1],
        );
    }

    let roughness_img = roughness_texture.and_then(|p| decode_rgba_source(world, p, constraints));
    let metallic_img = if let (Some(r_path), Some(m_path)) = (roughness_texture, metallic_texture)
        && r_path == m_path
    {
        roughness_img.clone()
    } else {
        metallic_texture.and_then(|p| decode_rgba_source(world, p, constraints))
    };

    let (width, height) = match (&roughness_img, &metallic_img) {
        (Some(r), Some(m)) => (r.width().max(m.width()), r.height().max(m.height())),
        (Some(r), None) => r.dimensions(),
        (None, Some(m)) => m.dimensions(),
        (None, None) => return (None, false, false),
    };
    if width == 0 || height == 0 {
        return (None, false, false);
    }

    let aligned_roughness = roughness_img.map(|img| {
        if img.dimensions() == (width, height) {
            img
        } else {
            resize(&img, width, height, FilterType::Triangle)
        }
    });
    let aligned_metallic = metallic_img.map(|img| {
        if img.dimensions() == (width, height) {
            img
        } else {
            resize(&img, width, height, FilterType::Triangle)
        }
    });

    let has_roughness = aligned_roughness.is_some();
    let has_metallic = aligned_metallic.is_some();
    let pixel_count = (width as usize) * (height as usize);
    let mut raw = Vec::with_capacity(pixel_count * 4);
    match (&aligned_roughness, &aligned_metallic) {
        (Some(r_img), Some(m_img)) => {
            for (r_px, m_px) in r_img
                .as_raw()
                .chunks_exact(4)
                .zip(m_img.as_raw().chunks_exact(4))
            {
                let g = extract_channel(
                    [r_px[0], r_px[1], r_px[2], r_px[3]],
                    roughness_channel,
                    false,
                );
                let b = extract_channel(
                    [m_px[0], m_px[1], m_px[2], m_px[3]],
                    metallic_channel,
                    false,
                );
                raw.extend_from_slice(&[255, g, b, 255]);
            }
        }
        (Some(r_img), None) => {
            for r_px in r_img.as_raw().chunks_exact(4) {
                let g = extract_channel(
                    [r_px[0], r_px[1], r_px[2], r_px[3]],
                    roughness_channel,
                    false,
                );
                raw.extend_from_slice(&[255, g, 255, 255]);
            }
        }
        (None, Some(m_img)) => {
            for m_px in m_img.as_raw().chunks_exact(4) {
                let b = extract_channel(
                    [m_px[0], m_px[1], m_px[2], m_px[3]],
                    metallic_channel,
                    false,
                );
                raw.extend_from_slice(&[255, 255, b, 255]);
            }
        }
        (None, None) => return (None, false, false),
    }

    let handle = finalize_derived_image(
        world,
        key,
        width,
        height,
        raw,
        false,
        target_wrap,
        constraints,
        [has_roughness, has_metallic],
    );
    (Some(handle), has_roughness, has_metallic)
}

/// Resolve `StandardMaterial::occlusion_texture` (Bevy samples the Red
/// channel). Swizzles into Red when a USD shader connects a non-Red output
/// channel (`outputs:g`, `outputs:b`, or `outputs:a`).
pub(super) fn resolve_occlusion_texture(
    world: &mut World,
    occlusion_texture: &str,
    wrap: [u8; 2],
    channel: Option<TextureChannel>,
) -> Option<Handle<Image>> {
    if !matches!(
        channel,
        Some(TextureChannel::G | TextureChannel::B | TextureChannel::A)
    ) {
        return resolve_sampled_texture(world, occlusion_texture, false, false, wrap);
    }

    let constraints = device_constraints(world);
    let key = DerivedTextureKey::SingleChannelSwizzle {
        path: occlusion_texture.to_owned(),
        channel: channel.unwrap_or(TextureChannel::R),
        wrap,
    };
    if let Some(entry) = lookup_derived(world, &key, wrap, constraints) {
        return Some(entry.handle);
    }

    let img = decode_rgba_source(world, occlusion_texture, constraints)?;
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut raw = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for px in img.as_raw().chunks_exact(4) {
        let value = extract_channel([px[0], px[1], px[2], px[3]], channel, false);
        raw.extend_from_slice(&[value, value, value, 255]);
    }
    Some(finalize_derived_image(
        world,
        key,
        width,
        height,
        raw,
        false,
        wrap,
        constraints,
        [false, false],
    ))
}
