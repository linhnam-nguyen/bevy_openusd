//! Stable action identifiers and selection transaction vocabulary shared by
//! native and remote viewport presentations. This module does not authorize
//! commands: the authenticated command boundary and renderer remain authoritative.

use super::read_models::{FocusMode, InitialGpuProjection};
use crate::{InputModifiers, SceneAnchor, SelectionReadModel, ViewportCommand, ViewportReadModel};

/// Drag excursion threshold in logical UI pixels (CSS pixels or egui points).
pub const DRAG_THRESHOLD_LOGICAL_PIXELS: f32 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectangleSelectionIntent {
    pub start: [f32; 2],
    pub end: [f32; 2],
    pub viewport_size: [f32; 2],
    pub operation: SelectionOperation,
    pub visible_only: bool,
}

mod crop;
pub use crop::{CropBoxPose, CropViewState, MIN_CROP_HALF_EXTENT};
mod reposition;
pub use reposition::{
    ImportRepositionPivotMode, ImportRepositionReadModel, ImportRepositionSubMode,
};
mod state;
pub use state::{
    ActiveInteractionTool, ContextRequest, GeometricHit, InteractionReadModel, InteractionRequest,
    InteractionStamp, InteractionToolKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOperation {
    Replace,
    Add,
    Remove,
}

impl SelectionOperation {
    /// Press-time modifiers; Shift wins over Ctrl/Command when both are held.
    #[must_use]
    pub fn from_modifiers(modifiers: InputModifiers) -> Self {
        if modifiers.shift {
            Self::Remove
        } else if modifiers.control || modifiers.meta {
            Self::Add
        } else {
            Self::Replace
        }
    }

    /// Build one existing typed command. Empty additive/subtractive results
    /// are no-ops; callers must distinguish a known miss from unavailable geometry.
    #[must_use]
    pub fn rectangle(self, targets: Vec<SceneAnchor>) -> Option<ViewportCommand> {
        match self {
            Self::Replace => Some(ViewportCommand::ReplaceSelection {
                targets,
                primary: None,
            }),
            Self::Add if !targets.is_empty() => Some(ViewportCommand::AddSelectionTargets {
                targets,
                primary: None,
            }),
            Self::Remove if !targets.is_empty() => {
                Some(ViewportCommand::RemoveSelectionTargets { targets })
            }
            Self::Add | Self::Remove => None,
        }
    }

    #[must_use]
    pub fn point(self, target: SceneAnchor) -> ViewportCommand {
        match self {
            Self::Replace => ViewportCommand::SelectTarget {
                target: Some(target),
            },
            Self::Add => ViewportCommand::AddSelectionTarget {
                target,
                make_primary: true,
            },
            Self::Remove => ViewportCommand::RemoveSelectionTarget { target },
        }
    }
}

/// The action catalog deliberately exposes unimplemented tools as unavailable.
/// Geometry and contextual presentation are supplied by their domain owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionActionId {
    ClearSelection,
    FrameSelection,
    FlyToSelection,
    EnableSection,
    ReleaseSection,
    CropView,
    CropSelection,
    ManipulateCrop,
    Uncrop,
    AlignToSurface,
    Isolate,
    HideSelection,
    ShowAll,
    FitView,
    SelectContext,
    HideContext,
    FrameContext,
    ManipulateSection,
    FinishTool,
    CancelTool,
    DismissContext,
}

impl InteractionActionId {
    pub const ALL: [Self; 21] = [
        Self::ClearSelection,
        Self::FrameSelection,
        Self::FlyToSelection,
        Self::EnableSection,
        Self::ReleaseSection,
        Self::CropView,
        Self::CropSelection,
        Self::ManipulateCrop,
        Self::Uncrop,
        Self::AlignToSurface,
        Self::Isolate,
        Self::HideSelection,
        Self::ShowAll,
        Self::FitView,
        Self::SelectContext,
        Self::HideContext,
        Self::FrameContext,
        Self::ManipulateSection,
        Self::FinishTool,
        Self::CancelTool,
        Self::DismissContext,
    ];

    #[must_use]
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::ClearSelection => "selection.clear",
            Self::FrameSelection => "selection.frame",
            Self::FlyToSelection => "selection.fly_to",
            Self::EnableSection => "section.enable",
            Self::ReleaseSection => "section.release",
            Self::CropView => "crop.activate",
            Self::CropSelection => "crop.fit_selection",
            Self::ManipulateCrop => "crop.manipulate",
            Self::Uncrop => "crop.release",
            Self::AlignToSurface => "surface.align",
            Self::Isolate => "selection.isolate",
            Self::HideSelection => "selection.hide",
            Self::ShowAll => "visibility.show_all",
            Self::FitView => "view.fit",
            Self::SelectContext => "context.select",
            Self::HideContext => "context.hide",
            Self::FrameContext => "context.frame",
            Self::ManipulateSection => "section.manipulate",
            Self::FinishTool => "tool.finish",
            Self::CancelTool => "tool.cancel",
            Self::DismissContext => "context.dismiss",
        }
    }

    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.stable_id() == id)
    }

    /// A presentation hint derived from an authoritative snapshot, not an
    /// authorization decision. Unknown or unfinished actions have no command.
    #[must_use]
    pub fn command(self, model: &ViewportReadModel) -> Option<ViewportCommand> {
        if !model.stage.loaded
            || model
                .stage
                .initial_gpu_projection
                .as_ref()
                .is_some_and(|status| *status != InitialGpuProjection::Complete)
        {
            return None;
        }
        self.selection_command(&model.selection, model.viewer_settings.section_box.enabled)
    }

    pub fn selection_command(
        self,
        selection: &SelectionReadModel,
        section_enabled: bool,
    ) -> Option<ViewportCommand> {
        match self {
            Self::ClearSelection if !selection.targets.is_empty() => {
                Some(ViewportCommand::ClearSelection)
            }
            Self::FrameSelection | Self::FlyToSelection => Some(ViewportCommand::FocusTarget {
                target: selection.primary.clone()?,
                mode: if self == Self::FrameSelection {
                    FocusMode::FrameTarget
                } else {
                    FocusMode::FlyToTarget
                },
            }),
            Self::EnableSection if !selection.targets.is_empty() && !section_enabled => {
                Some(ViewportCommand::SetSectionBox { enabled: true })
            }
            Self::ReleaseSection if section_enabled => {
                Some(ViewportCommand::SetSectionBox { enabled: false })
            }
            _ => None,
        }
    }
}
