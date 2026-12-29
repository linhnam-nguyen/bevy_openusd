use std::path::{Path as FsPath, PathBuf};

use openusd::ar::{
    DefaultResolver, ResolvedPath, Resolver, join_package_relative_path,
    split_package_relative_path_outer,
};
use openusd::sdf::Path;
use openusd::usd::{SchemaBase, Stage};
use openusd::vt::Value;
use openusd_schemas::shade::{Channel, Material, read_preview_surface};
use std::collections::{HashSet, VecDeque};

use crate::read::util::{
    connections_at, default_at, read_asset_path, read_token_or_string, read_vec2f,
};

use super::channels::{
    ColourSetter, MATERIALX_STD_SURFACE_CHANNELS, OMNIPBR_CHANNELS, OMNISURFACE_CHANNELS,
    PREVIEW_CHANNELS, ScalarSetter, TextureSetter,
};
use super::types::{ReadPreviewMaterial, TextureChannel, UvTransform};

/// Read a `Material` prim and return its decoded surface inputs.
pub fn read_preview_material(
    stage: &Stage,
    material: &Path,
) -> anyhow::Result<Option<ReadPreviewMaterial>> {
    let Some((shader, dialect)) = resolve_surface_shader(stage, material)? else {
        return Ok(None);
    };

    let shader_id = read_token_or_string(stage, &shader, "info:id")?;
    let mdl_subid = read_token_or_string(stage, &shader, "info:mdl:sourceAsset:subIdentifier")?;
    let mdl_source = read_asset_path(stage, &shader, "info:mdl:sourceAsset")?;
    let mdl_basename = mdl_source.as_deref().and_then(|p| {
        std::path::Path::new(p)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
    });
    let mdl_id = mdl_subid.as_deref().or(mdl_basename.as_deref());

    let channels: &[(&str, ColourSetter, ScalarSetter, TextureSetter)] = match dialect {
        SurfaceDialect::Mdl => match mdl_id {
            Some("OmniSurface") | Some("OmniSurfaceLite") | Some("OmniSurfaceBase") => {
                OMNISURFACE_CHANNELS
            }
            _ => OMNIPBR_CHANNELS,
        },
        SurfaceDialect::MaterialX => match shader_id.as_deref() {
            Some("ND_standard_surface_surfaceshader") => MATERIALX_STD_SURFACE_CHANNELS,
            _ => PREVIEW_CHANNELS,
        },
        SurfaceDialect::Preview => match shader_id.as_deref() {
            Some("UsdPreviewSurface") | Some("ND_UsdPreviewSurface_surfaceshader") | None => {
                PREVIEW_CHANNELS
            }
            Some("OmniPBR") | Some("OmniPBR_Opacity") | Some("OmniPBR_ClearCoat") => {
                OMNIPBR_CHANNELS
            }
            Some("OmniSurface") | Some("OmniSurfaceLite") | Some("OmniSurfaceBase") => {
                OMNISURFACE_CHANNELS
            }
            Some("ND_standard_surface_surfaceshader") => MATERIALX_STD_SURFACE_CHANNELS,
            _ => return Ok(None),
        },
    };

    let mut out = ReadPreviewMaterial::default();
    if matches!(dialect, SurfaceDialect::Preview)
        && matches!(shader_id.as_deref(), Some("UsdPreviewSurface") | None)
        && let Ok(Some(native_ps)) = read_preview_surface(stage, material)
    {
        apply_native_preview_surface(&mut out, &native_ps);
    }
    for (channel, bind_colour, bind_scalar, bind_texture) in channels {
        let (value, texture) = resolve_channel(stage, material, &shader, channel)?;
        if let Some((tex, wrap, port)) = texture {
            bind_texture(&mut out, tex, wrap, port);
        }
        match value {
            Some(ResolvedValue::Color3(c)) => bind_colour(&mut out, c),
            Some(ResolvedValue::Scalar(s)) => bind_scalar(&mut out, s),
            None => {}
        }
    }
    out.uv_transform = read_uv_transform(stage, material)?;
    Ok(Some(out))
}

