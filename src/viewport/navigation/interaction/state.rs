//! Token issuance, immutable context requests and exclusive tool ownership.

use bevy::prelude::*;
use viewport_protocol::viewport::interaction::{
    ContextRequest, GeometricHit, InteractionActionId, InteractionReadModel, InteractionRequest,
    InteractionStamp,
};
use viewport_protocol::{PointerButtons, SessionId};

use super::{
    actions::{ActionContext, ActionResolution},
    tool::{AdmittedDrag, SectionTool},
};
use crate::viewport::navigation::input::{ViewportNavigationInput, navigation::GestureEdge};
use crate::viewport::navigation::section_box::SectionBoxState;
use crate::viewport::presentation::queues::CommandOrigin;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
enum Subscription {
    #[default]
    Unsubscribed,
    Local,
    Session(SessionId),
}
impl Subscription {
    fn owner(&self) -> Option<&SessionId> {
        match self {
            Self::Session(owner) => Some(owner),
            _ => None,
        }
    }
    fn active(&self) -> bool {
        !matches!(self, Self::Unsubscribed)
    }
}

struct PendingContext {
    request: ContextRequest,
    stamp: InteractionStamp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AvailabilityKey {
    ready: bool,
    controller: bool,
    camera_free: bool,
    section_enabled: bool,
    section_visible: bool,
    crop_enabled: bool,
    crop_selection_ready: bool,
    tool_active: bool,
    tool_dragging: bool,
    selection_revision: u64,
}

#[derive(Resource, Default)]
pub(crate) struct InteractionState {
    subscription: Subscription,
    serial: u64,
    published: Option<InteractionReadModel>,
    context: Option<PendingContext>,
    tool: Option<SectionTool>,
    blocked_gesture: Option<u64>,
    retire_on_reconcile: bool,
    reset_gizmo: bool,
    // An explicit subscription publishes even if the state did not change.
    force_publish: bool,
    availability_key: Option<AvailabilityKey>,
}

impl InteractionState {
    fn next_token(&mut self) -> u64 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    pub(crate) fn subscribe(&mut self, session: Option<SessionId>) -> bool {
        let subscription = session.map_or(Subscription::Local, Subscription::Session);
        let changed = self.subscription != subscription;
        if changed {
            self.context = None;
            self.published = None;
            self.subscription = subscription;
        }
        self.force_publish = true;
        changed
    }

    pub(crate) fn has_subscriber(&self) -> bool {
        self.subscription.active()
    }

    pub(crate) fn subscriber_session(&self) -> Option<&SessionId> {
        self.subscription.owner()
    }

    pub(super) fn retire_subscription(&mut self) {
        self.subscription = Subscription::Unsubscribed;
        self.force_publish = false;
        self.availability_key = None;
        self.invalidate();
    }

    pub(crate) fn owns_pointer(&self) -> bool {
        self.tool.is_some() || self.blocked_gesture.is_some()
    }

    pub(crate) fn blocked(&self) -> bool {
        self.blocked_gesture.is_some()
    }

    pub(crate) fn crop_tool_active(&self) -> bool {
        self.tool.as_ref().is_some_and(|tool| tool.identity.kind == viewport_protocol::viewport::interaction::InteractionToolKind::CropManipulation)
    }

    pub(crate) fn begin_crop(
        &mut self,
        input: &ViewportNavigationInput,
        origin: &CommandOrigin,
        scope: super::ToolScope,
        crop: &crate::viewport::navigation::section_box::crop::ViewportCrop,
    ) -> bool {
        if !self.begin_section(true, input, origin, scope, &crop.box_pose) {
            return false;
        }
        if let Some(tool) = self.tool.as_mut() {
            tool.identity.kind =
                viewport_protocol::viewport::interaction::InteractionToolKind::CropManipulation;
        }
        self.reset_gizmo = true;
        true
    }

