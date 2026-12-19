// Reverse-Z stencil counting in a separate Depth24PlusStencil8 attachment.
struct CapUniform {
    clip_from_world: mat4x4<f32>,
    world_from_clip: mat4x4<f32>,
    world_from_local: mat4x4<f32>,
    viewport: vec4<f32>,
    plane: vec4<f32>,
    planes: array<vec4<f32>, 12>,
    color: vec4<f32>,
    plane_count: u32,
}
@group(0) @binding(0) var<uniform> cap: CapUniform;
@group(1) @binding(0) var mask_texture: texture_2d<f32>;

@vertex
fn fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@vertex
fn mesh_vertex(@location(0) position: vec3<f32>) -> @builtin(position) vec4<f32> {
    return cap.clip_from_world * cap.world_from_local * vec4(position, 1.0);
}

// Use two finite interior clip-depth samples; infinite perspective far is
// never divided by zero. The plane hit itself is checked against the view.
fn plane_depth(position: vec4<f32>) -> f32 {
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
    return depth;
}

@fragment
fn seed_plane(@builtin(position) position: vec4<f32>) -> @builtin(frag_depth) f32 {
    return plane_depth(position);
}

@fragment
fn fill_mask(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    // The stencil test, not a convex contour approximation, supplies coverage.
    return vec4(1.0);
}

struct CapFragment {
    @location(0) color: vec4<f32>,
    @builtin(frag_depth) depth: f32,
}
@fragment
fn composite(@builtin(position) position: vec4<f32>) -> CapFragment {
    if textureLoad(mask_texture, vec2<i32>(position.xy), 0).r < 0.5 { discard; }
    var out: CapFragment;
    out.depth = plane_depth(position);
    // Original linear base color is the explicitly qualified fallback, not
    // a texture remap or a modification of the authored material.
    out.color = vec4(cap.color.rgb, 1.0);
    return out;
}
