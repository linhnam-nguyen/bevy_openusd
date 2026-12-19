import bevy_pbr::render::{
    pbr_fragment::pbr_input_from_standard_material,
    pbr_functions::alpha_discard,
};

@if(PREPASS_PIPELINE)
import bevy_pbr::{
    prepass::io::{VertexOutput, FragmentOutput},
    deferred::functions::deferred_output,
};
@if(!PREPASS_PIPELINE)
import bevy_pbr::render::{
    forward_io::{VertexOutput, FragmentOutput},
    pbr_functions::{apply_pbr_lighting, main_pass_post_lighting_processing},
    pbr_types::STANDARD_MATERIAL_FLAGS_UNLIT_BIT,
};

struct SectionClipExtension {
    world_to_box: mat4x4<f32>,
    enabled: u32,
    _padding: vec3<f32>,
    world_to_crop: mat4x4<f32>,
    crop_enabled: u32,
    _crop_padding: vec3<f32>,
}

@group(constants::MATERIAL_BIND_GROUP) @binding(100)
var<uniform> section_clip: SectionClipExtension;

struct SurfacePresentation {
    tint: vec4<f32>,
    opacity: f32,
    inspection: u32,
    tint_enabled: u32,
    _padding: u32,
}
@group(constants::MATERIAL_BIND_GROUP) @binding(101)
var<uniform> surface: SurfacePresentation;

@if(MATERIAL_OIT_ENABLED)
import bevy_core_pipeline::oit::draw::oit_draw;
@if(MATERIAL_OIT_ENABLED)
import bevy_pbr::render::pbr_types;

@fragment
fn fragment(
    in: VertexOutput,
    @builtin(front_facing) is_front: bool,
) -> FragmentOutput {
    let box_position = section_clip.world_to_box * vec4(in.world_position.xyz, 1.0);
    let inside_box = all(box_position.xyz >= vec3(-0.5))
        && all(box_position.xyz <= vec3(0.5));
    let crop_position = section_clip.world_to_crop * vec4(in.world_position.xyz, 1.0);
    let inside_crop = all(crop_position.xyz >= vec3(-0.5))
        && all(crop_position.xyz <= vec3(0.5));
    if (section_clip.enabled != 0u && !inside_box) || (section_clip.crop_enabled != 0u && !inside_crop) {
        discard;
    }

    var pbr_input = pbr_input_from_standard_material(in, is_front);
    pbr_input.material.base_color = alpha_discard(
        pbr_input.material.flags,
        pbr_input.material.alpha_cutoff,
        pbr_input.material.base_color,
    );
    if surface.tint_enabled != 0u {
        pbr_input.material.base_color = vec4(surface.tint.rgb, pbr_input.material.base_color.a);
    }

@if(PREPASS_PIPELINE)
    return deferred_output(in, pbr_input);
@else {
    var out: FragmentOutput;
    if (pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u {
        out.color = apply_pbr_lighting(pbr_input);
    } else {
        out.color = pbr_input.material.base_color;
    }
    out.color = main_pass_post_lighting_processing(pbr_input, out.color);
    // Inspection opacity is camera presentation only. The shadow prepass
    // uses the original material flags, alpha, texture and clipping planes.
    if surface.inspection != 0u {
        out.color.a = out.color.a * surface.opacity;
    }
    @if(MATERIAL_OIT_ENABLED) {
        let alpha_mode = pbr_input.material.flags & pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_RESERVED_BITS;
        if surface.inspection != 0u || alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_BLEND {
            oit_draw(in.position, vec4(out.color.rgb * out.color.a, out.color.a));
            discard;
        }
        if alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_PREMULTIPLIED
            || alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_ADD {
            oit_draw(in.position, out.color);
            discard;
        }
    }
    return out;
}
}
