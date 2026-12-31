use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use usd_bevy::LiveStage;

use super::super::bim::properties_lifecycle::PendingBimCatalogueRequests;
use super::super::state::{EditorHistories, RuntimeMutationCoordinator};
use crate::animation::UsdStageTime;
use crate::api::{
    CommandOrigin, ViewportEventOutbox, ViewportTreeCommand, ViewportTreeCommandInbox,
    ViewportTreeWork,
};
use crate::app::cadence::RendererCadence;
use crate::bim::{BimClassificationFieldCatalogueState, ClassificationColorPlan};
use crate::cache::{hydration::ActiveProjectCacheContext, warming::ProjectCacheWarmQueue};
use crate::physics::PhysicsActive;
use crate::semantic::viewport::SemanticSyncState;
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraMount, CameraOrientationState, CameraProjectionMemory, CameraViewQuery,
    FlyTo,
};
use crate::viewport::rendering::residency::EditPayloadPins;
use crate::viewport::rendering::sampling::{
    DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
};
use crate::viewport::rendering::scene::visualization::DisplayToggles;
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets, SolariCapability};
use crate::viewport::stage::{
    LoaderTuning, ReloadRequest, SceneCacheOwnershipContext, Spawned, StageHandle, StageInfo,
};

/// Groups the command system's independently-owned resources into one
/// [`SystemParam`], keeping the system within Bevy's top-level parameter
/// limit as command responsibilities grow.
#[derive(SystemParam)]
pub(in crate::api::bridge) struct ApplyViewportCommandState<'w, 's> {
    pub commands: Commands<'w, 's>,
    pub reload: ResMut<'w, ReloadRequest>,
    pub selected_prim: ResMut<'w, SelectedPrim>,
    pub crop: Option<ResMut<'w, crate::viewport::navigation::section_box::crop::ViewportCrop>>,
    pub crop_fit: crate::viewport::navigation::section_box::crop::CropFitSources<'w, 's>,
    pub selected_targets: ResMut<'w, SelectedTargets>,
    pub interaction: Option<ResMut<'w, crate::viewport::navigation::interaction::InteractionState>>,
    pub import_reposition:
        Option<ResMut<'w, crate::viewport::navigation::import_reposition::ImportRepositionState>>,
    pub preview_transforms: Query<
        'w,
        's,
        (
            &'static Transform,
            Option<&'static usd_bevy::route::xform::UsdResidualAffine>,
            Option<&'static usd_bevy::route::xform::UsdFullLocalAffine>,
        ),
        Without<Camera3d>,
    >,
    pub section_box: Option<ResMut<'w, crate::viewport::navigation::section_box::SectionBoxState>>,
    pub candidate: Option<ResMut<'w, crate::viewport::stage::CandidateReadModel>>,
    pub timeline_interaction: crate::viewport::navigation::input::ViewerInteractionGate<'w>,
    pub classification_color_plan: Option<ResMut<'w, ClassificationColorPlan>>,
    pub comparison_presentation:
        Option<ResMut<'w, crate::comparison::presentation::ComparisonPresentationState>>,
    pub comparison_acquisition:
        Option<Res<'w, crate::comparison::presentation::ComparisonAcquisitionRuntime>>,
    pub recovery_settings: Option<Res<'w, crate::document::stages::recovery::RecoverySettings>>,
    pub gpu_instancing: Option<Res<'w, usd_bevy::route::gpu_instancing::UsdGpuInstancing>>,
    pub viewer_settings: ResMut<'w, super::super::ViewerSettingsState>,
    pub sampling: ResMut<'w, SamplingCoordinatorState>,
    pub dlss: Res<'w, DlssCapability>,
    pub dlss_camera: ResMut<'w, DlssCameraActivation>,
    pub scene_index: Res<'w, SceneAnchorIndex>,
    pub prim_entities: Option<Res<'w, usd_bevy::PrimEntities>>,
    pub path_store: Option<Res<'w, usd_bevy::PathStore>>,
    pub stage_time: Option<Res<'w, usd_bevy::route::StageTime>>,
    pub current_projection: Option<Res<'w, CurrentHierarchyProjection>>,
    pub tree_commands: ResMut<'w, ViewportTreeCommandInbox>,
    pub camera_mount: ResMut<'w, CameraMount>,
    pub camera_orientation: ResMut<'w, CameraOrientationState>,
    pub fly_to: ResMut<'w, FlyTo>,
    pub camera_projection: Option<ResMut<'w, CameraProjectionMemory>>,
    pub camera_navigation:
        Option<Res<'w, crate::viewport::navigation::camera::CameraNavigationConfig>>,
    pub camera_access: ParamSet<
        'w,
        's,
        (
            crate::viewport::navigation::interaction::InteractionView<'w, 's>,
            CameraViewQuery<'w, 's>,
            Query<'w, 's, &'static ArcballCamera>,
        ),
    >,
    pub clock: ResMut<'w, UsdStageTime>,
    pub toggles: ResMut<'w, DisplayToggles>,
    pub solari: Option<Res<'w, SolariCapability>>,
    pub tuning: ResMut<'w, LoaderTuning>,
    pub physics: ResMut<'w, PhysicsActive>,
    pub histories: ResMut<'w, EditorHistories>,
    pub edit_pins: Option<ResMut<'w, EditPayloadPins>>,
    pub runtime_mutations: ResMut<'w, RuntimeMutationCoordinator>,
    pub configuration: ParamSet<'w, 's, (Res<'w, StageInfo>, Option<ResMut<'w, RendererCadence>>)>,
    pub stage: Option<NonSend<'w, LiveStage>>,
    pub timeline_projection: Option<Res<'w, usd_bevy::ProgressiveProjectionState>>,
    pub stage_handle: Option<Res<'w, StageHandle>>,
    pub active_project_cache: Option<Res<'w, ActiveProjectCacheContext>>,
    pub scene_cache_owner: Option<Res<'w, SceneCacheOwnershipContext>>,
    pub cache_warm: Local<'s, ProjectCacheWarmQueue>,
    pub semantic: Option<Res<'w, SemanticSyncState>>,
    pub bim_field_catalogue: Option<Res<'w, BimClassificationFieldCatalogueState>>,
    pub pending_bim_catalogue: Option<ResMut<'w, PendingBimCatalogueRequests>>,
    pub spawned: Res<'w, Spawned>,
}