fn apply_native_preview_surface(
    out: &mut ReadPreviewMaterial,
    ps: &openusd_schemas::shade::ReadPreviewSurface,
) {
    let color = |ch: &Channel<openusd::gf::Vec3f>| ch.value().map(|v| [v.x, v.y, v.z]);
    let tex = |ch: &Channel<openusd::gf::Vec3f>| {
        ch.texture().map(|a| {
            a.resolved_path()
                .filter(|s| !s.is_empty())
                .unwrap_or(a.as_str())
                .to_string()
        })
    };
    let scalar_tex = |ch: &Channel<f32>| {
        ch.texture().map(|a| {
            a.resolved_path()
                .filter(|s| !s.is_empty())
                .unwrap_or(a.as_str())
                .to_string()
        })
    };
    out.diffuse_color = color(&ps.diffuse_color);
    out.emissive_color = color(&ps.emissive_color);
    out.opacity = ps.opacity.value().copied();
    out.opacity_threshold = ps.opacity_threshold.value().copied();
    out.roughness = ps.roughness.value().copied();
    out.metallic = ps.metallic.value().copied();
    out.ior = ps.ior.value().copied();
    out.diffuse_texture = tex(&ps.diffuse_color);
    out.emissive_texture = tex(&ps.emissive_color);
    out.normal_texture = tex(&ps.normal);
    out.opacity_texture = scalar_tex(&ps.opacity);
    out.roughness_texture = scalar_tex(&ps.roughness);
    out.metallic_texture = scalar_tex(&ps.metallic);
    out.occlusion_texture = scalar_tex(&ps.occlusion);
}

/// Return the composed prim paths that participate in a material's shading
/// network. The walk follows actual USD attribute connections from the
/// resolved surface shader, so network nodes do not need to live below the
/// Material prim in the namespace.
pub fn material_network_dependencies(
    stage: &Stage,
    material: &Path,
) -> anyhow::Result<Vec<String>> {
    let mut dependencies = HashSet::new();
    let mut pending = VecDeque::new();

    let enqueue = |path: Path, dependencies: &mut HashSet<String>, pending: &mut VecDeque<Path>| {
        if dependencies.insert(path.as_str().to_string()) {
            pending.push_back(path);
        }
    };

    enqueue(material.clone(), &mut dependencies, &mut pending);
    if let Some((shader, _)) = resolve_surface_shader(stage, material)? {
        enqueue(shader, &mut dependencies, &mut pending);
    }

    while let Some(prim_path) = pending.pop_front() {
        let prim = stage.prim(prim_path.clone())?;
        for property in prim.property_names()? {
            let property_path = prim_path.append_property(property.as_str())?;
            for target in connections_at(stage, &property_path)? {
                enqueue(target.prim_path(), &mut dependencies, &mut pending);
            }
        }
    }

    let mut dependencies: Vec<_> = dependencies.into_iter().collect();
    dependencies.sort_unstable();
    Ok(dependencies)
}

/// Find a `UsdTransform2d` node in the material's shader network and read its
/// `scale` / `rotation` / `translation` inputs. USD materials generally share a
/// single st transform across textures, so the first one found is applied
/// material-wide. `None` when the network has no transform (identity `st`).
fn read_uv_transform(stage: &Stage, material: &Path) -> anyhow::Result<Option<UvTransform>> {
    for child in stage
        .prim(material.clone())
        .ok()
        .and_then(|p| p.child_names().ok())
        .unwrap_or_default()
    {
        let node = material.append_path(child.as_str())?;
        if read_token_or_string(stage, &node, "info:id")?.as_deref() != Some("UsdTransform2d") {
            continue;
        }
        let mut t = UvTransform::default();
        if let Some(s) = read_vec2f(stage, &node, "inputs:scale")? {
            t.scale = s;
        }
        if let Some(tr) = read_vec2f(stage, &node, "inputs:translation")? {
            t.translation = tr;
        }
        if let Some(Value::Float(r)) = default_at(stage, &node.append_property("inputs:rotation")?)?
        {
            t.rotation_deg = r;
        } else if let Some(Value::Double(r)) =
            default_at(stage, &node.append_property("inputs:rotation")?)?
        {
            t.rotation_deg = r as f32;
        }
        return Ok(Some(t));
    }
    Ok(None)
}

