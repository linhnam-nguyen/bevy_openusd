import bevy_pbr::render::{
    forward_io::VertexOutput,
    pbr_fragment::pbr_input_from_standard_material,
    pbr_functions::alpha_discard,
};

@if(VISIBILITY_RANGE_DITHER && !SECTION_CLIP)
import bevy_pbr::render::pbr_functions::visibility_range_dither;

@if(SECTION_CLIP)
struct SectionClipUniform {
    world_to_box: mat4x4<f32>,
    enabled: u32,
    padding: vec3<f32>,
}

@if(SECTION_CLIP)
@group(constants::MATERIAL_BIND_GROUP) @binding(100)
var<uniform> section_clip: SectionClipUniform;

@fragment
fn fragment(in: VertexOutput, @builtin(front_facing) is_front: bool) -> @location(0) vec4<f32> {
@if(SECTION_CLIP) {
    let box_position = section_clip.world_to_box * in.world_position;
    if section_clip.enabled != 0u &&
        (any(box_position.xyz < vec3(-0.5)) || any(box_position.xyz > vec3(0.5))) {
        discard;
    }
}
@if(VISIBILITY_RANGE_DITHER && !SECTION_CLIP)
    visibility_range_dither(in.position, in.visibility_range_dither);

    let material = pbr_input_from_standard_material(in, is_front).material;
    let alpha = alpha_discard(material.flags, material.alpha_cutoff, material.base_color).a;
    // Every draw in this pass belongs to the same explicit group. Equal-depth
    // draws write identical coverage; alpha preserves material sample coverage.
    return vec4<f32>(1.0, 0.0, 0.0, alpha);
}
