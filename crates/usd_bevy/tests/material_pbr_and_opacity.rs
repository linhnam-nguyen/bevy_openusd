//! Integration tests for USD texture output channel preservation, truthful
//! `AlphaMode` selection, opacity compositing into `base_color_texture`,
//! roughness/metallic G/B packing, occlusion channel swizzling, and derived
//! texture caching.

use std::path::Path;

use bevy::asset::Assets;
use bevy::image::Image;
use bevy::mesh::Mesh;
use bevy::pbr::{MeshMaterial3d, StandardMaterial};
use bevy::prelude::*;
use bevy::render::render_resource::TextureFormat;
use usd_bevy::read::shade::{TextureChannel, read_preview_material};
use usd_bevy::route::material::{UsdMaterialCache, UsdTextureCache};
use usd_bevy::{LiveStage, LiveStagePlugin, UsdPlugin, UsdPrimRef, UsdSnippet};

fn write_rgba_png(path: &Path, width: u32, height: u32, pixel: [u8; 4]) {
    let mut buf = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for _ in 0..(width * height) {
        buf.extend_from_slice(&pixel);
    }
    image::save_buffer(path, &buf, width, height, image::ColorType::Rgba8).expect("write png");
}

fn usd_asset_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn project_single_mesh_material(usda: &str) -> (App, StandardMaterial) {
    let stage = UsdSnippet::new(usda).open_stage().expect("snippet opens");
    let mut app = App::new();
    app.add_plugins(UsdPlugin)
        .add_plugins(LiveStagePlugin)
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<StandardMaterial>>();
    app.world_mut().insert_non_send(LiveStage::new(stage));
    app.update();

    let mut query = app
        .world_mut()
        .query::<(&UsdPrimRef, &MeshMaterial3d<StandardMaterial>)>();
    let handle = query
        .iter(app.world())
        .find_map(|(prim, mat)| (prim.path == "/Quad").then(|| mat.0.clone()))
        .expect("material bound on /Quad");
    let material = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(&handle)
        .expect("material asset")
        .clone();
    (app, material)
}

#[test]
fn same_texture_rgba_diffuse_and_opacity_outputs_a_preserves_alpha_and_blend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tex_path = dir.path().join("wing_rgba.png");
    write_rgba_png(&tex_path, 4, 4, [200, 100, 50, 128]);
    let tex = usd_asset_path(&tex_path);

    let usda = format!(
        r#"#usda 1.0
def Material "WingMat" {{
    token outputs:surface.connect = </WingMat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor.connect = </WingMat/Tex.outputs:rgb>
        float inputs:opacity.connect = </WingMat/Tex.outputs:a>
        token outputs:surface
    }}
    def Shader "Tex" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{tex}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float3 outputs:rgb
        float outputs:a
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </WingMat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    );

    let (app, material) = project_single_mesh_material(&usda);
    let descriptor = {
        let live = app.world().get_non_send::<LiveStage>().expect("live stage");
        read_preview_material(&live.stage, &openusd::sdf::path("/WingMat").unwrap())
            .expect("read ok")
            .expect("descriptor")
    };
    assert_eq!(
        descriptor.texture_channels.get("diffuseColor"),
        Some(&TextureChannel::Rgb)
    );
    assert_eq!(
        descriptor.texture_channels.get("opacity"),
        Some(&TextureChannel::A)
    );
    assert_eq!(material.alpha_mode, AlphaMode::Blend);
    let image = app
        .world()
        .resource::<Assets<Image>>()
        .get(material.base_color_texture.as_ref().expect("base texture"))
        .expect("image");
    assert_eq!(
        image.texture_descriptor.format,
        TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(
        &image.data.as_ref().expect("data")[..4],
        &[200, 100, 50, 128]
    );
    // Same-texture RGBA fast path decodes once without redundant compositing decode.
    assert_eq!(
        app.world()
            .resource::<UsdTextureCache>()
            .stats()
            .decode_calls,
        1
    );
}