#[derive(Copy, Clone, Debug)]
enum SurfaceDialect {
    Preview,
    MaterialX,
    Mdl,
}

fn resolve_surface_shader(
    stage: &Stage,
    material: &Path,
) -> anyhow::Result<Option<(Path, SurfaceDialect)>> {
    if let Ok(Some(mat)) = Material::get(stage, material.clone()) {
        for (contexts, dialect) in [
            ([""].as_slice(), SurfaceDialect::Preview),
            (["mtlx"].as_slice(), SurfaceDialect::MaterialX),
            (["mdl"].as_slice(), SurfaceDialect::Mdl),
        ] {
            if let Ok(Some(terminal)) = mat.surface_source(contexts)
                && let Some(source) = terminal.sources().first()
                && let Some(shader) = source.shader()
            {
                let dialect = if terminal.render_context().as_str() == "mtlx" {
                    SurfaceDialect::MaterialX
                } else if terminal.render_context().as_str() == "mdl" {
                    SurfaceDialect::Mdl
                } else {
                    dialect
                };
                return Ok(Some((shader.path().clone(), dialect)));
            }
        }
    }
    let outputs = [
        ("outputs:surface", SurfaceDialect::Preview),
        ("outputs:mtlx:surface", SurfaceDialect::MaterialX),
        ("outputs:mdl:surface", SurfaceDialect::Mdl),
    ];
    for (attr_name, dialect) in outputs {
        let attr_path = material.append_property(attr_name)?;
        if let Some(t) = connections_at(stage, &attr_path)?.into_iter().next() {
            return Ok(Some((t.prim_path(), dialect)));
        }
    }
    // Fallback: scan child Shader prims and infer the dialect.
    for child in stage
        .prim(material.clone())
        .ok()
        .and_then(|p| p.child_names().ok())
        .unwrap_or_default()
    {
        let shader = material.append_path(child.as_str())?;
        if stage.prim(shader.clone())?.type_name()?.as_deref() != Some("Shader") {
            continue;
        }
        let shader_id = read_token_or_string(stage, &shader, "info:id")?;
        let mdl_subid = read_token_or_string(stage, &shader, "info:mdl:sourceAsset:subIdentifier")?;
        let mdl_source = read_asset_path(stage, &shader, "info:mdl:sourceAsset")?;
        if mdl_subid.is_some() || mdl_source.is_some() {
            return Ok(Some((shader, SurfaceDialect::Mdl)));
        }
        if matches!(
            shader_id.as_deref(),
            Some("UsdPreviewSurface")
                | Some("ND_UsdPreviewSurface_surfaceshader")
                | Some("OmniPBR")
                | Some("OmniPBR_Opacity")
                | Some("OmniPBR_ClearCoat")
        ) {
            return Ok(Some((shader, SurfaceDialect::Preview)));
        }
        if matches!(
            shader_id.as_deref(),
            Some("ND_standard_surface_surfaceshader")
        ) {
            return Ok(Some((shader, SurfaceDialect::MaterialX)));
        }
    }
    Ok(None)
}

#[derive(Debug)]
enum ResolvedValue {
    Color3([f32; 3]),
    Scalar(f32),
}

type ResolvedTexture = (String, [u8; 2], Option<TextureChannel>);

fn resolve_channel(
    stage: &Stage,
    material: &Path,
    shader: &Path,
    channel: &str,
) -> anyhow::Result<(Option<ResolvedValue>, Option<ResolvedTexture>)> {
    let mat_attr = format!("inputs:{channel}");
    let mat_path = material.append_property(&mat_attr)?;
    let (v, t) = resolve_attr_chain(stage, &mat_path)?;
    if v.is_some() || t.is_some() {
        return Ok((v, t));
    }
    let sh_path = shader.append_property(&mat_attr)?;
    resolve_attr_chain(stage, &sh_path)
}

fn texture_output_channel(connection: &Path) -> Option<TextureChannel> {
    let (_, property) = connection.as_str().rsplit_once('.')?;
    let port = property.strip_prefix("outputs:").unwrap_or(property);
    match port {
        "r" | "x" => Some(TextureChannel::R),
        "g" | "y" => Some(TextureChannel::G),
        "b" | "z" => Some(TextureChannel::B),
        "a" | "w" => Some(TextureChannel::A),
        "rgb" => Some(TextureChannel::Rgb),
        "rgba" => Some(TextureChannel::Rgba),
        _ => None,
    }
}