    /// Select the actual pose owner for all external cancellation paths.
    pub(crate) fn end_current_tool(
        &mut self,
        cancel: bool,
        section: &mut SectionBoxState,
        crop: Option<&mut crate::viewport::navigation::section_box::crop::ViewportCrop>,
        input: &ViewportNavigationInput,
    ) {
        if self.crop_tool_active() {
            if let Some(crop) = crop {
                self.end_tool(cancel, &mut crop.box_pose, input);
            }
        } else {
            self.end_tool(cancel, section, input);
        }
    }

    pub(super) fn gizmo_reset_pending(&self) -> bool {
        self.reset_gizmo
    }

    pub(crate) fn take_gizmo_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset_gizmo)
    }

    pub(crate) fn invalidate(&mut self) {
        self.context = None;
        self.published = None;
    }

    pub(crate) fn active(&self) -> bool {
        self.tool.is_some()
    }

    pub(crate) fn tool_origin(&self) -> Option<&CommandOrigin> {
        self.tool.as_ref().map(|tool| &tool.origin)
    }

    pub(crate) fn begin_section(
        &mut self,
        explicit: bool,
        input: &ViewportNavigationInput,
        origin: &CommandOrigin,
        scope: super::ToolScope,
        section: &SectionBoxState,
    ) -> bool {
        if self.owns_pointer()
            || self.retire_on_reconcile
            || self.reset_gizmo
            || !section.enabled
            || !section.visible
        {
            return false;
        }
        let token = self.next_token();
        self.tool = Some(SectionTool::begin(
            token,
            explicit,
            origin.clone(),
            (origin == input.command_origin()).then(|| input.primary_epoch()),
            scope,
            section,
        ));
        self.context = None;
        self.published = None;
        true
    }

    /// Command-driven completion has no ordered pointer-edge boundary.
    /// Retire unresolved input from the old lease before normal picking.
    pub(crate) fn end_tool(
        &mut self,
        cancel: bool,
        section: &mut SectionBoxState,
        input: &ViewportNavigationInput,
    ) {
        if self.active() {
            self.retire_on_reconcile = true;
            self.end_tool_with_held_gesture(cancel, section, input.held_gesture_id(), true);
        }
    }

    /// The renderer is about to retire the queue itself, in this update.
    pub(super) fn end_tool_now(
        &mut self,
        cancel: bool,
        section: &mut SectionBoxState,
        input: &ViewportNavigationInput,
    ) {
        self.end_tool_with_held_gesture(cancel, section, input.held_gesture_id(), true);
    }

    /// Cancel only the named lease. A held press from another owner cannot
    /// block fresh input after the old preview is rolled back.
    pub(super) fn retire_tool_from(
        &mut self,
        origin: &CommandOrigin,
        section: &mut SectionBoxState,
        input: &ViewportNavigationInput,
    ) {
        if self.tool_origin() == Some(origin) {
            let held = (input.command_origin() == origin)
                .then(|| input.held_gesture_id())
                .flatten();
            self.end_tool_with_held_gesture(true, section, held, true);
        }
    }

    pub(super) fn end_tool_at(
        &mut self,
        cancel: bool,
        section: &mut SectionBoxState,
        input: &ViewportNavigationInput,
        edge: GestureEdge,
    ) {
        let held = (edge.buttons != PointerButtons::default()
            && input.held_gesture_id() == Some(edge.gesture_revision))
        .then_some(edge.gesture_revision);
        self.end_tool_with_held_gesture(cancel, section, held, true);
    }

    fn end_tool_with_held_gesture(
        &mut self,
        cancel: bool,
        section: &mut SectionBoxState,
        held: Option<u64>,
        needs_driver_reset: bool,
    ) {
        if let Some(tool) = self.tool.take() {
            if cancel {
                tool.rollback(section);
            } else {
                section.face_drag = None;
            }
            self.blocked_gesture = held;
            // Cancellation and command-driven completion require scheduled
            // target retirement. A synchronous qualified release has already
            // neutralized the core; never suppress an existing reset request.
            self.reset_gizmo |= needs_driver_reset;
            self.invalidate();
        }
    }

    /// Returns true only for a discontinuity requiring destructive retirement.
    pub(crate) fn reconcile_tool(
        &mut self,
        input: &ViewportNavigationInput,
        section: &mut SectionBoxState,
        locked: bool,
        scope: super::ToolScope,
    ) -> bool {
        if self.blocked_gesture != input.held_gesture_id() {
            self.blocked_gesture = None;
        }
        let cancel = self.tool.as_mut().is_some_and(|tool| {
            if &tool.origin != input.command_origin() {
                return false;
            }
            // An explicit command may open the lease before its first input
            // batch arrives. The first matching batch establishes its epoch.
            if tool.input_epoch.is_none() {
                tool.input_epoch = Some(input.primary_epoch());
                tool.scope.stream = scope.stream;
            }
            locked
                || tool.input_epoch != Some(input.primary_epoch())
                || tool.scope != scope
                || !tool.current(section)
        });
        if cancel {
            self.end_tool(true, section, input);
        }
        std::mem::take(&mut self.retire_on_reconcile)
    }

    /// Begin the automatic lease and transfer the admitted press as one
    /// operation. Advancing invocation authority must not change its identity.
    pub(super) fn begin_automatic_drag(
        &mut self,
        input: &mut ViewportNavigationInput,
        scope: super::ToolScope,
        section: &SectionBoxState,
        drag: AdmittedDrag,
    ) -> bool {
        if !self.begin_section(false, input, input.command_origin(), scope, section) {
            return false;
        }
        if !input.adopt_tool_gesture(drag.gesture_revision) {
            self.tool = None;
            self.invalidate();
            return false;
        }
        self.start_drag(drag);
        true
    }

    pub(super) fn drag(&self) -> Option<AdmittedDrag> {
        self.tool.as_ref().and_then(|tool| tool.drag)
    }

    pub(super) fn drag_for_gesture(&self, gesture_id: u64) -> Option<AdmittedDrag> {
        self.drag()
            .filter(|drag| drag.gesture_revision == gesture_id)
    }

    pub(super) fn start_drag(&mut self, drag: AdmittedDrag) {
        if let Some(tool) = self.tool.as_mut() {
            tool.drag = Some(drag);
        }
    }

    /// Only a captured final sample of a real admitted drag can finish an
    /// automatic tool. Explicit tools stay leased for a subsequent press.
    pub(super) fn capture_release(&mut self, section: &mut SectionBoxState) {
        let completed_automatic = self
            .tool
            .as_mut()
            .is_some_and(|tool| tool.drag.take().is_some() && !tool.explicit);
        section.face_drag = None;
        if completed_automatic {
            // A qualified release is the all-up edge of this gesture. The
            // final sampled button level may already belong to another press.
            self.end_tool_with_held_gesture(false, section, None, false);
        }
    }

    pub(crate) fn dragging(&self) -> bool {
        self.drag().is_some()
    }

    pub(crate) fn accept_context(
        &mut self,
        position: Vec2,
        viewport: Vec2,
        raw_hit: Option<GeometricHit>,
        resolved_target: Option<viewport_protocol::SceneAnchor>,
        stamp: InteractionStamp,
    ) {
        if self.owns_pointer()
            || !position.is_finite()
            || !viewport.is_finite()
            || viewport.min_element() <= 0.0
        {
            return;
        }
        let id = self.next_token();
        // Preserve the geometric hit independently of the resolved target.
        self.context = Some(PendingContext {
            stamp,
            request: ContextRequest {
                id,
                position: position.to_array(),
                viewport_size: viewport.to_array(),
                raw_hit,
                resolved_target,
                available_actions: Vec::new(),
            },
        });
        self.published = None;
    }

    fn context_for(&self, stamp: InteractionStamp) -> Option<&ContextRequest> {
        self.context
            .as_ref()
            .filter(|context| context.stamp == stamp)
            .map(|context| &context.request)
    }

    pub(crate) fn refresh(
        &mut self,
        stamp: InteractionStamp,
        raw_hit: Option<&GeometricHit>,
        resolved_hover: Option<&viewport_protocol::SceneAnchor>,
        actions: ActionContext<'_>,
    ) -> Option<InteractionReadModel> {
        self.refresh_with_logical_hover(stamp, raw_hit, resolved_hover, None, None, actions)
    }

    pub(super) fn refresh_with_logical_hover(
        &mut self,
        stamp: InteractionStamp,
        raw_hit: Option<&GeometricHit>,
        resolved_hover: Option<&viewport_protocol::SceneAnchor>,
        logical_hover: Option<&viewport_protocol::HierarchyGroupHover>,
        group_coverage: Option<&viewport_protocol::HierarchyGroupCoverageSnapshot>,
        actions: ActionContext<'_>,
    ) -> Option<InteractionReadModel> {
        let logical_hover = raw_hit.and(logical_hover);
        let resolved_hover = if logical_hover.is_some() {
            None
        } else {
            resolved_hover
        };
        if self
            .context
            .as_ref()
            .is_some_and(|context| context.stamp != stamp || !actions.ready)
        {
            self.context = None;
        }
        if !self.subscription.active() {
            return None;
        }
        let active_tool = self.tool.as_ref().map(|tool| tool.identity);
        // Stamp plus compact availability inputs cover all domain changes.
        // Hover-only updates do not rebuild command lists if nothing changed.
        let key = AvailabilityKey {
            ready: actions.ready,
            controller: actions.controller,
            camera_free: actions.camera_free,
            section_enabled: actions.section_enabled,
            section_visible: actions.section_visible,
            crop_enabled: actions.crop.pose.is_some(),
            crop_selection_ready: actions.crop_selection_ready,
            tool_active: actions.tool_active,
            tool_dragging: actions.tool_dragging,
            selection_revision: stamp.selection_revision,
        };
        let unchanged = self.published.as_ref().is_some_and(|previous| {
            previous.stamp == stamp
                && previous.active_tool == active_tool
                && previous.crop == actions.crop
                && previous.raw_hit.as_ref() == raw_hit
                && previous.resolved_hover.as_ref() == resolved_hover
                && previous.logical_hover.as_ref() == logical_hover
                && previous.group_coverage.as_ref() == group_coverage
                && previous.context.as_ref().map(|context| context.id)
                    == self.context_for(stamp).map(|context| context.id)
        });
        if unchanged && self.availability_key == Some(key) && !self.force_publish {
            return None;
        }
        let reusable = self.published.as_ref().filter(|previous| {
            self.availability_key == Some(key)
                && previous.active_tool == active_tool
                && previous.stamp.stage_generation == stamp.stage_generation
                && previous.stamp.scene_revision == stamp.scene_revision
        });
        let context = self.context_for(stamp).cloned().map(|mut context| {
            context.available_actions = reusable
                .and_then(|previous| previous.context.as_ref())
                .filter(|previous| {
                    previous.id == context.id && previous.resolved_target == context.resolved_target
                })
                .map_or_else(
                    || {
                        ActionContext {
                            target: context.resolved_target.as_ref(),
                            contextual: true,
                            ..actions
                        }
                        .available()
                    },
                    |previous| previous.available_actions.clone(),
                );
            context
        });
        let available_actions = reusable.map_or_else(
            || actions.available(),
            |previous| previous.available_actions.clone(),
        );
        self.availability_key = Some(key);
        // Hover-only updates don't revoke toolbar/context tokens. They carry
        // the same authority stamp and do not change the command target.
        let token = match self.published.as_ref() {
            Some(previous)
                if previous.stamp == stamp
                    && previous.active_tool == active_tool
                    && previous.crop == actions.crop
                    && previous.available_actions == available_actions
                    && previous.context == context =>
            {
                previous.token
            }
            _ => self.next_token(),
        };
        let model = InteractionReadModel {
            session: self.subscription.owner().cloned(),
            token,
            stamp,
            resolved_hover: resolved_hover.cloned(),
            logical_hover: logical_hover.cloned(),
            group_coverage: group_coverage.cloned(),
            raw_hit: raw_hit.cloned(),
            active_tool,
            available_actions,
            context,
            crop: actions.crop,
        };
        let changed = self.published.as_ref() != Some(&model) || self.force_publish;
        self.force_publish = false;
        self.published = Some(model.clone());
        changed.then_some(model)
    }

    fn validate_invocation(
        &self,
        session: Option<&SessionId>,
        token: u64,
        expected: InteractionStamp,
        stamp: InteractionStamp,
    ) -> Result<&InteractionReadModel, &'static str> {
        let Some(published) = self.published.as_ref() else {
            return Err("Interaction state is not current");
        };
        if !self.subscription.active()
            || self.subscription.owner() != session
            || published.token != token
            || published.stamp != stamp
            || expected != stamp
        {
            return Err("Stale or foreign interaction invocation");
        }
        Ok(published)
    }

    /// Native-only typed action. No wire action ID or frontend control is added.
    pub(super) fn invoke_inspection(
        &mut self,
        request: super::inspection::InspectionInvocation<'_>,
        stamp: InteractionStamp,
        actions: ActionContext<'_>,
        mode: viewport_protocol::RenderMode,
        inspection: &mut crate::viewport::navigation::section_box::clipping::InspectionTransparency,
    ) -> Result<(), &'static str> {
        self.validate_invocation(Some(request.session), request.token, request.stamp, stamp)?;
        if !actions.ready
            || !actions.controller
            || self.owns_pointer()
            || actions.contextual
            || stamp.stage_generation == 0
        {
            return Err("Inspection action is not currently admitted");
        }
        if request.opacity.is_some()
            && (actions.selection.targets.is_empty()
                || !matches!(
                    mode,
                    viewport_protocol::RenderMode::Shaded
                        | viewport_protocol::RenderMode::UniformColor
                ))
        {
            return Err("Inspection requires an active selection and supported render mode");
        }
        inspection.set(stamp.stage_generation, request.opacity)?;
        self.published = None;
        self.context = None;
        Ok(())
    }

    /// Admit once using live backend context, not a client's cached availability.
    pub(crate) fn invoke(
        &mut self,
        session: Option<&SessionId>,
        request: &InteractionRequest,
        stamp: InteractionStamp,
        actions: ActionContext<'_>,
    ) -> Result<ActionResolution, &'static str> {
        let InteractionRequest::Invoke {
            action_id,
            token,
            stamp: expected,
            context_id,
            tool_token,
        } = request
        else {
            return Err("Not an action invocation");
        };
        let published = self.validate_invocation(session, *token, *expected, stamp)?;
        if self.tool.as_ref().map(|tool| tool.identity.token) != *tool_token
            || published.crop.pose != actions.crop.pose
        {
            return Err("Stale tool token");
        }
        let action = InteractionActionId::from_id(action_id).ok_or("Unknown interaction action")?;
        let context = match context_id {
            Some(id) => Some(
                self.context_for(stamp)
                    .filter(|context| context.id == *id)
                    .ok_or("Context request expired")?,
            ),
            None => None,
        };
        let offered = match context_id {
            Some(id) => published
                .context
                .as_ref()
                .filter(|context| context.id == *id)
                .map(|context| &context.available_actions),
            None => Some(&published.available_actions),
        };
        if !offered.is_some_and(|ids| ids.iter().any(|id| id == action_id)) {
            return Err("Action was not offered by this invocation token");
        }
        let current = ActionContext {
            contextual: context.is_some(),
            target: context.and_then(|context| context.resolved_target.as_ref()),
            ..actions
        };
        let resolution = current
            .resolve(action)
            .ok_or("Action is unavailable in current interaction context")?;
        // Consume before executing. A retry/replay requires a new token even
        // for an action whose underlying command makes no state change.
        self.published = None;
        self.context = None;
        Ok(resolution)
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/interaction_state_tests.rs"]
mod tests;
