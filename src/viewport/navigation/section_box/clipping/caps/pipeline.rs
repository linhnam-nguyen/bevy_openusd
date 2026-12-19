//! Pipeline specialization for the isolated stencil and actual scene depth.
use super::CAP_SHADER;
use bevy::mesh::VertexBufferLayout;
use bevy::prelude::*;
use bevy::render::render_resource::*;

pub(super) const STENCIL_FORMAT: TextureFormat = TextureFormat::Depth24PlusStencil8;
pub(super) const MASK_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;

#[derive(Clone, ShaderType)]
pub(super) struct CapUniform {
    pub(super) clip_from_world: Mat4,
    pub(super) world_from_clip: Mat4,
    pub(super) world_from_local: Mat4,
    pub(super) viewport: Vec4,
    pub(super) plane: Vec4,
    pub(super) planes: [Vec4; 12],
    pub(super) color: Vec4,
    pub(super) plane_count: u32,
}

#[derive(Clone)]
pub(super) struct CapPipelines {
    pub(super) seed: CachedRenderPipelineId,
    pub(super) count: CachedRenderPipelineId,
    pub(super) mask: CachedRenderPipelineId,
    pub(super) composite: CachedRenderPipelineId,
    pub(super) uniform: BindGroupLayoutDescriptor,
    pub(super) mask_binding: BindGroupLayoutDescriptor,
}

impl CapPipelines {
    pub(super) fn new(cache: &PipelineCache, color: TextureFormat, depth: TextureFormat) -> Self {
        let uniform = BindGroupLayoutDescriptor::new(
            "section_cap_uniform",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::VERTEX_FRAGMENT,
                (binding_types::uniform_buffer::<CapUniform>(false),),
            ),
        );
        let mask_binding = BindGroupLayoutDescriptor::new(
            "section_cap_mask",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::FRAGMENT,
                (binding_types::texture_2d(TextureSampleType::Float {
                    filterable: false,
                }),),
            ),
        );
        let seed = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_seed_plane".into()),
            layout: vec![uniform.clone()],
            vertex: vertex(false),
            fragment: Some(fragment("seed_plane", vec![])),
            primitive: primitive(),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                true,
                CompareFunction::Always,
                StencilState::default(),
            )),
            ..default()
        });
        let count = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_signed_winding".into()),
            layout: vec![uniform.clone()],
            vertex: vertex(true),
            fragment: None,
            primitive: primitive(),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                false,
                CompareFunction::Less,
                counting_stencil(),
            )),
            ..default()
        });
        let mask = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_stencil_mask".into()),
            layout: vec![uniform.clone()],
            vertex: vertex(false),
            fragment: Some(fragment("fill_mask", color_target(MASK_FORMAT))),
            primitive: primitive(),
            depth_stencil: Some(depth_state(
                STENCIL_FORMAT,
                false,
                CompareFunction::Always,
                mask_stencil(),
            )),
            ..default()
        });
        let composite = cache.queue_render_pipeline(RenderPipelineDescriptor {
            label: Some("section_cap_scene_depth".into()),
            layout: vec![uniform.clone(), mask_binding.clone()],
            vertex: vertex(false),
            fragment: Some(fragment("composite", color_target(color))),
            primitive: primitive(),
            depth_stencil: Some(depth_state(
                depth,
                true,
                CompareFunction::GreaterEqual,
                StencilState::default(),
            )),
            ..default()
        });
        Self {
            seed,
            count,
            mask,
            composite,
            uniform,
            mask_binding,
        }
    }
}

fn primitive() -> PrimitiveState {
    PrimitiveState {
        cull_mode: None,
        ..default()
    }
}
fn vertex(mesh: bool) -> VertexState {
    VertexState {
        shader: CAP_SHADER,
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
fn fragment(entry: &'static str, targets: Vec<Option<ColorTargetState>>) -> FragmentState {
    FragmentState {
        shader: CAP_SHADER,
        entry_point: Some(entry.into()),
        targets,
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