#[test]
fn separate_grayscale_opacity_texture_composites_and_resizes_into_base_color_alpha() {
    let dir = tempfile::tempdir().expect("tempdir");
    let diff_path = dir.path().join("diffuse.png");
    let op_path = dir.path().join("opacity.png");
    write_rgba_png(&diff_path, 2, 2, [220, 40, 20, 255]);
    write_rgba_png(&op_path, 4, 4, [96, 96, 96, 255]);

    let usda = format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor.connect = </Mat/Diff.outputs:rgb>
        float inputs:opacity.connect = </Mat/Op.outputs:r>
        token outputs:surface
    }}
    def Shader "Diff" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float3 outputs:rgb
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#,
        usd_asset_path(&diff_path),
        usd_asset_path(&op_path)
    );

    let (app, material) = project_single_mesh_material(&usda);
    assert_eq!(material.alpha_mode, AlphaMode::Blend);
    let image = app
        .world()
        .resource::<Assets<Image>>()
        .get(material.base_color_texture.as_ref().expect("base texture"))
        .expect("image");
    assert_eq!(
        image.texture_descriptor.format,
        TextureFormat::Rgba8UnormSrgb
    );
    // Max-dimension alignment preserves the higher-resolution 4x4 opacity mask
    // instead of downscaling it to the 2x2 diffuse swatch.
    assert_eq!(image.texture_descriptor.size.width, 4);
    assert_eq!(image.texture_descriptor.size.height, 4);
    assert_eq!(&image.data.as_ref().expect("data")[..4], &[220, 40, 20, 96]);
}

#[test]
fn opacity_texture_without_diffuse_texture_synthesizes_white_rgb_preserving_diffuse_color() {
    let dir = tempfile::tempdir().expect("tempdir");
    let op_path = dir.path().join("mask_rgb.png");
    write_rgba_png(&op_path, 2, 2, [10, 180, 30, 255]);

    let usda = format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.2, 0.6, 0.8)
        float inputs:opacity.connect = </Mat/Op.outputs:g>
        token outputs:surface
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        token inputs:wrapS = "clamp"
        token inputs:wrapT = "clamp"
        float outputs:g
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#,
        usd_asset_path(&op_path)
    );

    let (app, material) = project_single_mesh_material(&usda);
    assert_eq!(material.alpha_mode, AlphaMode::Blend);
    let base = material.base_color.to_srgba();
    assert!((base.red - 0.2).abs() < 1e-4);
    assert!((base.green - 0.6).abs() < 1e-4);
    assert!((base.blue - 0.8).abs() < 1e-4);
    let image = app
        .world()
        .resource::<Assets<Image>>()
        .get(
            material
                .base_color_texture
                .as_ref()
                .expect("synthesized texture"),
        )
        .expect("image");
    assert_eq!(
        image.texture_descriptor.format,
        TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(
        &image.data.as_ref().expect("data")[..4],
        &[255, 255, 255, 180]
    );
}

#[test]
fn alpha_mode_honors_opacity_threshold_and_scalar_opacity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let op_path = dir.path().join("cutout.png");
    write_rgba_png(&op_path, 2, 2, [200, 200, 200, 255]);
    let op = usd_asset_path(&op_path);

    // 1. opacityThreshold > 0.0 -> AlphaMode::Mask
    let (_, masked) = project_single_mesh_material(&format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        float inputs:opacity.connect = </Mat/Op.outputs:r>
        float inputs:opacityThreshold = 0.5
        token outputs:surface
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{op}@
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    ));
    assert_eq!(masked.alpha_mode, AlphaMode::Mask(0.5));

    // 2. opacityThreshold == 0.0 with opacity texture -> AlphaMode::Blend
    let (_, zero_threshold) = project_single_mesh_material(&format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        float inputs:opacity.connect = </Mat/Op.outputs:r>
        float inputs:opacityThreshold = 0.0
        token outputs:surface
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{op}@
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    ));
    assert_eq!(zero_threshold.alpha_mode, AlphaMode::Blend);

    // 3. Scalar opacity < 1.0 without texture -> AlphaMode::Blend
    let (_, scalar_blend) = project_single_mesh_material(
        r#"#usda 1.0
def Material "Mat" {
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor = (0.3, 0.4, 0.5)
        float inputs:opacity = 0.6
        token outputs:surface
    }
}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}
"#,
    );
    assert_eq!(scalar_blend.alpha_mode, AlphaMode::Blend);
    assert!((scalar_blend.base_color.to_srgba().alpha - 0.6).abs() < 1e-4);
}

