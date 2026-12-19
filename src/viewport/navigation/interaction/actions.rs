//! One availability policy, shared by publication and execution.

use viewport_protocol::viewport::interaction::InteractionActionId as Action;
use viewport_protocol::{FocusMode, SceneAnchor, SelectionReadModel, ViewportCommand};

#[derive(Clone, Copy)]
pub(crate) struct ActionContext<'a> {
    pub(crate) ready: bool,
    pub(crate) controller: bool,
    pub(crate) camera_free: bool,
    pub(crate) selection: &'a SelectionReadModel,
    pub(crate) section_enabled: bool,
    pub(crate) section_visible: bool,
    pub(crate) crop: viewport_protocol::viewport::interaction::CropViewState,
    pub(crate) crop_selection_ready: bool,
    pub(crate) tool_active: bool,
    pub(crate) tool_dragging: bool,
    pub(crate) target: Option<&'a SceneAnchor>,
    pub(crate) contextual: bool,
}

pub(crate) enum ActionResolution {
    Command(ViewportCommand),
    BeginSection,
    FitCrop { selection: bool },
    BeginCrop,
    Uncrop,
    FinishTool,
    CancelTool,
    DismissContext,
}

impl ActionContext<'_> {
    fn allows(&self, action: Action) -> bool {
        if !self.ready || !self.controller {
            return false;
        }
        if self.tool_active {
            // Active-tool menus consume the same lease actions, tool token
            // and offered action list.
            return (!self.contextual && action == Action::Uncrop && self.crop.pose.is_some())
                || action == Action::CancelTool
                || (action == Action::FinishTool && !self.tool_dragging);
        }
        if self.contextual {
            return match action {
                Action::SelectContext | Action::HideContext => self.target.is_some(),
                Action::FrameContext => self.target.is_some() && self.camera_free,
                Action::DismissContext => true,
                _ => false,
            };
        }
        match action {
            Action::ClearSelection => !self.selection.targets.is_empty(),
            Action::FrameSelection | Action::FlyToSelection => {
                self.camera_free && self.selection.primary.is_some()
            }
            Action::CropView => self.crop.pose.is_none(),
            Action::CropSelection => {
                self.crop.pose.is_none()
                    && self.crop_selection_ready
                    && !self.selection.targets.is_empty()
            }
            Action::ManipulateCrop | Action::Uncrop => self.crop.pose.is_some(),
            Action::EnableSection => !self.selection.targets.is_empty() && !self.section_enabled,
            Action::ReleaseSection => self.section_enabled,
            Action::ManipulateSection => self.section_enabled && self.section_visible,
            _ => false,
        }
    }

    pub(crate) fn resolve(&self, action: Action) -> Option<ActionResolution> {
        use ActionResolution::*;
        if !self.allows(action) {
            return None;
        }
        match action {
            Action::CropView => Some(FitCrop { selection: false }),
            Action::CropSelection => Some(FitCrop { selection: true }),
            Action::ManipulateCrop => Some(BeginCrop),
            Action::Uncrop => Some(Uncrop),
            Action::SelectContext => Some(Command(ViewportCommand::SelectTarget {
                target: Some(self.target?.clone()),
            })),
            Action::HideContext => Some(Command(ViewportCommand::SetSubtreeVisibility {
                target: self.target?.clone(),
                visible: false,
            })),
            Action::FrameContext => Some(Command(ViewportCommand::FocusTarget {
                target: self.target?.clone(),
                mode: FocusMode::FrameTarget,
            })),
            Action::DismissContext => Some(DismissContext),
            Action::ManipulateSection => Some(BeginSection),
            Action::FinishTool => Some(FinishTool),
            Action::CancelTool => Some(CancelTool),
            _ => action
                .selection_command(self.selection, self.section_enabled)
                .map(Command),
        }
    }

    pub(crate) fn available(&self) -> Vec<String> {
        Action::ALL
            .into_iter()
            .filter(|action| self.allows(*action))
            .map(|action| action.stable_id().to_owned())
            .collect()
    }
}
