//! Composites each complete group from a reusable per-view coverage mask.

use std::collections::HashMap;

use bevy::asset::{load_internal_asset, uuid_handle};
use bevy::camera::{MainPassResolutionOverride, Viewport};
use bevy::core_pipeline::FullscreenShader;
use bevy::prelude::*;
use bevy::render::camera::ExtractedCamera;
use bevy::render::render_phase::ViewSortedRenderPhases;
use bevy::render::render_resource::{
    BindGroup, BindGroupEntries, BindGroupLayoutDescriptor, BindGroupLayoutEntries,
    CachedRenderPipelineId, ColorTargetState, ColorWrites, FragmentState, MultisampleState,
    PipelineCache, RenderPassDescriptor, RenderPipelineDescriptor, ShaderStages, ShaderType,
    TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType, TextureUsages,
    UniformBuffer, binding_types,
};
use bevy::render::renderer::{RenderContext, RenderDevice, RenderQueue};
use bevy::render::texture::{CachedTexture, TextureCache};
use bevy::render::view::{ExtractedView, ViewDepthStencilTexture, ViewTarget};
use bevy::render::{Render, RenderApp, RenderSystems};
use bevy::shader::Shader;

use super::{ExtractedSelectionOutline, MASK_FORMAT, SelectionMaskItem};
use crate::viewport::navigation::selection::outline::SELECTION_OUTLINE_WIDTH;

const COMPOSITE_SHADER: Handle<Shader> = uuid_handle!("bf6e91b2-6da2-4445-9834-b2b601a5c9e6");

pub(super) struct SelectionCompositePlugin;

impl Plugin for SelectionCompositePlugin {
    fn build(&self, app: &mut App) {
        load_internal_asset!(
            app,
            COMPOSITE_SHADER,
            "../../../../../../assets/shaders/selection_outline_composite.wesl",
            Shader::from_wesl
        );
        app.sub_app_mut(RenderApp).add_systems(
            Render,
            prepare_outline_views.in_set(RenderSystems::PrepareBindGroups),
        );
    }
}

#[derive(Component)]
pub(super) struct OutlineView {
    pub(super) mask: CachedTexture,
    frame: u64,
    binding: BindGroup,
    pipeline: CachedRenderPipelineId,
}

impl OutlineView {
    pub(super) fn is_ready(&self, cache: &PipelineCache, frame: u64) -> bool {
        self.frame == frame && cache.get_render_pipeline(self.pipeline).is_some()
    }

    pub(super) fn composite(
        &self,
        world: &World,
        target: &ViewTarget,
        context: &mut RenderContext,
        viewport: Option<&Viewport>,
    ) -> bool {
        let cache = world.resource::<PipelineCache>();
        let Some(pipeline) = cache.get_render_pipeline(self.pipeline) else {
            trace!(state = ?cache.get_render_pipeline_state(self.pipeline), "outline composite pipeline is pending");
            return false;
        };
        trace!("compositing outline mask");
        let mut pass = context.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("selection_outline_composite"),
            color_attachments: &[Some(target.get_color_attachment())],
            ..default()
        });
        if let Some(viewport) = viewport {
            pass.set_camera_viewport(viewport);
        }
        pass.set_render_pipeline(pipeline);
        pass.set_bind_group(0, &self.binding, &[]);
        pass.draw(0..3, 0..1);
        true
    }
}

#[derive(ShaderType, Clone)]
struct OutlineUniform {
    color: Vec4,
    viewport: IVec4,
    radius: f32,
}

#[derive(bevy::ecs::system::SystemParam)]
struct CompositeGpu<'w> {
    device: Res<'w, RenderDevice>,
    queue: Res<'w, RenderQueue>,
    cache: Res<'w, PipelineCache>,
    fullscreen: Res<'w, FullscreenShader>,
    textures: ResMut<'w, TextureCache>,
}

