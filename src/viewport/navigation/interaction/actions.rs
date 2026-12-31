//! One availability policy, shared by publication and execution.

use viewport_protocol::viewport::interaction::InteractionActionId as Action;
use viewport_protocol::{SceneAnchor, SelectionReadModel, ViewportCommand};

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
    pub(crate) surface_ready: bool,
    pub(crate) alignment_active: bool,
    pub(crate) reposition_active: bool,
    pub(crate) eligibility: ScopeEligibility,
}

/// Cheap, domain-qualified availability. Context bounds are prepared once for
/// an immutable context; execution repeats the qualification before mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScopeEligibility {
    pub(crate) selection_visibility: bool,
    pub(crate) visibility_roots: bool,
    pub(crate) scene_bounds: bool,
    pub(crate) context_target: bool,
    pub(crate) context_visibility: bool,
    pub(crate) context_bounds: bool,
}

pub(crate) enum ActionResolution {
    Command(ViewportCommand),
    BeginSection,
    FitCrop {
        selection: bool,
    },
    BeginCrop,
    Uncrop,
    FinishTool,
    CancelTool,
    DismissContext,
    Visibility {
        mode: VisibilityAction,
        targets: Vec<SceneAnchor>,
    },
    Frame {
        targets: Option<Vec<SceneAnchor>>,
    },
    SectionScope(Vec<SceneAnchor>),
    BeginAlignment,
    AlignSurface(super::surface::QualifiedSurface),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisibilityAction {
    Hide,
    ShowAll,
    Isolate,
}

/// The clicked target, not a temporary selection, owns an ordinary context.
pub(crate) fn scoped_targets(
    selection: &SelectionReadModel,
    target: Option<&SceneAnchor>,
    contextual: bool,
) -> Vec<SceneAnchor> {
    if !contextual || target.is_some_and(|target| selection.targets.contains(target)) {
        return selection.targets.clone();
    }
    target.into_iter().cloned().collect()
}

impl ActionContext<'_> {
    fn targets(&self) -> Vec<SceneAnchor> {
        scoped_targets(self.selection, self.target, self.contextual)
    }

    pub(super) fn allows(&self, action: Action) -> bool {
        if !self.ready || !self.controller {
            return false;
        }
        if self.contextual && action == Action::DismissContext {
            return true;
        }
        if self.tool_active {
            // Active-tool menus consume the same lease actions, tool token
            // and offered action list.
            if self.alignment_active {
                return action == Action::CancelTool
                    || (self.contextual
                        && self.surface_ready
                        && self.camera_free
                        && action == Action::AlignToSurface);
            }
            if self.reposition_active {
                return action == Action::CancelTool;
            }
            return (!self.contextual && action == Action::Uncrop && self.crop.pose.is_some())
                || action == Action::CancelTool
                || (action == Action::FinishTool && !self.tool_dragging);
        }
        if self.contextual {
            return match action {
                Action::SelectContext => {
                    self.eligibility.context_target
                        && self.target.is_some()
                        && !self
                            .target
                            .is_some_and(|target| self.selection.targets.contains(target))
                }
                Action::HideContext => self.eligibility.context_visibility,
                Action::Isolate => {
                    self.eligibility.context_visibility && self.eligibility.visibility_roots
                }
                Action::FrameContext => self.eligibility.context_bounds && self.camera_free,
                Action::EnableSection => self.eligibility.context_bounds && !self.section_enabled,
                Action::AlignToSurface => self.surface_ready && self.camera_free,
                Action::FitView => {
                    self.target.is_none() && self.eligibility.scene_bounds && self.camera_free
                }
                Action::ShowAll => self.eligibility.visibility_roots,
                Action::CropView => {
                    self.target.is_none()
                        && self.eligibility.scene_bounds
                        && self.crop.pose.is_none()
                }
                Action::ManipulateCrop | Action::Uncrop => self.crop.pose.is_some(),
                Action::ManipulateSection => self.section_enabled && self.section_visible,
                Action::ReleaseSection => self.section_enabled,
                Action::DismissContext => true,
                _ => false,
            };
        }
        match action {
            Action::ClearSelection => !self.selection.targets.is_empty(),
            Action::HideSelection => self.eligibility.selection_visibility,
            Action::Isolate => {
                self.eligibility.selection_visibility && self.eligibility.visibility_roots
            }
            Action::ShowAll => self.eligibility.visibility_roots,
            Action::FitView => self.camera_free && self.eligibility.scene_bounds,
            Action::AlignToSurface => self.camera_free,
            Action::FrameSelection | Action::FlyToSelection => {
                self.camera_free && self.selection.primary.is_some()
            }
            Action::CropView => self.eligibility.scene_bounds && self.crop.pose.is_none(),
            Action::CropSelection => {
                self.crop.pose.is_none()
                    && self.crop_selection_ready
                    && !self.selection.targets.is_empty()
            }
            Action::ManipulateCrop | Action::Uncrop => self.crop.pose.is_some(),
            Action::EnableSection => self.crop_selection_ready && !self.section_enabled,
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
            Action::HideContext | Action::HideSelection => Some(Visibility {
                mode: VisibilityAction::Hide,
                targets: self.targets(),
            }),
            Action::Isolate => Some(Visibility {
                mode: VisibilityAction::Isolate,
                targets: self.targets(),
            }),
            Action::ShowAll => Some(Visibility {
                mode: VisibilityAction::ShowAll,
                targets: Vec::new(),
            }),
            Action::FitView => Some(Frame { targets: None }),
            Action::FrameContext => Some(Frame {
                targets: Some(self.targets()),
            }),
            Action::EnableSection if self.contextual => Some(SectionScope(self.targets())),
            Action::AlignToSurface if !self.contextual => Some(BeginAlignment),
            Action::AlignToSurface => None, // resolved against the stored renderer proof by InteractionState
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
