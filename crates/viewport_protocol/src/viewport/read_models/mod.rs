//! Public viewport read models split by responsibility.

mod camera;
mod identity;
mod scene;
mod selection;
mod settings;
mod viewport;

pub use camera::{CameraOrientationReadModel, CameraProjectionMode, StandardView};
pub use identity::{
    CameraSource, ColorRgb8, GroundGridOrigin, OverlayKind, RenderMode, SceneAnchor,
};
pub use scene::{
    CurveTuning, FocusMode, InitialGpuProjection, PrimNodeReadModel, SceneChildrenPage,
    ScenePageReference, SceneReadModel, SceneSearchMatch, StageLoadState, StageReadModel,
};
pub use selection::{
    AssembledSelection, SelectionChunk, SelectionChunkAssembler, SelectionChunkKind,
    SelectionReadModel,
};
pub use settings::{
    DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG, DEFAULT_GIZMO_SIZE_LEVEL, GizmoSizePreset,
    MAX_FEATURE_EDGE_CREASE_ANGLE_DEG, MAX_GIZMO_SIZE_LEVEL, MIN_FEATURE_EDGE_CREASE_ANGLE_DEG,
    MIN_GIZMO_SIZE_LEVEL, QualityFloor, QualityPolicy, RendererConfiguration, SamplingPreference,
    SamplingProvider, SamplingReadModel, SectionBoxReadModel, SelectionPresentationSettings,
    ViewerEnvironmentSettings, ViewerSettingsCapabilities, ViewerSettingsReadModel,
};
pub use viewport::{
    PresentationReadModel, TimelinePlaybackReadiness, TimelineReadModel, ViewportReadModel,
};
