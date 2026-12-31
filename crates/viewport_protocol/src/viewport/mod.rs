//! Existing semantic viewport commands, events, and read models.
//!
//! These definitions carry the versioned viewport wire contract. The richer
//! session contract grows around them without coupling transport to Bevy.

pub mod bim;
#[path = "command_validation.rs"]
mod command_validation;
mod commands;
mod comparison;
mod constants;
mod editor;
mod events;
pub mod hierarchy;
pub mod interaction;
mod read_models;

pub use bim::*;
pub use hierarchy::{
    ClassificationColorEntry, ClassificationColorIntent, ClassificationColorSource,
    HierarchyChildrenPage, HierarchyGroupCoverage, HierarchyGroupCoverageSnapshot,
    HierarchyGroupHover, HierarchyGroupHoverAvailability, HierarchyGroupSelectionIntent,
    HierarchyGroupSelectionMode, HierarchyNodeId, HierarchyNodeKind, HierarchyNodeReadModel,
    HierarchyNodeVisibility, HierarchyPageReference, HierarchyReadModel, HierarchySearchMatch,
    HierarchySource, HierarchyVisibilityIntent, HierarchyVisibilityState,
};

pub use commands::{ViewportCommand, ViewportCommandEnvelope};
pub use comparison::{
    ComparisonAvailabilitySummary, ComparisonLegendColorSpec, ComparisonLegendRole,
    ComparisonPresentationFilter, ComparisonPresentationIntent, ComparisonPresentationMode,
    ComparisonPresentationReadModel, ComparisonSide, HistoricalBimProperty,
    HistoricalGeometryAvailabilityStatus, HistoricalSelectionReadModel,
};
pub use constants::{
    DEFAULT_SCENE_PAGE_SIZE, DEFAULT_SCENE_SEARCH_PAGE_SIZE, MAX_CLASSIFICATION_COLOR_ENTRIES,
    MAX_EDITOR_TEXT_BYTES, MAX_HIERARCHY_NODE_ID_BYTES, MAX_HIERARCHY_SEARCH_QUERY_BYTES,
    MAX_RUNTIME_MUTATIONS, MAX_RUNTIME_SOURCE_ID_BYTES, MAX_SCENE_PAGE_SIZE,
    MAX_SCENE_SEARCH_RESULTS, MAX_SELECTION_CHUNKS, MAX_SELECTION_TARGETS,
};
pub use editor::{
    EditorOperation, EditorPrimReadModel, EditorStateReadModel, EditorValue, RuntimeMutation,
    RuntimeMutationBatch,
};
pub use events::{ViewportEvent, ViewportEventEnvelope, ViewportWireMessage};
pub use interaction::{
    ImportRepositionPivotMode, ImportRepositionReadModel, ImportRepositionSubMode,
};
pub use read_models::{
    AssembledSelection, CameraOrientationReadModel, CameraProjectionMode, CameraSource, ColorRgb8,
    CurveTuning, DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG, DEFAULT_GIZMO_SIZE_LEVEL, FocusMode,
    GizmoSizePreset, GroundGridOrigin, InitialGpuProjection, MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
    MAX_GIZMO_SIZE_LEVEL, MIN_FEATURE_EDGE_CREASE_ANGLE_DEG, MIN_GIZMO_SIZE_LEVEL, OverlayKind,
    PresentationReadModel, PrimNodeReadModel, QualityFloor, QualityPolicy, RenderMode,
    RendererConfiguration, SamplingPreference, SamplingProvider, SamplingReadModel, SceneAnchor,
    SceneChildrenPage, ScenePageReference, SceneReadModel, SceneSearchMatch, SectionBoxReadModel,
    SelectionChunk, SelectionChunkAssembler, SelectionChunkKind, SelectionPresentationSettings,
    SelectionReadModel, StageLoadState, StageReadModel, StandardView, TimelinePlaybackReadiness,
    TimelineReadModel, ViewerEnvironmentSettings, ViewerSettingsCapabilities,
    ViewerSettingsReadModel, ViewportReadModel,
};
pub use usd_model::comparison::{
    ChangeCategory, ChangeCategorySet, ChangePresence, TemporalQualifier,
};
