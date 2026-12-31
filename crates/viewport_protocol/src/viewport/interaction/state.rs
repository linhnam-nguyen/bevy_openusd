//! Transient, revision-bound interaction contract. No renderer entity IDs or
//! authored scene data are transported by this read model.

use serde::{Deserialize, Serialize};

use crate::{ProtocolValidationError, SceneAnchor, SessionId};

/// The renderer's current interaction authority. A token is only meaningful
/// for the authenticated controller session that subscribed to this model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionStamp {
    pub stage_generation: u64,
    pub scene_revision: u64,
    pub hierarchy_revision: u64,
    pub stream_generation: u64,
    pub camera_revision: u64,
    pub selection_revision: u64,
    pub gesture_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeometricHit {
    pub anchor: SceneAnchor,
    /// Original ray intersection in renderer world coordinates. Hierarchy
    /// promotion must never overwrite this surface location.
    pub world_point: [f32; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextRequest {
    pub id: u64,
    pub position: [f32; 2],
    pub viewport_size: [f32; 2],
    pub raw_hit: Option<GeometricHit>,
    pub resolved_target: Option<SceneAnchor>,
    pub available_actions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionToolKind {
    SectionManipulation,
    CropManipulation,
    SurfaceAlignment,
    ImportReposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveInteractionTool {
    pub token: u64,
    pub kind: InteractionToolKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionReadModel {
    pub session: Option<SessionId>,
    pub token: u64,
    pub stamp: InteractionStamp,
    pub raw_hit: Option<GeometricHit>,
    pub resolved_hover: Option<SceneAnchor>,
    /// Logical focus is published separately from the original geometric hit.
    /// Old peers can omit it; absence never creates a physical target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_hover: Option<crate::HierarchyGroupHover>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_coverage: Option<crate::HierarchyGroupCoverageSnapshot>,
    /// Confirmed selection remains in the existing SelectionReadModel. The
    /// stamp binds this projection to that authoritative transaction revision.
    pub active_tool: Option<ActiveInteractionTool>,
    #[serde(default)]
    pub crop: super::CropViewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_reposition: Option<super::ImportRepositionReadModel>,
    pub available_actions: Vec<String>,
    pub context: Option<ContextRequest>,
}

impl InteractionReadModel {
    /// Context-menu presenters consume these authorized active-tool actions.
    /// Invoke with the model's token/stamp and active tool token, with
    /// no ordinary geometric context ID. No second command route is needed.
    pub fn active_tool_context_actions(&self) -> Option<&[String]> {
        self.active_tool.map(|_| self.available_actions.as_slice())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum InteractionRequest {
    Subscribe,
    Invoke {
        action_id: String,
        token: u64,
        stamp: InteractionStamp,
        context_id: Option<u64>,
        tool_token: Option<u64>,
    },
}

impl InteractionRequest {
    pub(crate) fn validate(&self) -> Result<(), ProtocolValidationError> {
        if let Self::Invoke {
            action_id,
            token,
            context_id,
            tool_token,
            ..
        } = self
        {
            if action_id.is_empty()
                || action_id.len() > 96
                || *token == 0
                || *context_id == Some(0)
                || *tool_token == Some(0)
            {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "interaction.invocation",
                });
            }
        }
        Ok(())
    }
}
