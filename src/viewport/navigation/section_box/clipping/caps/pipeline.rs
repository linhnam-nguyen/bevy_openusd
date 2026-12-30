//! Pipeline specialization for MSAA 1x/4x stencil counting and PBR cap shading.
use super::{CAP_COMPOSITE_SHADER, CAP_STENCIL_SHADER};
use bevy::mesh::VertexBufferLayout;
use bevy::pbr::{
    MeshPipeline, MeshPipelineKey, MeshPipelineViewLayout, MeshPipelineViewLayoutKey,
    TONEMAPPING_LUT_SAMPLER_BINDING_INDEX, TONEMAPPING_LUT_TEXTURE_BINDING_INDEX,
};
use bevy::prelude::*;
use bevy::render::render_resource::{
    BindGroupLayoutDescriptor, BindGroupLayoutEntries, CachedRenderPipelineId, ColorTargetState,
    ColorWrites, CompareFunction, DepthStencilState, FragmentState, MultisampleState,
    PipelineCache, PrimitiveState, RenderPipelineDescriptor, ShaderStages, ShaderType,
    StencilFaceState, StencilOperation, StencilState, TextureFormat, TextureSampleType,
    VertexAttribute, VertexFormat, VertexState, VertexStepMode, binding_types,
};
use bevy::shader::ShaderDefVal;

pub(super) const STENCIL_FORMAT: TextureFormat = TextureFormat::Depth24PlusStencil8;
pub(super) const MASK_FORMAT: TextureFormat = TextureFormat::R8Unorm;

#[derive(Clone, ShaderType)]
pub(super) struct CapUniform {
    pub(super) clip_from_world: Mat4,
    pub(super) world_from_clip: Mat4,
    pub(super) world_from_local: Mat4,
    pub(super) viewport: Vec4,
    pub(super) plane: Vec4,
    pub(super) planes: [Vec4; 12],
    pub(super) base_color: Vec4,
    pub(super) emissive: Vec4,
    pub(super) reflectance_roughness: Vec4,
    pub(super) metallic: f32,
    pub(super) plane_count: u32,
    pub(super) material_flags: u32,
    pub(super) _padding: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct CapPipelineKey {
    pub(super) color_format: TextureFormat,
    pub(super) depth_format: TextureFormat,
    pub(super) sample_count: u32,
    pub(super) view_key: MeshPipelineKey,
    pub(super) unclipped_depth: bool,
}

#[derive(Clone)]
pub(super) struct CapPipelines {
    pub(super) seed: CachedRenderPipelineId,
    pub(super) count: CachedRenderPipelineId,
    pub(super) mask: CachedRenderPipelineId,
    pub(super) composite: CachedRenderPipelineId,
    pub(super) stencil_uniform: BindGroupLayoutDescriptor,
    pub(super) composite_binding: BindGroupLayoutDescriptor,
}

impl CapPipelines {
    pub(super) fn new(
        cache: &PipelineCache,
        mesh_pipeline: &MeshPipeline,
        key: CapPipelineKey,
    ) -> Self {
        let multisampled = key.sample_count > 1;
        let stencil_uniform = BindGroupLayoutDescriptor::new(
            "section_cap_uniform",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::VERTEX_FRAGMENT,
                (binding_types::uniform_buffer::<CapUniform>(true),),
            ),
        );
        let mask_entry = if multisampled {
            binding_types::texture_2d_multisampled(TextureSampleType::Float { filterable: false })
        } else {
            binding_types::texture_2d(TextureSampleType::Float { filterable: false })
        };
        let composite_binding = BindGroupLayoutDescriptor::new(
            "section_cap_composite",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::FRAGMENT,
                (
                    binding_types::uniform_buffer::<CapUniform>(true),
                    mask_entry,
                ),
            ),
        );
        let multisample = MultisampleState {
            count: key.sample_count,
            mask: !0,
            alpha_to_coverage_enabled: false,
        };
        let stencil_defs: Vec<ShaderDefVal> = if multisampled {
            vec!["MASK_MULTISAMPLED".into()]
        } else {
            Vec::new()
        };

