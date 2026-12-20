//! Renderer-owned interaction authority; transient presentation only.

mod actions;
mod surface;
pub(crate) use surface::{QualifiedSurface, aligned_rig, face_normal};
mod admission;
pub(crate) use admission::{
    CommandAdmission, ControllerAuthority, ControllerEffectPermit, NativeInteractionController,
    command_admission, requires_current_controller,
};
mod inspection;
mod state;
mod tool;
pub(crate) use tool::ToolScope;
mod pointer;
mod view;
pub(crate) use pointer::prepare_interaction;

pub(crate) use actions::{ActionContext, ActionResolution, VisibilityAction};
pub(crate) use inspection::{InspectionInvocation, apply_native_inspection};
pub(crate) use state::InteractionState;
pub(crate) use view::{InteractionView, action_context, publish_interaction};
