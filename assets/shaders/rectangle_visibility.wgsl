struct Transform {
    clip_from_world: mat4x4<f32>,
    world_from_local: mat4x4<f32>,
    occurrence: vec4<u32>,
}
@group(0) @binding(0) var<uniform> transform: Transform;

@vertex
fn mesh_vertex(@location(0) position: vec3<f32>) -> @builtin(position) vec4<f32> {
    return transform.clip_from_world * (transform.world_from_local * vec4<f32>(position, 1.0));
}

@fragment
fn mesh_fragment() -> @location(0) u32 {
    return transform.occurrence.x;
}
