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

#[derive(Clone, Copy, PartialEq, Eq)]
struct ContextBoundsKey {
    stage_generation: u64,
    stamp_scene_revision: u64,
    scene_revision: u64,
    binding_revision: u64,
    selection_revision: u64,
    hierarchy_revision: u64,
    camera_revision: u64,
    frame_ptr: usize,
}

struct PendingContext {
    request: ContextRequest,
    stamp: InteractionStamp,
    frame:
        Option<std::sync::Arc<crate::viewport::navigation::selection::rectangle_frame::FrameStamp>>,
    surface: Option<super::surface::QualifiedSurface>,
    automatic: bool,
    tool_token: Option<u64>,
    bounds_ready: Option<(ContextBoundsKey, bool)>,
}

struct AlignmentTool {
    identity: viewport_protocol::viewport::interaction::ActiveInteractionTool,
    origin: CommandOrigin,
    scope: super::ToolScope,
    input_epoch: Option<u64>,
}

struct ImportRepositionLease {
    identity: viewport_protocol::viewport::interaction::ActiveInteractionTool,
    origin: CommandOrigin,
    stage: u64,
    stream: u64,
    input_epoch: Option<u64>,
    drag: Option<AdmittedDrag>,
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
    alignment_active: bool,
    reposition_active: bool,
    eligibility: super::actions::ScopeEligibility,
    selection_revision: u64,
}

#[derive(Resource, Default)]
pub(crate) struct InteractionState {
    subscription: Subscription,
    serial: u64,
    published: Option<InteractionReadModel>,
    context: Option<PendingContext>,
    tool: Option<SectionTool>,
    alignment: Option<AlignmentTool>,
    reposition: Option<ImportRepositionLease>,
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
        self.active() || self.blocked_gesture.is_some()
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

    pub(super) fn request_gizmo_reset(&mut self) {
        self.reset_gizmo = true;
    }