        let seed = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_seed_plane".into()),
            layout: vec![stencil_uniform.clone()],
            vertex: stencil_vertex(false),
            fragment: Some(FragmentState {
                shader: CAP_STENCIL_SHADER,
                shader_defs: stencil_defs,
                entry_point: Some("seed_plane".into()),
                targets: vec![],
                ..default()
            }),
            primitive: primitive(false),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                true,
                CompareFunction::Always,
                StencilState::default(),
            )),
            multisample,
            ..default()
        });
        let count = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_signed_winding".into()),
            layout: vec![stencil_uniform.clone()],
            vertex: stencil_vertex(true),
            fragment: None,
            primitive: primitive(key.unclipped_depth),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                false,
                CompareFunction::Less,
                counting_stencil(),
            )),
            multisample,
            ..default()
        });
        let mask = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_stencil_mask".into()),
            layout: vec![stencil_uniform.clone()],
            vertex: stencil_vertex(false),
            fragment: Some(FragmentState {
                shader: CAP_STENCIL_SHADER,
                shader_defs: Vec::new(),
                entry_point: Some("fill_mask".into()),
                targets: color_target(MASK_FORMAT),
                ..default()
            }),
            primitive: primitive(false),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                false,
                CompareFunction::Always,
                mask_stencil(),
            )),
            multisample,
            ..default()
        });

        let view_layout_key = MeshPipelineViewLayoutKey::from(key.view_key);
        let view_layout = mesh_pipeline.get_view_layout(view_layout_key);
        let composite_defs = composite_shader_defs(mesh_pipeline, &view_layout, key);
        let composite = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_pbr_composite".into()),
            layout: vec![
                view_layout.main_layout,
                view_layout.binding_array_layout,
                composite_binding.clone(),
            ],
            vertex: VertexState {
                shader: CAP_COMPOSITE_SHADER,
                shader_defs: composite_defs.clone(),
                entry_point: Some("fullscreen".into()),
                buffers: vec![],
                ..default()
            },
            fragment: Some(FragmentState {
                shader: CAP_COMPOSITE_SHADER,
                shader_defs: composite_defs,
                entry_point: Some("composite".into()),
                targets: color_target(key.color_format),
                ..default()
            }),
            primitive: primitive(false),
            depth_stencil: Some(depth_state(
                key.depth_format,
                true,
                CompareFunction::GreaterEqual,
                StencilState::default(),
            )),
            multisample,
            ..default()
        });

        Self {
            seed,
            count,
            mask,
            composite,
            stencil_uniform,
            composite_binding,
        }
    }
}

