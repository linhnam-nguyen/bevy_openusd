//! Render-host Project activation and LiveStage runtime authority.

use bevy::prelude::App;

pub(crate) mod activation;
pub(super) mod live_stage_runtime;
pub(super) mod runtime_authority;
pub(super) mod runtime_snapshot;

pub(crate) fn install(app: &mut App) {
    app.insert_resource(crate::api::product_stage_lifecycle_hooks());
    live_stage_runtime::install(app);
    activation::install(app);
}

/// Terminal owners may resolve an existing publication lease without updating
/// the application or running a render system. New leases remain forbidden.
pub(crate) fn advance_terminal_publication(world: &mut bevy::prelude::World) {
    runtime_authority::consume_terminal_project_runtime_authority(world);
}

/// The renderer may not relinquish its workspace lease while a deferred
/// canonical activation or a Project publication lease still has authority.
pub(crate) fn renderer_authority_released(world: &bevy::prelude::World) -> bool {
    !world.contains_resource::<activation::PendingCanonicalStageActivation>()
        && world.get_resource::<live_stage_runtime::ProjectRuntimeAuthorityRuntime>()
            .is_none_or(|runtime| runtime.active_lease.is_none())
}

pub(crate) fn stage_presentation_context_from_project(
    context: crate::project::service::ProjectStagePresentationContext,
) -> crate::viewport::stage::StagePresentationContext {
    crate::viewport::stage::StagePresentationContext {
        root_path: context.root_path,
        root_name: context.root_name,
        target_names: context.target_names,
    }
}