    pub(crate) fn take_gizmo_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset_gizmo)
    }

    pub(crate) fn invalidate(&mut self) {
        self.context = None;
        self.published = None;
    }

    pub(crate) fn active(&self) -> bool {
        self.tool.is_some() || self.alignment.is_some() || self.reposition.is_some()
    }

    pub(crate) fn alignment_active(&self) -> bool {
        self.alignment.is_some()
    }

    pub(crate) fn import_reposition_active(&self) -> bool {
        self.reposition.is_some()
    }

    fn active_identity(
        &self,
    ) -> Option<viewport_protocol::viewport::interaction::ActiveInteractionTool> {
        self.reposition
            .as_ref()
            .map(|lease| lease.identity)
            .or_else(|| self.alignment.as_ref().map(|alignment| alignment.identity))
            .or_else(|| self.tool.as_ref().map(|tool| tool.identity))
    }

    pub(crate) fn tool_origin(&self) -> Option<&CommandOrigin> {
        self.reposition
            .as_ref()
            .map(|lease| &lease.origin)
            .or_else(|| self.alignment.as_ref().map(|alignment| &alignment.origin))
            .or_else(|| self.tool.as_ref().map(|tool| &tool.origin))
    }

    pub(crate) fn begin_import_reposition(
        &mut self,
        input: Option<&ViewportNavigationInput>,
        origin: &CommandOrigin,
        stage: u64,
        stream: u64,
    ) -> Option<u64> {
        if self.owns_pointer() {
            return None;
        }
        if input.is_some_and(|input| input.surface_pick_active() || input.has_selection_owner()) {
            self.retire_on_reconcile = true;
        }
        let token = self.next_token();
        let input_epoch = (!self.retire_on_reconcile)
            .then(|| {
                input
                    .filter(|input| origin == input.command_origin())
                    .map(ViewportNavigationInput::primary_epoch)
            })
            .flatten();
        self.reposition = Some(ImportRepositionLease {
            identity: viewport_protocol::viewport::interaction::ActiveInteractionTool {
                token,
                kind:
                    viewport_protocol::viewport::interaction::InteractionToolKind::ImportReposition,
            },
            origin: origin.clone(),
            stage,
            stream,
            input_epoch,
            drag: None,
        });
        self.invalidate();
        Some(token)
    }

    pub(super) fn take_retire_on_reconcile(&mut self) -> bool {
        std::mem::take(&mut self.retire_on_reconcile)
    }

    pub(crate) fn end_import_reposition(&mut self, input: Option<&ViewportNavigationInput>) {
        if self.reposition.take().is_some() {
            self.blocked_gesture = input.and_then(ViewportNavigationInput::held_gesture_id);
            self.reset_gizmo = true;
            self.invalidate();
        }
    }

    pub(crate) fn reconcile_import_reposition(
        &mut self,
        input: &ViewportNavigationInput,
        locked: bool,
        stage: u64,
        stream: u64,
    ) -> bool {
        if self.blocked_gesture != input.held_gesture_id() {
            self.blocked_gesture = None;
        }
        let cancel = self.reposition.as_mut().is_some_and(|lease| {
            if &lease.origin != input.command_origin() {
                return false;
            }
            if lease.input_epoch.is_none() {
                lease.input_epoch = Some(input.primary_epoch());
                lease.stream = stream;
            }
            locked
                || lease.stage != stage
                || lease.stream != stream
                || lease.input_epoch != Some(input.primary_epoch())
        });
        if cancel {
            self.end_import_reposition(Some(input));
            return true;
        }
        false
    }

    pub(super) fn reposition_drag(&self) -> Option<AdmittedDrag> {
        self.reposition.as_ref().and_then(|lease| lease.drag)
    }

    pub(super) fn reposition_drag_for_gesture(&self, gesture_id: u64) -> Option<AdmittedDrag> {
        self.reposition_drag()
            .filter(|drag| drag.gesture_revision == gesture_id)
    }

    pub(super) fn start_reposition_drag(&mut self, drag: AdmittedDrag) {
        if let Some(lease) = self.reposition.as_mut() {
            lease.drag = Some(drag);
        }
    }

    pub(super) fn clear_reposition_drag(&mut self) {
        if let Some(lease) = self.reposition.as_mut() {
            lease.drag = None;
        }
    }

    pub(crate) fn begin_alignment(
        &mut self,
        input: &ViewportNavigationInput,
        origin: &CommandOrigin,
        scope: super::ToolScope,
    ) -> bool {
        if self.owns_pointer() || self.retire_on_reconcile {
            return false;
        }
        let token = self.next_token();
        self.alignment = Some(AlignmentTool {
            identity: viewport_protocol::viewport::interaction::ActiveInteractionTool {
                token,
                kind:
                    viewport_protocol::viewport::interaction::InteractionToolKind::SurfaceAlignment,
            },
            origin: origin.clone(),
            scope,
            input_epoch: (origin == input.command_origin()).then(|| input.primary_epoch()),
        });
        self.invalidate();
        true
    }

    pub(crate) fn end_alignment(&mut self, input: &ViewportNavigationInput) {
        if self.alignment.take().is_some() {
            self.blocked_gesture = input.held_gesture_id();
            self.invalidate();
        }
    }

    pub(crate) fn reconcile_alignment(
        &mut self,
        input: &ViewportNavigationInput,
        locked: bool,
        scope: super::ToolScope,
    ) {
        if self.blocked_gesture != input.held_gesture_id() {
            self.blocked_gesture = None;
        }
        let cancel = self.alignment.as_mut().is_some_and(|alignment| {
            if &alignment.origin != input.command_origin() {
                return false;
            }
            if alignment.input_epoch.is_none() {
                alignment.input_epoch = Some(input.primary_epoch());
                alignment.scope.stream = scope.stream;
            }
            locked
                || alignment.scope != scope
                || alignment.input_epoch != Some(input.primary_epoch())
        });
        if cancel {
            self.end_alignment(input);
        }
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
        self.end_alignment(input);
        self.end_import_reposition(Some(input));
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
        self.end_alignment(input);
        self.end_import_reposition(Some(input));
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
            if self.alignment.take().is_some() {
                self.blocked_gesture = held;
                self.invalidate();
            }
            if self.reposition.take().is_some() {
                self.blocked_gesture = held;
                self.reset_gizmo = true;
                self.invalidate();
            }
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
        self.drag().is_some() || self.reposition_drag().is_some()
    }

    pub(crate) fn accept_context(
        &mut self,
        position: Vec2,
        viewport: Vec2,
        raw_hit: Option<GeometricHit>,
        resolved_target: Option<viewport_protocol::SceneAnchor>,
        stamp: InteractionStamp,
    ) {
        if self.owns_pointer() {
            return;
        }
        self.install_context(position, viewport, raw_hit, resolved_target, stamp, None);
    }

    /// Only a live, idle box-tool lease can authorize a non-object tool menu.
    /// A right click never hands ordinary selection ownership back to the picker.
    pub(crate) fn accept_tool_context(
        &mut self,
        position: Vec2,
        viewport: Vec2,
        stamp: InteractionStamp,
    ) -> bool {
        let Some(tool) = self.tool.as_ref() else {
            return false;
        };
        if self.blocked()
            || self.dragging()
            || self.alignment_active()
            || !scope_matches_stamp(tool.scope, stamp)
        {
            return false;
        }
        let token = tool.identity.token;
        self.install_context(position, viewport, None, None, stamp, Some(token))
    }

    /// Geometry clicks in the one-shot alignment lease are not ordinary menus.
    pub(crate) fn accept_alignment_context(
        &mut self,
        position: Vec2,
        viewport: Vec2,
        raw_hit: Option<GeometricHit>,
        resolved_target: Option<viewport_protocol::SceneAnchor>,
        stamp: InteractionStamp,
    ) -> bool {
        let Some(alignment) = self.alignment.as_ref() else {
            return false;
        };
        if self.blocked() || !scope_matches_stamp(alignment.scope, stamp) {
            return false;
        }
        let token = alignment.identity.token;
        self.install_context(
            position,
            viewport,
            raw_hit,
            resolved_target,
            stamp,
            Some(token),
        )
    }

    fn install_context(
        &mut self,
        position: Vec2,
        viewport: Vec2,
        raw_hit: Option<GeometricHit>,
        resolved_target: Option<viewport_protocol::SceneAnchor>,
        stamp: InteractionStamp,
        tool_token: Option<u64>,
    ) -> bool {
        if !position.is_finite()
            || !viewport.is_finite()
            || viewport.min_element() <= 0.0
            || !position.cmpge(Vec2::ZERO).all()
            || !position.cmple(viewport).all()
        {
            return false;
        }
        let id = self.next_token();
        // Preserve the geometric hit independently of the resolved target.
        self.context = Some(PendingContext {
            stamp,
            frame: None,
            surface: None,
            automatic: false,
            tool_token,
            bounds_ready: None,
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
        true
    }

    pub(crate) fn attach_surface(
        &mut self,
        stamp: InteractionStamp,
        frame: Option<
            std::sync::Arc<crate::viewport::navigation::selection::rectangle_frame::FrameStamp>,
        >,
        surface: Option<super::surface::QualifiedSurface>,
        automatic: bool,
    ) {
        if let Some(context) = self
            .context
            .as_mut()
            .filter(|context| context.stamp == stamp)
        {
            context.frame = frame;
            context.surface = surface;
            context.automatic = automatic;
            context.bounds_ready = None;
        }
    }

    /// Input-originated failures use the existing viewport rejection-event route. The
    /// lease stays active for another pick or Cancel, without camera mutation.
    pub(crate) fn report_alignment_failure(
        &mut self,
        sequence: u64,
        reason: &str,
        outbox: Option<&mut crate::viewport::presentation::ViewportEventOutbox>,
    ) {
        if !self.alignment_active() {
            return;
        }
        self.invalidate();
        let reason = format!("{reason}. Pick another surface or cancel alignment.");
        bevy::log::warn!(target: "viewport::selection", "{reason}");
        if let Some(outbox) = outbox {
            outbox.push(viewport_protocol::ViewportEventEnvelope::new(
                None,
                viewport_protocol::ViewportEvent::CommandRejected {
                    request_id: format!("surface-pick-{sequence}"),
                    reason,
                },
            ));
        }
    }

    /// The automatic action uses precisely the same offered token and registry
    /// as a menu invocation. Consume the internal one-shot dispatch marker.
    pub(crate) fn automatic_context_pending(&self, model: &InteractionReadModel) -> bool {
        self.context.as_ref().is_some_and(|context| {
            context.automatic
                && context.stamp == model.stamp
                && model
                    .context
                    .as_ref()
                    .is_some_and(|offered| offered.id == context.request.id)
        })
    }

    pub(crate) fn take_automatic_invocation(
        &mut self,
        model: &InteractionReadModel,
    ) -> Option<InteractionRequest> {
        let context = self
            .context
            .as_mut()
            .filter(|context| context.automatic && context.stamp == model.stamp)?;
        context.automatic = false;
        let action_id = InteractionActionId::AlignToSurface.stable_id();
        if !model.context.as_ref().is_some_and(|offered| {
            offered.id == context.request.id
                && offered.available_actions.iter().any(|id| id == action_id)
        }) {
            return None;
        }
        Some(InteractionRequest::Invoke {
            action_id: action_id.into(),
            token: model.token,
            stamp: model.stamp,
            context_id: Some(context.request.id),
            tool_token: model.active_tool.map(|tool| tool.token),
        })
    }

    pub(crate) fn context_frame_matches(
        &self,
        stamp: InteractionStamp,
        current: Option<&crate::viewport::navigation::selection::rectangle_frame::FrameStamp>,
    ) -> bool {
        self.context
            .as_ref()
            .filter(|context| context.stamp == stamp)
            .and_then(|context| context.frame.as_deref())
            .is_some_and(|frame| Some(frame) == current)
    }

    fn context_for(&self, stamp: InteractionStamp) -> Option<&ContextRequest> {
        let lease = self.active_identity().map(|tool| tool.token);
        self.context
            .as_ref()
            .filter(|context| context.stamp == stamp && context.tool_token == lease)
            .map(|context| &context.request)
    }

    /// Publication and invocation share the exact same scope capability checks.
    /// No complete geometry traversal on hover: contextual bounds are cached
    /// only on the short-lived immutable request, not in another scene index.
    pub(crate) fn qualify_actions(
        &mut self,
        stamp: InteractionStamp,
        actions: &mut ActionContext<'_>,
        scene: &crate::viewport::rendering::scene::SceneAnchorIndex,
        fit: &crate::viewport::navigation::section_box::crop::CropFitSources<'_, '_>,
        revalidate_context_bounds: bool,
    ) {
        actions.eligibility.selection_visibility =
            scene.presentation_visibility_scope_ready(&actions.selection.targets);
        actions.eligibility.visibility_roots = scene.presentation_visibility_roots_ready();
        actions.eligibility.scene_bounds = fit.scene_ready(scene, stamp.selection_revision);
        let lease = self.active_identity().map(|tool| tool.token);
        let Some(context) = self
            .context
            .as_mut()
            .filter(|context| context.stamp == stamp && context.tool_token == lease)
        else {
            return;
        };
        if lease.is_some() {
            return;
        }
        let target = context.request.resolved_target.as_ref();
        actions.eligibility.context_target =
            target.is_some_and(|target| scene.contains_logical_anchor(target));
        if !actions.eligibility.context_target {
            return;
        }
        let targets = super::actions::scoped_targets(actions.selection, target, true);
        actions.eligibility.context_visibility =
            scene.presentation_visibility_scope_ready(&targets);
        let Some(frame) = context.frame.as_ref() else {
            context.bounds_ready = None;
            return;
        };
        if targets == actions.selection.targets {
            context.bounds_ready = None;
            actions.eligibility.context_bounds = actions.crop_selection_ready;
            return;
        }
        let key = ContextBoundsKey {
            stage_generation: stamp.stage_generation,
            stamp_scene_revision: stamp.scene_revision,
            scene_revision: scene.revision(),
            binding_revision: scene.resident_binding_revision(),
            selection_revision: stamp.selection_revision,
            hierarchy_revision: stamp.hierarchy_revision,
            camera_revision: stamp.camera_revision,
            frame_ptr: std::sync::Arc::as_ptr(frame) as usize,
        };
        let qualified = if revalidate_context_bounds
            || context
                .bounds_ready
                .is_none_or(|(cached_key, _)| cached_key != key)
        {
            let ready = fit.contextual_bounds(&targets, scene).is_some();
            context.bounds_ready = Some((key, ready));
            ready
        } else {
            context.bounds_ready.is_some_and(|(_, ready)| ready)
        };
        actions.eligibility.context_bounds = qualified;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn refresh_with_reposition(
        &mut self,
        stamp: InteractionStamp,
        raw_hit: Option<&GeometricHit>,
        resolved_hover: Option<&viewport_protocol::SceneAnchor>,
        logical_hover: Option<&viewport_protocol::HierarchyGroupHover>,
        group_coverage: Option<&viewport_protocol::HierarchyGroupCoverageSnapshot>,
        import_reposition: Option<viewport_protocol::ImportRepositionReadModel>,
        actions: ActionContext<'_>,
    ) -> Option<InteractionReadModel> {
        let logical_hover = raw_hit.and(logical_hover);
        let resolved_hover = if logical_hover.is_some() {
            None
        } else {
            resolved_hover
        };
        if self.context.is_some() && (self.context_for(stamp).is_none() || !actions.ready) {
            self.context = None;
        }
        if !self.subscription.active() {
            return None;
        }
        let active_tool = self.active_identity();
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
            alignment_active: actions.alignment_active,
            reposition_active: self.reposition.is_some(),
            eligibility: actions.eligibility,
            selection_revision: stamp.selection_revision,
        };
        let unchanged = self.published.as_ref().is_some_and(|previous| {
            previous.stamp == stamp
                && previous.active_tool == active_tool
                && previous.crop == actions.crop
                && previous.import_reposition == import_reposition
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
                            surface_ready: self
                                .context
                                .as_ref()
                                .is_some_and(|pending| pending.surface.is_some()),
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
                    && previous.import_reposition == import_reposition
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
            import_reposition,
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
        if self.active_identity().map(|tool| tool.token) != *tool_token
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
            surface_ready: context.is_some()
                && self
                    .context
                    .as_ref()
                    .is_some_and(|pending| pending.surface.is_some()),
            ..actions
        };
        let resolution = if action == InteractionActionId::AlignToSurface && context.is_some() {
            if !current.allows(action) {
                return Err("Surface alignment is unavailable");
            }
            ActionResolution::AlignSurface(
                self.context
                    .as_ref()
                    .and_then(|pending| pending.surface.clone())
                    .ok_or("Surface proof expired")?,
            )
        } else {
            current
                .resolve(action)
                .ok_or("Action is unavailable in current interaction context")?
        };
        // Consume before executing. A retry/replay requires a new token even
        // for an action whose underlying command makes no state change.
        self.published = None;
        self.context = None;
        Ok(resolution)
    }
}

fn scope_matches_stamp(scope: super::ToolScope, stamp: InteractionStamp) -> bool {
    scope.stage == stamp.stage_generation
        && scope.scene == stamp.scene_revision
        && scope.selection == stamp.selection_revision
        && scope.stream == stamp.stream_generation
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/interaction_state_tests.rs"]
mod tests;
