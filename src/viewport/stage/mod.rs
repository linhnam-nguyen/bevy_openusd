//! Current model source, load lifecycle, and stage-derived read model.

mod cache_presentation_gate;
mod candidate_read_model;
pub(crate) use candidate_read_model::CandidateReadModel;
mod lifecycle;
mod state;
pub(crate) use state::StageActivationInputLock;

pub(crate) use cache_presentation_gate::CachePresentationGate;
pub(crate) use lifecycle::{
    PendingActivationPresentation, rehydrate_activation_presentation,
};
pub(crate) use lifecycle::{
    StageInstallMode, activate_open_stage_with_cache_context_for_generation, activate_stage,
    activate_stage_with_cache_context, activate_stage_with_cache_context_for_generation,
    apply_load_request, clear_active_stage_for_generation, discard_scene_cache_bootstrap,
    handle_usd_hot_reload, install_scene_cache_bootstrap_before_stage_open,
    install_scene_cache_bootstrap_with_presentation_before_stage_open, load_stage,
    poll_scene_cache_revalidation, publish_standalone_cache_when_ready, spawn_when_ready,
};
pub(crate) use state::{
    LoadRequest, LoaderTuning, PendingSceneCacheRevalidation, ReloadRequest, RequestedAsset,
    SceneCacheOwnershipContext, SceneCachePresentation, SceneDerivedMetadata, Spawned,
    StageCameraData, StageCameraInfo, StageCameraProjection, StageHandle, StageInfo,
    StagePresentationContext, VariantSetInfo, VerifiedSceneVisualInputs,
    resolve_prim_display_name,
};

pub(crate) use state::ProductStageLifecycleHooks;
