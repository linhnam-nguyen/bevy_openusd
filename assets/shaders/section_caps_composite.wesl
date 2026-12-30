// Material-matched PBR shading and scene depth composition for section caps.
import bevy_pbr::render::{
    mesh_types::MESH_FLAGS_SHADOW_RECEIVER_BIT,
    mesh_view_bindings as view_bindings,
    pbr_functions::{apply_pbr_lighting, calculate_view, main_pass_post_lighting_processing},
    pbr_types::{STANDARD_MATERIAL_FLAGS_UNLIT_BIT, pbr_input_new},
};

struct CapUniform {
    clip_from_world: mat4x4<f32>,
    world_from_clip: mat4x4<f32>,
    world_from_local: mat4x4<f32>,
    viewport: vec4<f32>,
    plane: vec4<f32>,
    planes: array<vec4<f32>, 12>,
    base_color: vec4<f32>,
    emissive: vec4<f32>,
    reflectance_roughness: vec4<f32>,
    metallic: f32,
    plane_count: u32,
    material_flags: u32,
    _padding: u32,
}

@group(2) @binding(0) var<uniform> cap: CapUniform;
@if(MASK_MULTISAMPLED)
@group(2) @binding(1) var mask_texture: texture_multisampled_2d<f32>;
@if(!MASK_MULTISAMPLED)
@group(2) @binding(1) var mask_texture: texture_2d<f32>;

@vertex
fn fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

struct PlaneHit {
    world: vec3<f32>,
    depth: f32,
}

fn plane_hit(position: vec4<f32>) -> PlaneHit {
    let uv = (position.xy - cap.viewport.xy) / cap.viewport.zw;
    let xy = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let a4 = cap.world_from_clip * vec4(xy, 0.25, 1.0);
    let b4 = cap.world_from_clip * vec4(xy, 0.75, 1.0);
    if abs(a4.w) < 1e-20 || abs(b4.w) < 1e-20 { discard; }
    let a = a4.xyz / a4.w;
    let b = b4.xyz / b4.w;
    let ray = b - a;
    let denominator = dot(cap.plane.xyz, ray);
    if abs(denominator) < 1e-12 { discard; }
    let world = a - ray * ((dot(cap.plane.xyz, a) + cap.plane.w) / denominator);
    for (var i = 0u; i < cap.plane_count; i += 1u) {
        let p = cap.planes[i];
        if dot(p.xyz, world) + p.w < -1e-5 { discard; }
    }
    let clip = cap.clip_from_world * vec4(world, 1.0);
    if clip.w <= 0.0 { discard; }
    let depth = clip.z / clip.w;
    if !(depth >= 0.0 && depth <= 1.0) { discard; }
    return PlaneHit(world, depth);
}

struct CapFragment {
    @location(0) color: vec4<f32>,
    @builtin(frag_depth) depth: f32,
}

@fragment
fn composite(
    @builtin(position) position: vec4<f32>,
@if(MASK_MULTISAMPLED)
    @builtin(sample_index) sample_index: u32,
) -> CapFragment {
@if(MASK_MULTISAMPLED)
    let covered = textureLoad(mask_texture, vec2<i32>(position.xy), i32(sample_index)).r;
@if(!MASK_MULTISAMPLED)
    let covered = textureLoad(mask_texture, vec2<i32>(position.xy), 0).r;
    if covered < 0.5 { discard; }

    let hit = plane_hit(position);
    let normal = normalize(-cap.plane.xyz);

    var pbr_input = pbr_input_new();
    pbr_input.frag_coord = vec4(position.xy, hit.depth, position.w);
    pbr_input.world_position = vec4(hit.world, 1.0);
    pbr_input.world_normal = normal;
    pbr_input.N = normal;
    pbr_input.clearcoat_N = normal;
    pbr_input.is_orthographic = view_bindings::view.clip_from_view[3].w == 1.0;
    pbr_input.V = calculate_view(pbr_input.world_position, pbr_input.is_orthographic);
    pbr_input.flags = MESH_FLAGS_SHADOW_RECEIVER_BIT;

    pbr_input.material.base_color = vec4(cap.base_color.rgb, 1.0);
    pbr_input.material.emissive = cap.emissive;
    pbr_input.material.reflectance = cap.reflectance_roughness.xyz;
    pbr_input.material.perceptual_roughness = cap.reflectance_roughness.w;
    pbr_input.material.metallic = cap.metallic;
    pbr_input.material.flags = cap.material_flags;

    var color: vec4<f32>;
    if (pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u {
        color = apply_pbr_lighting(pbr_input);
    } else {
        color = pbr_input.material.base_color;
    }
    color = main_pass_post_lighting_processing(pbr_input, color);

    var out: CapFragment;
    out.color = vec4(color.rgb, 1.0);
    out.depth = hit.depth;
    return out;
}