fn prepare_outline_views(
    mut commands: Commands,
    outline: Res<ExtractedSelectionOutline>,
    phases: Res<ViewSortedRenderPhases<SelectionMaskItem>>,
    views: Query<(
        Entity,
        &ExtractedView,
        &ExtractedCamera,
        &ViewTarget,
        &ViewDepthStencilTexture,
        Option<&MainPassResolutionOverride>,
        Option<&OutlineView>,
    )>,
    mut gpu: CompositeGpu,
    mut pipelines: Local<
        HashMap<(TextureFormat, u32), (CachedRenderPipelineId, BindGroupLayoutDescriptor)>,
    >,
) {
    for (entity, extracted, camera, target, depth, resolution, existing) in &views {
        let Some(phase) = phases
            .get(&extracted.retained_view_entity)
            .filter(|phase| !phase.items.is_empty())
        else {
            if existing.is_some() {
                commands.entity(entity).remove::<OutlineView>();
            }
            continue;
        };
        if !phase
            .items
            .values()
            .any(|item| gpu.cache.get_render_pipeline(item.pipeline).is_some())
        {
            if existing.is_some() {
                commands.entity(entity).remove::<OutlineView>();
            }
            continue;
        }
        let depth = depth.texture();
        let samples = depth.sample_count();
        let size = depth.size();
        let output = target
            .sampled_main_texture()
            .unwrap_or_else(|| target.main_texture());
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if !matches!(samples, 1 | 4)
            || size.width == 0
            || size.height == 0
            || size.width > limit
            || size.height > limit
            || size.depth_or_array_layers != 1
            || output.sample_count() != samples
            || output.size() != size
        {
            if existing.is_some() {
                commands.entity(entity).remove::<OutlineView>();
            }
            continue;
        }
        let viewport = Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution);
        let default_size = UVec2::new(size.width, size.height);
        let (origin, extent) = viewport.map_or((UVec2::ZERO, default_size), |viewport| {
            (viewport.physical_position, viewport.physical_size)
        });
        if extent.x == 0 || extent.y == 0 || origin.saturating_add(extent).cmpgt(default_size).any()
        {
            commands.entity(entity).remove::<OutlineView>();
            continue;
        }
        let mask = gpu.textures.get(
            &gpu.device,
            TextureDescriptor {
                label: Some("selection_outline_membership"),
                size,
                mip_level_count: 1,
                sample_count: samples,
                dimension: TextureDimension::D2,
                format: MASK_FORMAT,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let (pipeline, layout) = pipelines
            .entry((target.main_texture_format(), samples))
            .or_insert_with(|| composite_pipeline(&gpu, target.main_texture_format(), samples));
        let scale = outline
            .camera_scale
            .get(&extracted.retained_view_entity.main_entity)
            .copied()
            .unwrap_or(1.0);
        let presentation_height = camera.physical_viewport_size.unwrap_or(extent).y.max(1);
        let internal_scale = extent.y as f32 / presentation_height as f32;
        let mut uniform = UniformBuffer::from(OutlineUniform {
            color: Vec4::from_array(outline.color.to_f32_array()),
            viewport: IVec4::new(
                origin.x as i32,
                origin.y as i32,
                extent.x as i32,
                extent.y as i32,
            ),
            radius: (SELECTION_OUTLINE_WIDTH * scale * internal_scale).clamp(1.0, 8.0),
        });
        uniform.write_buffer(&gpu.device, &gpu.queue);
        let Some(uniform) = uniform.binding() else {
            if existing.is_some() {
                commands.entity(entity).remove::<OutlineView>();
            }
            continue;
        };
        let binding = gpu.device.create_bind_group(
            "selection_outline_composite",
            &gpu.cache.get_bind_group_layout(layout),
            &BindGroupEntries::sequential((&mask.default_view, uniform)),
        );
        commands.entity(entity).insert(OutlineView {
            mask,
            frame: outline.frame,
            binding,
            pipeline: *pipeline,
        });
    }
}

fn composite_pipeline(
    gpu: &CompositeGpu,
    target: TextureFormat,
    samples: u32,
) -> (CachedRenderPipelineId, BindGroupLayoutDescriptor) {
    let sample_type = TextureSampleType::Float { filterable: false };
    let texture = if samples > 1 {
        binding_types::texture_2d_multisampled(sample_type)
    } else {
        binding_types::texture_2d(sample_type)
    };
    let layout = BindGroupLayoutDescriptor::new(
        "selection_outline_composite",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture,
                binding_types::uniform_buffer::<OutlineUniform>(false),
            ),
        ),
    );
    let shader_defs = if samples > 1 {
        vec!["MASK_MULTISAMPLED".into()]
    } else {
        Vec::new()
    };
    let pipeline = gpu.cache.queue_render_pipeline(RenderPipelineDescriptor {
        label: Some("selection_outline_composite".into()),
        layout: vec![layout.clone()],
        vertex: gpu.fullscreen.to_vertex_state(),
        fragment: Some(FragmentState {
            shader: COMPOSITE_SHADER,
            shader_defs,
            targets: vec![Some(ColorTargetState {
                format: target,
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
            ..default()
        }),
        multisample: MultisampleState {
            count: samples,
            ..default()
        },
        ..default()
    });
    (pipeline, layout)
}