impl<'w, 's> ApplyViewportCommandState<'w, 's> {
    pub(super) fn timeline_is_current(&self) -> bool {
        self.stage.as_ref().is_some_and(|stage| {
            self.clock.stage_identity() == Some(stage.stage_identity())
                && self.timeline_projection.as_ref().is_none_or(|projection| {
                    projection.session_id() == Some(stage.session_id())
                        && projection.readiness() == usd_bevy::ProjectionReadiness::Ready
                })
        }) && !self.timeline_interaction.locked()
    }

    pub(super) fn queue_tree_command(
        &mut self,
        command: ViewportTreeCommand,
        origin: CommandOrigin,
        stage_generation: u64,
        outbox: &mut ViewportEventOutbox,
    ) {
        if let Some(prior) = self.tree_commands.push_qualified(ViewportTreeWork {
            command,
            origin,
            stage_generation: Some(stage_generation),
        }) {
            super::super::helpers::reject_for_origin(
                outbox,
                &prior.origin,
                prior.command.request_id().clone(),
                "Focus request was superseded by another command origin".to_owned(),
            );
        }
    }

    pub(super) fn queue_focus(
        &mut self,
        request_id: String,
        target: viewport_protocol::SceneAnchor,
        mode: viewport_protocol::FocusMode,
        origin: CommandOrigin,
        stage_generation: u64,
        outbox: &mut ViewportEventOutbox,
    ) {
        self.queue_tree_command(
            ViewportTreeCommand::Focus {
                request_id,
                target,
                mode,
                selection_revision: self.selected_targets.revision(),
                scene_revision: self.scene_index.revision(),
                generation: 0,
            },
            origin,
            stage_generation,
            outbox,
        );
    }
}
