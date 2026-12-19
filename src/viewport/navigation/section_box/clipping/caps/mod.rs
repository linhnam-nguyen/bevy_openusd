//! Restricted raster solid-cap qualification path, owned by clipping.
use bevy::asset::{load_internal_asset, uuid_handle};
use bevy::camera::visibility::VisibilitySystems;
use bevy::core_pipeline::{
    Core3d, Core3dSystems,
    core_3d::{main_opaque_pass_3d, main_transparent_pass_3d},
};
use bevy::prelude::*;
use bevy::render::{ExtractSchedule, Render, RenderApp, RenderSystems};
use bevy::shader::Shader;
use bevy::transform::TransformSystems;

mod embedded;
mod pipeline;
mod render;
mod source;
mod topology;
use source::CapCandidates;
pub(crate) use source::SectionCapQualification;

const CAP_SHADER: Handle<Shader> = uuid_handle!("bf6e91b2-6da2-4445-9834-b2b601a5c9e7");

pub(crate) struct SectionCapsPlugin;
impl Plugin for SectionCapsPlugin {
    fn build(&self, app: &mut App) {
        // A local qualification switch is intentionally not exposed as a
        // supported viewport setting. No automatic enablement or saved state.
        let trial = std::env::var_os("NEMETON_QUALIFY_SECTION_CAPS").is_some_and(|v| v == "1");
        app.insert_resource(SectionCapQualification(trial))
            .init_resource::<CapCandidates>();
        if app.get_sub_app(RenderApp).is_none() {
            return;
        }
        if trial {
            warn!("Section-cap qualification enabled: raw picking unavailable during the trial");
        }
        load_internal_asset!(
            app,
            CAP_SHADER,
            "../../../../../../assets/shaders/section_caps.wgsl",
            Shader::from_wgsl
        );
        // The clipping owner commits after transform propagation and before
        // CheckVisibility. Collect only after that visibility boundary.
        app.add_systems(
            PostUpdate,
            source::collect_caps
                .after(TransformSystems::Propagate)
                .after(VisibilitySystems::CheckVisibility),
        );
        app.sub_app_mut(RenderApp)
            .init_resource::<CapCandidates>()
            .add_systems(ExtractSchedule, render::extract_caps)
            .add_systems(
                Render,
                render::prepare_caps.in_set(RenderSystems::PrepareBindGroups),
            )
            .add_systems(
                Core3d,
                render::render_caps
                    .after(main_opaque_pass_3d)
                    .before(main_transparent_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            );
    }
}