fn composite_shader_defs(
    mesh_pipeline: &MeshPipeline,
    view_layout: &MeshPipelineViewLayout,
    key: CapPipelineKey,
) -> Vec<ShaderDefVal> {
    let mut defs = Vec::with_capacity(24);
    let view_key = key.view_key;
    let layout_key = MeshPipelineViewLayoutKey::from(view_key);
    let has_main_binding = |binding: u32| {
        view_layout
            .main_layout
            .entries
            .iter()
            .any(|entry| entry.binding == binding)
    };
    let irradiance_volumes_usable = cfg!(not(target_arch = "wasm32"));

    if key.sample_count > 1 {
        defs.push("MASK_MULTISAMPLED".into());
        defs.push("MULTISAMPLED".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::DEPTH_PREPASS) {
        defs.push("DEPTH_PREPASS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::NORMAL_PREPASS) {
        defs.push("NORMAL_PREPASS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::MOTION_VECTOR_PREPASS) {
        defs.push("MOTION_VECTOR_PREPASS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::DEFERRED_PREPASS) {
        defs.push("DEFERRED_PREPASS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::OIT_ENABLED) && has_main_binding(26) {
        defs.push("OIT_ENABLED".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::CONTACT_SHADOWS) {
        defs.push("CONTACT_SHADOWS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::SCREEN_SPACE_AMBIENT_OCCLUSION) {
        defs.push("SCREEN_SPACE_AMBIENT_OCCLUSION".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::SCREEN_SPACE_REFLECTIONS) {
        defs.push("SCREEN_SPACE_REFLECTIONS".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::ENVIRONMENT_MAP) {
        defs.push("ENVIRONMENT_MAP".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::IRRADIANCE_VOLUME)
        && irradiance_volumes_usable
    {
        defs.push("IRRADIANCE_VOLUME".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::VIEW_TRANSMISSION_TEXTURE) {
        defs.push("VIEW_TRANSMISSION_TEXTURE".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::DISTANCE_FOG) {
        defs.push("DISTANCE_FOG".into());
    }
    if layout_key.contains(MeshPipelineViewLayoutKey::ATMOSPHERE) {
        defs.push("ATMOSPHERE".into());
    }
    if view_key.contains(MeshPipelineKey::TEMPORAL_JITTER) {
        defs.push("TEMPORAL_JITTER".into());
    }

    let view_projection = view_key.intersection(MeshPipelineKey::VIEW_PROJECTION_RESERVED_BITS);
    if view_projection == MeshPipelineKey::VIEW_PROJECTION_NONSTANDARD {
        defs.push("VIEW_PROJECTION_NONSTANDARD".into());
    } else if view_projection == MeshPipelineKey::VIEW_PROJECTION_PERSPECTIVE {
        defs.push("VIEW_PROJECTION_PERSPECTIVE".into());
    } else if view_projection == MeshPipelineKey::VIEW_PROJECTION_ORTHOGRAPHIC {
        defs.push("VIEW_PROJECTION_ORTHOGRAPHIC".into());
    }

    let shadow_filter = view_key.intersection(MeshPipelineKey::SHADOW_FILTER_METHOD_RESERVED_BITS);
    if shadow_filter == MeshPipelineKey::SHADOW_FILTER_METHOD_HARDWARE_2X2 {
        defs.push("SHADOW_FILTER_METHOD_HARDWARE_2X2".into());
    } else if shadow_filter == MeshPipelineKey::SHADOW_FILTER_METHOD_GAUSSIAN {
        defs.push("SHADOW_FILTER_METHOD_GAUSSIAN".into());
    } else if shadow_filter == MeshPipelineKey::SHADOW_FILTER_METHOD_TEMPORAL {
        defs.push("SHADOW_FILTER_METHOD_TEMPORAL".into());
    }

    if view_key.contains(MeshPipelineKey::TONEMAP_IN_SHADER) {
        defs.push("TONEMAP_IN_SHADER".into());
        defs.push(ShaderDefVal::UInt(
            "TONEMAPPING_LUT_TEXTURE_BINDING_INDEX".into(),
            TONEMAPPING_LUT_TEXTURE_BINDING_INDEX,
        ));
        defs.push(ShaderDefVal::UInt(
            "TONEMAPPING_LUT_SAMPLER_BINDING_INDEX".into(),
            TONEMAPPING_LUT_SAMPLER_BINDING_INDEX,
        ));
        let method = view_key.intersection(MeshPipelineKey::TONEMAP_METHOD_RESERVED_BITS);
        if method == MeshPipelineKey::TONEMAP_METHOD_LINEAR {
            defs.push("TONEMAP_METHOD_LINEAR".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_REINHARD {
            defs.push("TONEMAP_METHOD_REINHARD".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_REINHARD_LUMINANCE {
            defs.push("TONEMAP_METHOD_REINHARD_LUMINANCE".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_ACES_FITTED {
            defs.push("TONEMAP_METHOD_ACES_FITTED".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_AGX {
            defs.push("TONEMAP_METHOD_AGX".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_SOMEWHAT_BORING_DISPLAY_TRANSFORM {
            defs.push("TONEMAP_METHOD_SOMEWHAT_BORING_DISPLAY_TRANSFORM".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_BLENDER_FILMIC {
            defs.push("TONEMAP_METHOD_BLENDER_FILMIC".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_TONY_MC_MAPFACE {
            defs.push("TONEMAP_METHOD_TONY_MC_MAPFACE".into());
        } else if method == MeshPipelineKey::TONEMAP_METHOD_PBR_NEUTRAL {
            defs.push("TONEMAP_METHOD_PBR_NEUTRAL".into());
        }
        if view_key.contains(MeshPipelineKey::DEBAND_DITHER) {
            defs.push("DEBAND_DITHER".into());
        }
    }

    if mesh_pipeline.binding_arrays_are_usable {
        defs.push("MULTIPLE_LIGHT_PROBES_IN_ARRAY".into());
        defs.push("MULTIPLE_LIGHTMAPS_IN_ARRAY".into());
    }
    if irradiance_volumes_usable {
        defs.push("IRRADIANCE_VOLUMES_ARE_USABLE".into());
    }
    if mesh_pipeline.clustered_decals_are_usable {
        defs.push("CLUSTERED_DECALS_ARE_USABLE".into());
    }
    if has_main_binding(4) {
        defs.push("PCSS_SAMPLERS_AVAILABLE".into());
    }
    if has_main_binding(34) {
        defs.push("BLUE_NOISE_TEXTURE".into());
    }
    if has_main_binding(35) {
        defs.push("AREA_LIGHT_LUTS".into());
    }
    if has_main_binding(37) {
        defs.push("DFG_LUT".into());
    }

    defs
}

fn primitive(unclipped_depth: bool) -> PrimitiveState {
    PrimitiveState {
        cull_mode: None,
        unclipped_depth,
        ..default()
    }
}

fn stencil_vertex(mesh: bool) -> VertexState {
    VertexState {
        shader: CAP_STENCIL_SHADER,
        entry_point: Some(if mesh { "mesh_vertex" } else { "fullscreen" }.into()),
        buffers: if mesh {
            vec![VertexBufferLayout {
                array_stride: 12,
                step_mode: VertexStepMode::Vertex,
                attributes: vec![VertexAttribute {
                    format: VertexFormat::Float32x3,
                    offset: 0,
                    shader_location: 0,
                }],
            }]
        } else {
            vec![]
        },
        ..default()
    }
}

fn color_target(format: TextureFormat) -> Vec<Option<ColorTargetState>> {
    vec![Some(ColorTargetState {
        format,
        blend: None,
        write_mask: ColorWrites::ALL,
    })]
}

fn depth_state(
    format: TextureFormat,
    write: bool,
    compare: CompareFunction,
    stencil: StencilState,
) -> DepthStencilState {
    DepthStencilState {
        format,
        depth_write_enabled: Some(write),
        depth_compare: Some(compare),
        stencil,
        bias: default(),
    }
}

fn counting_stencil() -> StencilState {
    let face = |pass_op| StencilFaceState {
        compare: CompareFunction::Always,
        fail_op: StencilOperation::Keep,
        depth_fail_op: StencilOperation::Keep,
        pass_op,
    };
    // Reflection reverses both signed counts but does not change nonzero interior.
    StencilState {
        front: face(StencilOperation::IncrementWrap),
        back: face(StencilOperation::DecrementWrap),
        read_mask: 0xff,
        write_mask: 0xff,
    }
}

fn mask_stencil() -> StencilState {
    let face = StencilFaceState {
        compare: CompareFunction::NotEqual,
        fail_op: StencilOperation::Keep,
        depth_fail_op: StencilOperation::Keep,
        pass_op: StencilOperation::Keep,
    };
    StencilState {
        front: face,
        back: face,
        read_mask: 0xff,
        write_mask: 0,
    }
}