#[test]
fn roughness_metallic_packing_and_occlusion_swizzle_preserve_authored_channels_and_scalars() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rough_path = dir.path().join("rough.png");
    let metal_path = dir.path().join("metal.png");
    let occ_path = dir.path().join("occ_g.png");
    write_rgba_png(&rough_path, 2, 2, [64, 12, 18, 255]);
    write_rgba_png(&metal_path, 4, 4, [15, 25, 200, 255]);
    write_rgba_png(&occ_path, 2, 2, [10, 111, 20, 255]);
    let rough = usd_asset_path(&rough_path);
    let metal = usd_asset_path(&metal_path);
    let occ = usd_asset_path(&occ_path);

    // Case A: Both roughness (outputs:r = 64) and metallic (outputs:b = 200) textured, plus occlusion (outputs:g = 111).
    let (app_both, mat_both) = project_single_mesh_material(&format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        float inputs:roughness.connect = </Mat/R.outputs:r>
        float inputs:metallic.connect = </Mat/M.outputs:b>
        float inputs:occlusion.connect = </Mat/O.outputs:g>
        token outputs:surface
    }}
    def Shader "R" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{rough}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:r
    }}
    def Shader "M" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{metal}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:b
    }}
    def Shader "O" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{occ}@
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float outputs:g
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    ));
    assert_eq!(mat_both.perceptual_roughness, 1.0);
    assert_eq!(mat_both.metallic, 1.0);
    let mr_img = app_both
        .world()
        .resource::<Assets<Image>>()
        .get(
            mat_both
                .metallic_roughness_texture
                .as_ref()
                .expect("packed mr texture"),
        )
        .expect("mr image");
    assert_eq!(mr_img.texture_descriptor.format, TextureFormat::Rgba8Unorm);
    assert_eq!(mr_img.texture_descriptor.size.width, 4);
    assert_eq!(mr_img.texture_descriptor.size.height, 4);
    assert_eq!(
        &mr_img.data.as_ref().expect("data")[..4],
        &[255, 64, 200, 255]
    );

    let occ_img = app_both
        .world()
        .resource::<Assets<Image>>()
        .get(
            mat_both
                .occlusion_texture
                .as_ref()
                .expect("occlusion texture"),
        )
        .expect("occ image");
    assert_eq!(occ_img.texture_descriptor.format, TextureFormat::Rgba8Unorm);
    assert_eq!(
        &occ_img.data.as_ref().expect("data")[..4],
        &[111, 111, 111, 255]
    );

    // Case B: Only roughness textured, metallic scalar preserved (B = 255).
    let (app_r, mat_r) = project_single_mesh_material(&format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        float inputs:roughness.connect = </Mat/R.outputs:r>
        float inputs:metallic = 0.35
        token outputs:surface
    }}
    def Shader "R" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{rough}@
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    ));
    assert_eq!(mat_r.perceptual_roughness, 1.0);
    assert!((mat_r.metallic - 0.35).abs() < 1e-4);
    let mr_r = app_r
        .world()
        .resource::<Assets<Image>>()
        .get(mat_r.metallic_roughness_texture.as_ref().expect("mr"))
        .expect("mr image");
    assert_eq!(
        &mr_r.data.as_ref().expect("data")[..4],
        &[255, 64, 255, 255]
    );

    // Case C: Only metallic textured, roughness scalar preserved (G = 255).
    let (app_m, mat_m) = project_single_mesh_material(&format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        float inputs:roughness = 0.42
        float inputs:metallic.connect = </Mat/M.outputs:b>
        token outputs:surface
    }}
    def Shader "M" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{metal}@
        float outputs:b
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#
    ));
    assert!((mat_m.perceptual_roughness - 0.42).abs() < 1e-4);
    assert_eq!(mat_m.metallic, 1.0);
    let mr_m = app_m
        .world()
        .resource::<Assets<Image>>()
        .get(mat_m.metallic_roughness_texture.as_ref().expect("mr"))
        .expect("mr image");
    assert_eq!(
        &mr_m.data.as_ref().expect("data")[..4],
        &[255, 255, 200, 255]
    );
}

