//! GPU material-filled solid section caps, owned by clipping.
use bevy::asset::{load_internal_asset, uuid_handle};
use bevy::camera::visibility::VisibilitySystems;
use bevy::core_pipeline::core_3d::{main_opaque_pass_3d, main_transparent_pass_3d};
use bevy::core_pipeline::{Core3d, Core3dSystems};
use bevy::pbr::prepare_mesh_view_bind_groups;
use bevy::prelude::*;
use bevy::render::{ExtractSchedule, Render, RenderApp, RenderSystems};
use bevy::shader::Shader;
use bevy::transform::TransformSystems;

mod embedded;
mod picking;
mod pipeline;
mod render;
mod source;
mod topology;

pub(crate) use picking::pick_section_caps_matching;
pub(crate) use source::{CapCandidates, CapRuntimeStatus};

const CAP_STENCIL_SHADER: Handle<Shader> = uuid_handle!("bf6e91b2-6da2-4445-9834-b2b601a5c9e7");
const CAP_COMPOSITE_SHADER: Handle<Shader> = uuid_handle!("bf6e91b2-6da2-4445-9834-b2b601a5c9e8");

/// PostUpdate system set for section-cap candidate collection and status publication.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CapCollectionSet;

/// Core3d system set for solid section-cap stencil and PBR composite passes.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SectionCapsRenderSet;

pub(crate) struct SectionCapsPlugin;
impl Plugin for SectionCapsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<CapCandidates>()
            .init_resource::<CapRuntimeStatus>()
            .add_systems(
                PostUpdate,
                source::collect_caps
                    .in_set(CapCollectionSet)
                    .after(TransformSystems::Propagate)
                    .after(VisibilitySystems::MarkNewlyHiddenEntitiesInvisible),
            );
        if app.get_sub_app(RenderApp).is_none() {
            return;
        }
        load_internal_asset!(
            app,
            CAP_STENCIL_SHADER,
            "../../../../../../assets/shaders/section_caps.wesl",
            Shader::from_wesl
        );
        load_internal_asset!(
            app,
            CAP_COMPOSITE_SHADER,
            "../../../../../../assets/shaders/section_caps_composite.wesl",
            Shader::from_wesl
        );
        app.sub_app_mut(RenderApp)
            .init_resource::<CapCandidates>()
            .configure_sets(
                Core3d,
                SectionCapsRenderSet
                    .before(crate::viewport::navigation::selection::SelectionOutlineRenderSet),
            )
            .add_systems(ExtractSchedule, render::extract_caps)
            .add_systems(
                Render,
                render::prepare_caps
                    .in_set(RenderSystems::PrepareBindGroups)
                    .after(prepare_mesh_view_bind_groups),
            )
            .add_systems(
                Core3d,
                render::render_caps
                    .in_set(SectionCapsRenderSet)
                    .after(main_opaque_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
    }
}