fn read_texture_wrap(stage: &Stage, prim: &Path) -> anyhow::Result<[u8; 2]> {
    // The supported PNG/JPEG decoder has no USD wrap metadata provider.
    let is_usd_texture =
        read_token_or_string(stage, prim, "info:id")?.as_deref() == Some("UsdUVTexture");
    let mode = |name| -> anyhow::Result<u8> {
        Ok(match read_token_or_string(stage, prim, name)?.as_deref() {
            Some("mirror") => 1,
            Some("clamp") => 2,
            Some("black") => 3,
            None | Some("useMetadata") if is_usd_texture => 3,
            _ => 0,
        })
    };
    Ok([mode("inputs:wrapS")?, mode("inputs:wrapT")?])
}

fn resolve_attr_chain(
    stage: &Stage,
    attr_path: &Path,
) -> anyhow::Result<(Option<ResolvedValue>, Option<ResolvedTexture>)> {
    let mut cur = attr_path.clone();
    for _ in 0..16 {
        if let Some(next) = connections_at(stage, &cur)?.into_iter().next() {
            let prim = next.prim_path();
            match shader_kind(stage, &prim)? {
                ShaderKind::Texture => {
                    let Some(file) = read_texture_file(stage, &prim)? else {
                        return Ok((None, None));
                    };
                    let channel = texture_output_channel(&next);
                    return Ok((
                        None,
                        Some((file, read_texture_wrap(stage, &prim)?, channel)),
                    ));
                }
                ShaderKind::NormalMap => {
                    cur = prim.append_property("inputs:in")?;
                    continue;
                }
                ShaderKind::Constant => {
                    let v_path = prim.append_property("inputs:value")?;
                    return Ok((default_at(stage, &v_path)?.and_then(value_to_preview), None));
                }
                ShaderKind::Multiply | ShaderKind::AddOrSubtract => {
                    cur = prim.append_property("inputs:in1")?;
                    continue;
                }
                ShaderKind::Mix => {
                    cur = prim.append_property("inputs:fg")?;
                    continue;
                }
                ShaderKind::Unknown => {
                    cur = next;
                    continue;
                }
            }
        }
        let default = default_at(stage, &cur)?;
        match default.clone() {
            Some(Value::AssetPath(s)) => {
                return Ok((None, Some((s.as_str().to_string(), [0, 0], None))));
            }
            Some(Value::String(s)) => return Ok((None, Some((s, [0, 0], None)))),
            _ => {}
        }
        return Ok((default.and_then(value_to_preview), None));
    }
    Ok((None, None))
}

enum ShaderKind {
    Texture,
    NormalMap,
    Constant,
    Multiply,
    AddOrSubtract,
    Mix,
    Unknown,
}

fn shader_kind(stage: &Stage, prim: &Path) -> anyhow::Result<ShaderKind> {
    let id = read_token_or_string(stage, prim, "info:id")?;
    Ok(match id.as_deref() {
        Some("UsdUVTexture") => ShaderKind::Texture,
        Some(s) if s.starts_with("ND_image_") => ShaderKind::Texture,
        Some("ND_normalmap") => ShaderKind::NormalMap,
        Some(s) if s.starts_with("ND_constant_") => ShaderKind::Constant,
        Some(s) if s.starts_with("ND_multiply_") => ShaderKind::Multiply,
        Some(s) if s.starts_with("ND_add_") || s.starts_with("ND_subtract_") => {
            ShaderKind::AddOrSubtract
        }
        Some(s) if s.starts_with("ND_mix_") => ShaderKind::Mix,
        _ => ShaderKind::Unknown,
    })
}

fn read_texture_file(stage: &Stage, tex_prim: &Path) -> anyhow::Result<Option<String>> {
    let attribute = stage.prim(tex_prim.clone())?.attribute("inputs:file");
    if let Ok(Some(asset)) = attribute.get::<openusd::sdf::AssetPath>()
        && let Some(resolved) = asset.resolved_path()
    {
        return Ok(Some(resolved.to_owned()));
    }
    let Some(authored) = read_asset_path(stage, tex_prim, "inputs:file")? else {
        return Ok(None);
    };
    Ok(Some(resolve_texture_path(stage, tex_prim, &authored)?))
}