#[test]
fn derived_texture_cache_invalidates_on_archive_or_texture_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let diff_path = dir.path().join("d.png");
    let op_path = dir.path().join("o.png");
    write_rgba_png(&diff_path, 2, 2, [100, 120, 140, 255]);
    write_rgba_png(&op_path, 2, 2, [40, 40, 40, 255]);

    let usda = format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor.connect = </Mat/Diff.outputs:rgb>
        float inputs:opacity.connect = </Mat/Op.outputs:r>
        token outputs:surface
    }}
    def Shader "Diff" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        float3 outputs:rgb
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#,
        usd_asset_path(&diff_path),
        usd_asset_path(&op_path)
    );

    let (mut app, first_mat) = project_single_mesh_material(&usda);
    let first_tex = first_mat
        .base_color_texture
        .as_ref()
        .expect("first composite")
        .clone();
    assert_eq!(
        &app.world()
            .resource::<Assets<Image>>()
            .get(&first_tex)
            .expect("first img")
            .data
            .as_ref()
            .expect("data")[..4],
        &[100, 120, 140, 40]
    );

    // Overwrite opacity PNG on disk and invalidate stage textures (as happens on stage switch/reload).
    write_rgba_png(&op_path, 2, 2, [210, 210, 210, 255]);
    app.world_mut()
        .resource_mut::<UsdTextureCache>()
        .replace_active_archives([]);
    // Re-run material route on /Quad.
    let quad = {
        let mut q = app.world_mut().query::<(Entity, &UsdPrimRef)>();
        q.iter(app.world())
            .find_map(|(e, p)| (p.path == "/Quad").then_some(e))
            .expect("quad")
    };
    let stage = app
        .world()
        .get_non_send::<LiveStage>()
        .expect("live stage")
        .stage
        .clone();
    let path = openusd::sdf::path("/Quad").unwrap();
    let ctx = usd_bevy::RouteCtx::new(&stage, &path);
    usd_bevy::PrimRoute::project(
        &usd_bevy::route::material::MaterialRoute,
        &ctx,
        app.world_mut(),
        quad,
    );

    let updated_handle = &app
        .world()
        .get::<MeshMaterial3d<StandardMaterial>>(quad)
        .expect("updated mat")
        .0;
    let updated_tex = app
        .world()
        .resource::<Assets<StandardMaterial>>()
        .get(updated_handle)
        .expect("updated asset")
        .base_color_texture
        .as_ref()
        .expect("updated composite");
    assert_ne!(updated_tex, &first_tex);
    assert_eq!(
        &app.world()
            .resource::<Assets<Image>>()
            .get(updated_tex)
            .expect("updated img")
            .data
            .as_ref()
            .expect("data")[..4],
        &[100, 120, 140, 210]
    );
    assert!(
        app.world()
            .resource::<UsdMaterialCache>()
            .stats()
            .descriptor_changes
            >= 1
    );
}

#[test]
fn missing_diffuse_texture_with_valid_opacity_synthesizes_white_rgb_and_alpha() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_diffuse = dir.path().join("does_not_exist.png");
    let op_path = dir.path().join("opacity.png");
    write_rgba_png(&op_path, 3, 3, [144, 144, 144, 255]);

    let usda = format!(
        r#"#usda 1.0
def Material "Mat" {{
    token outputs:surface.connect = </Mat/Surface.outputs:surface>
    def Shader "Surface" {{
        uniform token info:id = "UsdPreviewSurface"
        color3f inputs:diffuseColor.connect = </Mat/Diff.outputs:rgb>
        float inputs:opacity.connect = </Mat/Op.outputs:r>
        token outputs:surface
    }}
    def Shader "Diff" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        float3 outputs:rgb
    }}
    def Shader "Op" {{
        uniform token info:id = "UsdUVTexture"
        asset inputs:file = @{}@
        float outputs:r
    }}
}}
def Mesh "Quad" (prepend apiSchemas = ["MaterialBindingAPI"]) {{
    rel material:binding = </Mat>
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}}
"#,
        usd_asset_path(&missing_diffuse),
        usd_asset_path(&op_path)
    );

    let (app, material) = project_single_mesh_material(&usda);
    assert_eq!(material.alpha_mode, AlphaMode::Blend);
    let image = app
        .world()
        .resource::<Assets<Image>>()
        .get(
            material
                .base_color_texture
                .as_ref()
                .expect("fallback alpha"),
        )
        .expect("image");
    assert_eq!(image.texture_descriptor.size.width, 3);
    assert_eq!(image.texture_descriptor.size.height, 3);
    assert_eq!(
        &image.data.as_ref().expect("data")[..4],
        &[255, 255, 255, 144]
    );
    assert!(
        app.world()
            .resource::<UsdTextureCache>()
            .stats()
            .load_failures
            >= 1
    );
}
