use serde::{Deserialize, Serialize};

use crate::{PROTOCOL_VERSION, RequestId, SessionId};

use super::bim::{BimPropertyMutation, BimSearchQuery, ClassificationRecipe};
use super::comparison::{ComparisonPresentationIntent, ComparisonSide};
use super::editor::{EditorValue, RuntimeMutationBatch};
use super::hierarchy::{
    ClassificationColorIntent, HierarchyGroupSelectionIntent, HierarchyNodeId, HierarchySource,
};
use super::read_models::{
    CameraProjectionMode, CameraSource, CurveTuning, FocusMode, GroundGridOrigin, OverlayKind,
    RendererConfiguration, SamplingPreference, SceneAnchor, SelectionPresentationSettings,
    StandardView, ViewerEnvironmentSettings,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ViewportCommand {
    RequestSnapshot,
    Interaction {
        request: super::interaction::InteractionRequest,
    },
    /// Requests the current model-wide BIM classification catalogue. This is
    /// idempotent and separate from selection-scoped properties so a
    /// reconnecting client can hydrate state produced before it joined.
    RequestBimClassificationFieldCatalogue {
        known_revision: Option<u64>,
    },
    RequestSceneChildren {
        parent: Option<SceneAnchor>,
        page: u32,
        page_size: u32,
    },
    SearchScene {
        query: String,
        offset: u32,
        limit: u32,
    },
    SearchBim {
        query: BimSearchQuery,
    },
    /// Reads the authoritative BIM properties for the current selection.
    /// Selection and its revision are owned by the viewport session.
    RequestBimProperties,
    /// Lazily reads semantic Git provenance for one property.
    RequestBimPropertyProvenance {
        target: SceneAnchor,
        property: String,
        /// Git history head used to validate the provenance generation.
        history_head: String,
    },
    RequestHierarchyChildren {
        source: HierarchySource,
        parent_id: Option<HierarchyNodeId>,
        page: u32,
        page_size: u32,
    },
    SearchHierarchy {
        source: HierarchySource,
        query: String,
        offset: u32,
        limit: u32,
    },
    /// Selects the provider for the single hierarchy panel. A BIM provider
    /// must carry a non-empty classification recipe; Prim must not carry one.
    SetHierarchySource {
        source: HierarchySource,
        classification_recipe: Option<ClassificationRecipe>,
    },
    /// Updates BIM classification presentation without replacing the
    /// contextual hierarchy provider used by the Scene Tree.
    SetBimClassificationRecipe {
        recipe: Option<ClassificationRecipe>,
    },
    /// Selects the backend-owned temporary classification presentation plan.
    /// The intent never authors USD; the backend derives complete entries from
    /// its semantic classification projection.
    SetClassificationColorPlan {
        intent: ClassificationColorIntent,
    },
    /// Applies or clears a read-only revision comparison presentation plan.
    /// Comparison presentation never mutates authored USD or history.
    SetComparisonPresentation {
        intent: Option<ComparisonPresentationIntent>,
    },
    /// Selects or clears a historical comparison occurrence for read-only
    /// inspection. Clearing passes `None` for both `occurrence_key` and `side`.
    SelectHistoricalOccurrence {
        occurrence_key: Option<String>,
        side: Option<ComparisonSide>,
    },
    ReloadSession,
    SelectTarget {
        target: Option<SceneAnchor>,
    },
    /// Resolve a real provider group and apply one physical selection transaction.
    SelectHierarchyGroup {
        intent: HierarchyGroupSelectionIntent,
    },
    /// Replaces the complete selection set. `primary`, when present, must be
    /// one of the supplied targets.
    ReplaceSelection {
        targets: Vec<SceneAnchor>,
        primary: Option<SceneAnchor>,
    },
    /// Adds one target while preserving the existing set and optionally
    /// making the new target primary.
    AddSelectionTarget {
        target: SceneAnchor,
        make_primary: bool,
    },
    /// Adds a batch of targets in one authoritative selection transaction.
    /// When present, `primary` must be one of the added targets.
    AddSelectionTargets {
        targets: Vec<SceneAnchor>,
        primary: Option<SceneAnchor>,
    },
    /// Removes one target. If it was primary, the server chooses the first
    /// remaining canonical target as the new primary.
    RemoveSelectionTarget {
        target: SceneAnchor,
    },
    /// Removes a batch of targets in one authoritative selection transaction.
    RemoveSelectionTargets {
        targets: Vec<SceneAnchor>,
    },
    /// Clears the complete authoritative selection in one transaction.
    ClearSelection,
    FocusTarget {
        target: SceneAnchor,
        mode: FocusMode,
    },
    SetSubtreeVisibility {
        target: SceneAnchor,
        visible: bool,
    },
    SetHierarchyNodeVisibility {
        source: HierarchySource,
        node_id: HierarchyNodeId,
        visible: bool,
    },
    SetVariantSelection {
        prim_path: String,
        set_name: String,
        option: String,
    },
    ResetVariantSelection {
        prim_path: String,
        set_name: String,
    },
    SetCameraSource {
        source: CameraSource,
    },
    SetStandardView {
        view: StandardView,
    },
    /// Compare the displayed projection before changing free-camera framing.
    SetCameraProjection {
        expected: CameraProjectionMode,
        projection: CameraProjectionMode,
    },
    SetPlayback {
        playing: bool,
    },
    Seek {
        seconds: f64,
    },
    SetOverlay {
        overlay: OverlayKind,
        enabled: bool,
    },
    SetGroundGridOrigin {
        origin: GroundGridOrigin,
    },
    SetRendererConfiguration {
        configuration: RendererConfiguration,
    },
    /// Sets supplementary environment values not owned by presentation state.
    /// Renderer configuration and grid origin use their existing authorities.
    SetEnvironmentSettings {
        settings: ViewerEnvironmentSettings,
    },
    /// Sets only the user's vendor-neutral sampling intent. The active
    /// provider is selected and reported by the server.
    SetSamplingPreference {
        preference: SamplingPreference,
    },
    SetSelectionPresentationSettings {
        settings: SelectionPresentationSettings,
    },
    /// Enables or disables the one aggregate Section Box for the current
    /// authoritative selection set. Transform details are deferred.
    SetSectionBox {
        enabled: bool,
    },
    SetPrimMarkerBias {
        bias: f32,
    },
    SetLightIntensity {
        scale: f32,
    },
    SetCurveTuning {
        tuning: CurveTuning,
    },
    SetPhysicsRunning {
        running: bool,
    },
    DefinePrim {
        path: String,
        type_name: String,
    },
    RemovePrim {
        path: String,
    },
    RenamePrim {
        path: String,
        new_name: String,
    },
    ReparentPrim {
        path: String,
        new_parent: String,
    },
    MovePrim {
        old_path: String,
        new_path: String,
    },
    SetAttribute {
        prim_path: String,
        name: String,
        type_name: String,
        value: EditorValue,
    },
    EditBimProperty {
        mutation: BimPropertyMutation,
    },
    EditBimProperties {
        selection_revision: u64,
        mutations: Vec<BimPropertyMutation>,
    },
    /// Applies a bounded search-replacement batch by compare-and-set target;
    /// unlike selection editing, the batch targets come from the preview.
    ApplyBimReplacementBatch {
        mutations: Vec<BimPropertyMutation>,
    },
    ClearAttribute {
        prim_path: String,
        name: String,
    },
    SetTransform {
        prim_path: String,
        translation: [f32; 3],
        rotation: [f32; 4],
        scale: [f32; 3],
    },
    /// Start a transient rigid repositioning session for an eligible Project
    /// Scene imported member root (strictly guarded to Prim hierarchy mode).
    BeginImportReposition {
        target: SceneAnchor,
    },
    /// Update the active repositioning preview in display project units and
    /// vertical-up yaw degrees without authoring USD until Apply.
    SetImportRepositionTransform {
        delta_project: [f64; 3],
        rotation_z_deg: f64,
    },
    /// Switch the active repositioning pivot mode without moving geometry.
    SetImportRepositionPivotMode {
        mode: super::interaction::ImportRepositionPivotMode,
    },
    /// Switch the active repositioning pointer sub-mode (gizmo manipulation,
    /// source vertex pivot pick, or target vertex snap).
    SetImportRepositionSubMode {
        sub_mode: super::interaction::ImportRepositionSubMode,
    },
    /// Toggle incremental snapping for the Move gizmo (`0.50 m` / `15°`).
    SetImportRepositionSnapIncrements {
        enabled: bool,
    },
    /// Preview restoring the verified original placement (or session start on
    /// legacy imports lacking a verified baseline) without applying yet.
    ResetImportReposition,
    /// Commit the active repositioning preview in one atomic `f64` USD edit
    /// (or close as a no-op if unchanged within physical tolerance).
    ApplyImportReposition,
    /// Discard the active repositioning preview and restore exact session start.
    CancelImportReposition,
    LoadPayload {
        prim_path: String,
    },
    UnloadPayload {
        prim_path: String,
    },
    UndoEditor,
    RedoEditor,
    SaveStage,
    SaveStageAs {
        filename: String,
    },
    ExportStage,
    QueryPrim {
        prim_path: String,
    },
    ApplyRuntimeMutationBatch {
        batch: RuntimeMutationBatch,
    },
}

/// Versioned viewport command envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewportCommandEnvelope {
    pub protocol_version: u16,
    pub request_id: RequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_generation: Option<u64>,
    /// Set by the server's authenticated transport, never supplied in this wire envelope.
    #[serde(skip)]
    pub source_session: Option<SessionId>,
    pub command: ViewportCommand,
}

impl ViewportCommandEnvelope {
    pub fn new(request_id: impl Into<RequestId>, command: ViewportCommand) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            stage_generation: None,
            source_session: None,
            command,
        }
    }

    pub fn validate(&self) -> Result<(), crate::ProtocolValidationError> {
        crate::envelope::validate_protocol_version(self.protocol_version)?;
        if self.request_id.trim().is_empty() {
            return Err(crate::ProtocolValidationError::EmptyField {
                field: "request_id",
            });
        }
        self.command.validate()?;
        Ok(())
    }
}