/// Resolve a relative texture against the layer that authors the connected
/// `inputs:file` property. The material cache consumes filesystem paths, while
/// USD stores the authored asset identifier; the property stack supplies the
/// OpenUSD composition anchor needed to bridge those representations.
fn resolve_texture_path(stage: &Stage, tex_prim: &Path, authored: &str) -> anyhow::Result<String> {
    if authored.is_empty() || FsPath::new(authored).is_absolute() || authored.starts_with("anon:") {
        return Ok(authored.to_owned());
    }
    let attr = stage.prim(tex_prim.clone())?.attribute("inputs:file");
    let site = attr
        .resolve_info()
        .ok()
        .and_then(|info| info.spec_site().cloned())
        .or_else(|| attr.property_stack().ok()?.into_iter().next());
    let Some(site) = site else {
        return Ok(authored.to_owned());
    };
    let layer_identifier = site.layer.identifier().to_string();

    // Keep the package owner in the cache identifier. The archive reader uses
    // the exact outer package, so equal inner names in independent USDZ files
    // cannot collide.
    if let Some((outer, inner_layer)) = split_package_relative_path_outer(&layer_identifier) {
        if let Some(packaged) = resolve_packaged_texture(&outer, &inner_layer, authored) {
            return Ok(packaged);
        }
        let resolver = DefaultResolver::with_search_paths(std::iter::empty::<PathBuf>());
        let anchor = ResolvedPath::new(layer_identifier);
        return Ok(resolver.create_identifier(authored, Some(&anchor)));
    }
    if FsPath::new(&layer_identifier)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("usdz"))
    {
        if let Some(packaged) = resolve_packaged_texture(&layer_identifier, "", authored) {
            return Ok(packaged);
        }
        let resolver = DefaultResolver::with_search_paths(std::iter::empty::<PathBuf>());
        let anchor = ResolvedPath::new(layer_identifier);
        return Ok(resolver.create_identifier(authored, Some(&anchor)));
    }

    // Stage's resolver is intentionally private in the pinned OpenUSD Rust
    // API. With a filesystem layer-stack anchor, the official default
    // resolver reproduces the same relative-path rule for the cache reader.
    let resolver = DefaultResolver::with_search_paths(std::iter::empty::<PathBuf>());
    let anchor_path = FsPath::new(&layer_identifier);
    if !anchor_path.exists() {
        return Ok(authored.to_owned());
    }
    let anchor = ResolvedPath::new(layer_identifier);
    let identifier = resolver.create_identifier(authored, Some(&anchor));
    Ok(resolver
        .resolve(&identifier)
        .or_else(|| resolver.resolve(authored))
        .map(|resolved| resolved.to_string())
        .unwrap_or_else(|| authored.to_owned()))
}

fn resolve_packaged_texture(
    outer_package: &str,
    inner_layer: &str,
    authored: &str,
) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    let inner_dir = inner_layer
        .replace('\\', "/")
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_owned())
        .unwrap_or_default();
    for segment in inner_dir.split('/').chain(authored.split(['/', '\\'])) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let inner_path = parts.join("/");
    if inner_path.is_empty() {
        return None;
    }
    let candidate = join_package_relative_path(outer_package, &inner_path);
    let resolver = DefaultResolver::with_search_paths(std::iter::empty::<PathBuf>());
    resolver
        .resolve(&candidate)
        .map(|resolved| resolved.to_string())
        .or(Some(candidate))
}

fn value_to_preview(v: Value) -> Option<ResolvedValue> {
    match v {
        Value::Float(f) => Some(ResolvedValue::Scalar(f)),
        Value::Double(d) => Some(ResolvedValue::Scalar(d as f32)),
        Value::Vec3f(c) => Some(ResolvedValue::Color3([c.x, c.y, c.z])),
        Value::Vec3d(c) => Some(ResolvedValue::Color3([c.x as f32, c.y as f32, c.z as f32])),
        _ => None,
    }
}
