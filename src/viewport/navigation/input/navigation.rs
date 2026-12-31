//! Shared navigation state for native windows and remote video surfaces.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use bevy::ecs::message::MessageCursor;
use bevy::input::mouse::{AccumulatedMouseScroll, MouseScrollUnit};
use bevy::prelude::*;
use bevy::window::{PrimaryWindow, WindowEvent};
use viewport_protocol::{
    ButtonState, FocusState, InputCommand, InputModifiers, KeyboardInput, PointerButtons,
    PointerMotion,
};

use super::ViewerInteractionGate;
use super::gesture::{GestureArbitration, GestureOwner, NavigationMotion};
use crate::viewport::presentation::queues::CommandOrigin;
use crate::viewport::rendering::offscreen::HeadlessInputWindow;
use viewport_protocol::viewport::interaction::DRAG_THRESHOLD_LOGICAL_PIXELS;

const REMOTE_INPUT_TIMEOUT: Duration = Duration::from_millis(750);
const REMOTE_PAN_MULTIPLIER: f32 = 2.0;
const PRIMARY_EDGE_CAPACITY: usize = 64;

/// Native Bevy receives an ordered `WindowEvent` stream. `MouseButtonInput`
/// by itself contains no pointer position or modifiers, and the `Window`
/// resource stores only the latest cursor. Reconstruct button snapshots while
/// traversing cursor, keyboard and button events in their original order.
/// This state is local to the native-window adapter, not the remote or Mara host.
#[derive(Default)]
pub(crate) struct NativeOrderedInput {
    window: Option<Entity>,
    focused: bool,
    cursor: Option<Vec2>,
    modifier_keys: HashSet<KeyCode>,
}

impl NativeOrderedInput {
    fn reset_pointer(&mut self, input: &mut ViewportNavigationInput) {
        self.cursor = None;
        input.release_input();
    }

    fn modifiers(&self) -> InputModifiers {
        let pressed =
            |left, right| self.modifier_keys.contains(&left) || self.modifier_keys.contains(&right);
        InputModifiers {
            shift: pressed(KeyCode::ShiftLeft, KeyCode::ShiftRight),
            control: pressed(KeyCode::ControlLeft, KeyCode::ControlRight),
            alt: pressed(KeyCode::AltLeft, KeyCode::AltRight),
            meta: pressed(KeyCode::SuperLeft, KeyCode::SuperRight),
        }
    }

    fn update_key(&mut self, code: KeyCode, is_pressed: bool) {
        if !matches!(
            code,
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        ) {
            return;
        }
        if is_pressed {
            self.modifier_keys.insert(code);
        } else {
            self.modifier_keys.remove(&code);
        }
    }

    fn apply_event(
        &mut self,
        event: &WindowEvent,
        window: Entity,
        viewport: Vec2,
        enabled: bool,
        input: &mut ViewportNavigationInput,
    ) {
        match event {
            WindowEvent::CursorMoved(moved) if moved.window == window && self.focused => {
                self.cursor = moved.position.is_finite().then_some(moved.position);
                if enabled {
                    input.record_ordered_position(self.cursor);
                }
            }
            WindowEvent::MouseWheel(wheel) if enabled && wheel.window == window && self.focused => {
                let scale = match wheel.unit {
                    MouseScrollUnit::Line => 1.0,
                    MouseScrollUnit::Pixel => 1.0 / 32.0,
                };
                input.record_ordered_scroll(Vec2::new(wheel.x, wheel.y) * scale);
            }
            WindowEvent::CursorLeft(left) if left.window == window => {
                self.reset_pointer(input);
            }
            WindowEvent::KeyboardInput(key) if key.window == window && self.focused => {
                self.update_key(key.key_code, key.state.is_pressed());
            }
            WindowEvent::KeyboardFocusLost(_) => {
                self.modifier_keys.clear();
                self.reset_pointer(input);
            }
            WindowEvent::WindowFocused(change) if change.window == window => {
                self.focused = change.focused;
                if !change.focused {
                    self.modifier_keys.clear();
                    self.reset_pointer(input);
                }
            }
            WindowEvent::WindowResized(change) if change.window == window => {
                self.reset_pointer(input);
            }
            WindowEvent::WindowScaleFactorChanged(change) if change.window == window => {
                self.reset_pointer(input);
            }
            WindowEvent::MouseButtonInput(edge) if enabled && edge.window == window => {
                if !self.focused {
                    return;
                }
                let Some(position) = self.cursor.filter(|position| {
                    position.is_finite()
                        && position.cmpge(Vec2::ZERO).all()
                        && position.cmplt(viewport).all()
                }) else {
                    // Never interpret N unordered button edges at the final
                    // `Window::cursor_position` (the bug in F-C06-I5-01).
                    self.reset_pointer(input);
                    bevy::log::debug!(
                        target: "viewport::input",
                        "discarded native button edge without event-ordered cursor"
                    );
                    return;
                };
                let mut buttons = input.buttons;
                match edge.button {
                    MouseButton::Left => buttons.primary = edge.state.is_pressed(),
                    MouseButton::Right => buttons.secondary = edge.state.is_pressed(),
                    MouseButton::Middle => buttons.auxiliary = edge.state.is_pressed(),
                    _ => return,
                }
                input.record_button_state_at(buttons, Some(position), self.modifiers());
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NavigationSample {
    pub(crate) motion: NavigationMotion,
    pub(crate) gesture_id: u64,
    pub(crate) delta: Vec2,
    pub(crate) wheel: Vec2,
    pub(crate) pan_multiplier: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum GesturePhase {
    Press,
    Release,
    Cancel,
    Escape,
    Navigation(NavigationSample),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum FocusAdmission {
    #[default]
    Armed,
    MenuTransfer,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickGestureKind {
    Selection,
    Context,
}

/// Ordered, renderer-neutral button edge. The pointer location is sampled at
/// the edge, not from the last coalesced motion received in this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GestureEdge {
    pub(crate) phase: GesturePhase,
    /// Physical button levels immediately after this ordered transition.
    pub(crate) buttons: PointerButtons,
    pub(crate) kind: PickGestureKind,
    pub(crate) dragged: bool,
    /// Press-time identity, stable even when ownership invalidates action tokens.
    pub(crate) gesture_revision: u64,
    pub(crate) position: Option<Vec2>,
    pub(crate) modifiers: InputModifiers,
    pub(crate) viewport_size: Vec2,
    pub(crate) generation: u64,
}

/// Host UI capture state (populated by Mara native host, `false` in headless).
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostUiInputCapture {
    pub(crate) wants_pointer: bool,
    pub(crate) wants_keyboard: bool,
}

pub(crate) fn ui_wants_pointer_input(capture: Option<Res<HostUiInputCapture>>) -> bool {
    capture.is_some_and(|c| c.wants_pointer)
}

pub(crate) fn ui_wants_keyboard_input(capture: Option<Res<HostUiInputCapture>>) -> bool {
    capture.is_some_and(|c| c.wants_keyboard)
}

/// Renderer-neutral input consumed by the arcball camera.
#[derive(Resource, Debug)]
pub(crate) struct ViewportNavigationInput {
    pub(crate) pointer_delta: Vec2,
    pub(crate) wheel_delta: Vec2,
    pub(crate) buttons: PointerButtons,
    pub(crate) modifiers: InputModifiers,
    pub(crate) viewport_size: Vec2,
    presentation_revision: Option<(u64, u64)>,
    pub(crate) pointer_position: Option<Vec2>,
    pub(crate) focused: bool,
    pub(crate) generation: u64,
    /// Remote video surfaces use a larger pan response because CSS pixels
    /// are not the same interaction scale as a native Bevy window. Native
    /// input resets this to `1.0` and is therefore unchanged.
    pub(crate) pan_multiplier: f32,
    hierarchy_steps: VecDeque<bool>,
    gesture: GestureArbitration,
    // The live invocation revision is independent of the admitted tool press.
    gesture_revision: u64,
    physical_gesture_id: u64,
    // Exclusive gesture identity survives chord cancellation until all-up.
    tool_gesture_id: Option<u64>,
    travel_start: Option<Vec2>,
    travel_dragged: bool,
    tool_owns_pointer: bool,
    allow_tool_navigation: bool,
    surface_pick: bool,
    tool_context: Option<GestureEdge>,
    tool_context_release: Option<GestureEdge>,
    focus_admission: FocusAdmission,
    pub(crate) logical_pixels_per_input_unit: f32,
    primary_edges: VecDeque<GestureEdge>,
    // Only the interaction dispatcher may qualify a gesture for ordinary picking.
    selection_owner: Option<u64>,
    // Motion and button transactions share the FIFO. Only the dispatcher can
    // expose its navigation head to the existing camera executor.
    ordered_camera: bool,
    camera_authorized: bool,
    ordered_pointer_anchor: Option<Vec2>,
    last_reliable_motion_sequence: u64,
    primary_edges_overflowed: bool,
    primary_epoch: u64,
    command_origin: CommandOrigin,
    reliable_pointer: Option<PointerMotion>,
    last_input_sequence: u64,
    last_motion_sequence: u64,
    remote_last_activity: Option<Instant>,
}

impl Default for ViewportNavigationInput {
    fn default() -> Self {
        Self {
            presentation_revision: None,
            pointer_delta: Vec2::ZERO,
            wheel_delta: Vec2::ZERO,
            buttons: PointerButtons::default(),
            modifiers: InputModifiers::default(),
            viewport_size: Vec2::new(1400.0, 900.0),
            pointer_position: None,
            focused: true,
            generation: 0,
            pan_multiplier: 1.0,
            hierarchy_steps: VecDeque::new(),
            gesture: GestureArbitration::default(),
            gesture_revision: 0,
            physical_gesture_id: 0,
            tool_gesture_id: None,
            travel_start: None,
            travel_dragged: false,
            tool_owns_pointer: false,
            allow_tool_navigation: false,
            surface_pick: false,
            tool_context: None,
            tool_context_release: None,
            focus_admission: FocusAdmission::Armed,
            logical_pixels_per_input_unit: 1.0,
            primary_edges: VecDeque::new(),
            selection_owner: None,
            ordered_camera: false,
            camera_authorized: false,
            ordered_pointer_anchor: None,
            last_reliable_motion_sequence: 0,
            primary_edges_overflowed: false,
            primary_epoch: 0,
            command_origin: CommandOrigin::TrustedLocal,
            reliable_pointer: None,
            last_input_sequence: 0,
            last_motion_sequence: 0,
            remote_last_activity: None,
        }
    }
}

impl ViewportNavigationInput {
    /// Every retained edge in this input epoch belongs to the latched origin.
    pub(crate) fn bind_command_origin(&mut self, origin: CommandOrigin) {
        if self.command_origin != origin {
            self.clear_remote_state();
            self.command_origin = origin;
        }
    }

    pub(crate) fn command_origin(&self) -> &CommandOrigin {
        &self.command_origin
    }

    pub(crate) fn with_viewport_size(width: u32, height: u32) -> Self {
        Self {
            viewport_size: Vec2::new(width.max(1) as f32, height.max(1) as f32),
            ..Default::default()
        }
    }

    pub(crate) fn reset_frame_motion(&mut self) {
        self.pointer_delta = Vec2::ZERO;
        self.wheel_delta = Vec2::ZERO;
        self.camera_authorized = false;
    }

    /// The current owner is shared by the pick and camera consumers.
    pub(crate) fn gesture_owner(&self) -> GestureOwner {
        self.gesture.owner()
    }

    pub(crate) fn navigation_motion(&self) -> NavigationMotion {
        if !self.camera_navigation_admitted()
            || self
                .held_gesture_id()
                .is_some_and(|id| self.tool_gesture_id == Some(id))
        {
            NavigationMotion::None
        } else {
            self.gesture.navigation(self.buttons)
        }
    }

    pub(crate) fn pick_admitted(&self) -> bool {
        !self.tool_owns_pointer || self.surface_pick
    }

    pub(crate) fn camera_navigation_admitted(&self) -> bool {
        (!self.tool_owns_pointer || self.allow_tool_navigation) && !self.surface_pick
    }

    pub(crate) fn set_tool_navigation_allowed(&mut self, allowed: bool) {
        self.allow_tool_navigation = allowed;
    }

    pub(crate) fn peek_ordered_edge(&self) -> Option<GestureEdge> {
        self.primary_edges.front().copied()
    }

    /// An idle focus transfer preserves released gestures for resolution.
    pub(crate) fn can_resolve_pick(&self) -> bool {
        self.focused || self.focus_admission == FocusAdmission::MenuTransfer
    }

    pub(crate) fn record_hierarchy_step(&mut self, reverse: bool) {
        if self.focused
            && self.pick_admitted()
            && self.idle_for_actions()
            && self.pointer_position.is_some()
            && self.hierarchy_steps.len() < 32
        {
            self.hierarchy_steps.push_back(reverse);
        }
    }
    pub(crate) fn take_hierarchy_steps(&mut self) -> Vec<bool> {
        self.hierarchy_steps.drain(..).collect()
    }
    pub(crate) fn idle_for_actions(&self) -> bool {
        self.buttons == PointerButtons::default()
            && self.wheel_delta == Vec2::ZERO
            && !self.has_selection_owner()
            && self.primary_edges.is_empty()
    }

    pub(crate) fn surface_pick_active(&self) -> bool {
        self.surface_pick
    }

    pub(crate) fn take_tool_context(&mut self) -> Option<GestureEdge> {
        self.tool_context_release.take()
    }

    pub(crate) fn set_surface_ownership(&mut self, owned: bool) {
        if self.surface_pick != owned {
            self.surface_pick = owned;
            self.set_tool_ownership(owned);
        }
    }

    pub(crate) fn take_escape_head(&mut self) -> bool {
        if self
            .primary_edges
            .front()
            .is_some_and(|edge| edge.phase == GesturePhase::Escape)
        {
            self.primary_edges.pop_front();
            return true;
        }
        false
    }

    pub(crate) fn drop_navigation_head(&mut self) {
        while self.navigation_at_head() {
            self.primary_edges.pop_front();
        }
    }

    pub(crate) fn set_tool_ownership(&mut self, owned: bool) {
        if !owned {
            self.allow_tool_navigation = false;
        }
        if self.tool_owns_pointer != owned {
            self.tool_owns_pointer = owned;
            // Per-frame legacy deltas are not authoritative ordered samples.
            // Never retire independent queued navigation on lease transfer.
            self.reset_frame_motion();
        }
    }

    pub(crate) fn enable_ordered_camera(&mut self) {
        self.ordered_camera = true;
    }

    /// Ingest positions while the historical button state is still current.
    /// A later release cannot turn its motion into a different camera mode.
    pub(crate) fn record_ordered_position(&mut self, position: Option<Vec2>) {
        let position = position.filter(|position| position.is_finite());
        let delta = self
            .ordered_pointer_anchor
            .zip(position)
            .map_or(Vec2::ZERO, |(previous, current)| current - previous);
        self.ordered_pointer_anchor = position;
        self.observe_gesture_position(position);
        self.record_navigation_sample(delta, Vec2::ZERO);
    }

    pub(crate) fn record_ordered_scroll(&mut self, wheel: Vec2) {
        self.record_navigation_sample(Vec2::ZERO, wheel);
    }

    fn record_navigation_sample(&mut self, delta: Vec2, wheel: Vec2) {
        if !self.ordered_camera || self.primary_edges_overflowed {
            return;
        }
        // The live tool flag can still describe an earlier gesture in this
        // batch. Suppress only the physical sequence claimed by that tool.
        let gesture_id = self.held_gesture_id().unwrap_or(0);
        if self.tool_gesture_id == Some(gesture_id) {
            return;
        }
        let motion = self.gesture.navigation(self.buttons);
        let delta = if motion != NavigationMotion::None && delta.is_finite() {
            delta
        } else {
            Vec2::ZERO
        };
        // A wheel event during a potential pick/tool gesture is not an
        // independent navigation transaction. Do not zoom the retired tool.
        let wheel = if matches!(
            self.gesture.owner(),
            GestureOwner::Idle | GestureOwner::Navigation
        ) && wheel.is_finite()
        {
            wheel
        } else {
            Vec2::ZERO
        };
        if delta == Vec2::ZERO && wheel == Vec2::ZERO {
            return;
        }
        let sample = NavigationSample {
            motion,
            gesture_id,
            delta,
            wheel,
            pan_multiplier: self.pan_multiplier,
        };
        // Adjacent movement in one historical mode may be accumulated, never
        // across an edge, different gesture, viewport, or a scroll transaction.
        if wheel == Vec2::ZERO
            && let Some(last) = self.primary_edges.back_mut()
            && let GesturePhase::Navigation(previous) = &mut last.phase
            && previous.wheel == Vec2::ZERO
            && previous.motion == sample.motion
            && previous.gesture_id == sample.gesture_id
            && previous.pan_multiplier == sample.pan_multiplier
            && last.buttons == self.buttons
            && last.modifiers == self.modifiers
            && last.generation == self.generation
            && last.viewport_size == self.viewport_size
        {
            let sum = previous.delta + delta;
            if sum.is_finite() {
                previous.delta = sum;
                last.position = self.ordered_pointer_anchor;
                return;
            }
        }
        self.record_pick_edge(
            GesturePhase::Navigation(sample),
            PickGestureKind::Selection,
            self.ordered_pointer_anchor,
            self.modifiers,
            self.buttons,
        );
    }

    pub(crate) fn navigation_at_head(&self) -> bool {
        self.primary_edges
            .front()
            .is_some_and(|edge| matches!(edge.phase, GesturePhase::Navigation(_)))
    }

    /// A navigation sample is admitted only after all older transactions.
    pub(crate) fn authorize_navigation_head(&mut self, camera_free: bool) -> bool {
        if !self.navigation_at_head()
            || !self.camera_navigation_admitted()
            || self.has_selection_owner()
            || self.primary_edges_overflowed
        {
            return false;
        }
        if !camera_free || !self.focused {
            self.primary_edges.pop_front();
            bevy::log::debug!(target: "viewport::input", "rejected navigation without free focused camera");
        } else {
            self.camera_authorized = true;
        }
        true
    }

    pub(crate) fn take_camera_sample(&mut self) -> NavigationSample {
        let idle = NavigationSample {
            motion: NavigationMotion::None,
            gesture_id: 0,
            delta: Vec2::ZERO,
            wheel: Vec2::ZERO,
            pan_multiplier: self.pan_multiplier,
        };
        // Compatibility for level-only test/standalone native input. All
        // product adapters opt in to ordered input before accepting events.
        if !self.ordered_camera {
            return NavigationSample {
                motion: self.navigation_motion(),
                gesture_id: self.physical_gesture_id,
                delta: self.pointer_delta,
                wheel: self.wheel_delta,
                pan_multiplier: self.pan_multiplier,
            };
        }
        if !std::mem::take(&mut self.camera_authorized) || !self.navigation_at_head() {
            return idle;
        }
        let Some(edge) = self.primary_edges.pop_front() else {
            return idle;
        };
        if edge.generation != self.generation || edge.viewport_size != self.viewport_size {
            bevy::log::debug!(target: "viewport::input", gesture = edge.gesture_revision,
                "rejected stale camera motion");
            return idle;
        }
        let GesturePhase::Navigation(sample) = edge.phase else {
            return idle;
        };
        sample
    }

    /// Claim the physical sequence, including any navigation already recorded
    /// after a chord in this batch. Do not remove independent idle wheel or
    /// later gestures. The claim outlives the lease until this sequence is up.
    pub(crate) fn claim_tool_gesture(&mut self, id: u64) {
        self.primary_edges.retain(|edge| {
            !matches!(edge.phase, GesturePhase::Navigation(sample) if sample.gesture_id == id)
        });
        if self.held_gesture_id() == Some(id) {
            self.tool_gesture_id = Some(id);
        }
        self.camera_authorized = false;
    }

    /// Transfer only the qualified FIFO-head press. The continuation and all
    /// independent later gestures remain in the same chronological queue.
    pub(crate) fn adopt_tool_gesture(&mut self, press_id: u64) -> bool {
        if self
            .fresh_section_presses()
            .next()
            .map(|edge| edge.gesture_revision)
            != Some(press_id)
        {
            return false;
        }
        self.primary_edges.pop_front();
        self.claim_tool_gesture(press_id);
        self.set_tool_ownership(true);
        if self.gesture_revision == press_id {
            self.gesture_revision = self.gesture_revision.wrapping_add(1);
        }
        true
    }

    /// A later press cannot overtake earlier normal input. A held selection
    /// whose press was already dispatched cannot be promoted in a later frame.
    pub(crate) fn fresh_section_presses(&self) -> impl Iterator<Item = GestureEdge> + '_ {
        self.primary_edges
            .front()
            .copied()
            .into_iter()
            .filter(|press| {
                !self.primary_edges_overflowed
                    && press.phase == GesturePhase::Press
                    && press.kind == PickGestureKind::Selection
            })
    }

    /// With no older owner, discard end edges left at the head. Preserve
    /// each pending press for geometric classification before its later
    /// chord or Escape can decide which authority must handle cancellation.
    pub(crate) fn prune_unowned_prefix(&mut self) {
        while self.primary_edges.front().is_some_and(|edge| {
            matches!(
                edge.phase,
                GesturePhase::Escape | GesturePhase::Cancel | GesturePhase::Release
            )
        }) {
            self.primary_edges.pop_front();
        }
    }

    /// The unclassified presses stay in the shared FIFO. The ordinary pick
    /// consumer cannot read any of them until this dispatcher grants ownership.
    pub(crate) fn queued_presses(&self) -> impl Iterator<Item = GestureEdge> + '_ {
        self.primary_edges.iter().copied().filter(|edge| {
            edge.phase == GesturePhase::Press && self.selection_owner != Some(edge.gesture_revision)
        })
    }

    pub(crate) fn has_selection_owner(&self) -> bool {
        self.selection_owner.is_some()
    }

    pub(crate) fn classify_normal_head(&mut self) -> bool {
        if self.selection_owner.is_some()
            || (self.tool_owns_pointer && !self.surface_pick)
            || self.primary_edges_overflowed
        {
            return false;
        }
        let Some(edge) = self.primary_edges.front() else {
            return false;
        };
        if edge.phase != GesturePhase::Press {
            return false;
        }
        self.selection_owner = Some(edge.gesture_revision);
        true
    }

    /// Retire the rejected gesture only. In particular, a later held button
    /// sequence must not be retired by the rejection of a completed gesture.
    pub(crate) fn reject_unclassified_gesture(&mut self, id: u64) {
        if self.selection_owner == Some(id) {
            return;
        }
        self.primary_edges.retain(|edge| {
            edge.gesture_revision != id || matches!(edge.phase, GesturePhase::Navigation(_))
        });
        if self.held_gesture_id() == Some(id)
            && matches!(
                self.gesture.owner(),
                GestureOwner::Selection | GestureOwner::Context
            )
        {
            self.gesture.retire(self.buttons);
            self.travel_start = None;
            self.travel_dragged = false;
            self.reset_frame_motion();
        }
        bevy::log::debug!(target: "viewport::interaction", gesture = id, "rejected unqualified gesture");
    }

    /// Only the reliable extent may change dimensions once the paired DOM
    /// producer has established its revision. An unordered future revision is
    /// also rejected until its reliable geometry arrives.
    fn accept_motion_geometry(&mut self, motion: &PointerMotion) -> bool {
        if motion.sequence == 0 {
            return false;
        }
        match self.presentation_revision {
            Some((generation, revision)) => {
                generation == motion.stream_generation
                    && revision == motion.geometry_revision
                    && self.viewport_size.min_element() > 0.0
                    && self.viewport_size
                        == Vec2::new(motion.viewport_css_width, motion.viewport_css_height)
            }
            None => {
                motion.geometry_revision == 0 && self.accept_generation(motion.stream_generation)
            }
        }
    }

    fn apply_presentation_extent(
        &mut self,
        sequence: u64,
        generation: u64,
        revision: u64,
        size: Vec2,
    ) {
        let valid_size = size == Vec2::ZERO
            || (size.is_finite() && size.min_element() > 0.0 && size.max_element() <= 100_000.0);
        if generation == 0
            || revision == 0
            || revision > viewport_protocol::input::MAX_PRESENTATION_REVISION
            || !valid_size
            || (self.generation != 0 && self.generation != generation)
        {
            return;
        }
        if let Some((current_generation, current_revision)) = self.presentation_revision {
            if generation != current_generation || revision < current_revision {
                return;
            }
            if revision == current_revision {
                // Identical heartbeat: never mutate dimensions or gestures.
                // Reject conflicting dimensions before consuming sequence.
                if size == self.viewport_size {
                    self.accept_sequence(sequence);
                }
                return;
            }
        }
        if !self.accept_sequence(sequence) {
            return;
        }
        // A qualified extent may establish an unbound input generation only
        // after every validation and ordering check has succeeded.
        self.generation = generation;
        // Moving the content origin also changes coordinates. Retire the
        // gesture and invalidate queued edges and the reliable pointer snapshot
        // so neither an old pick nor an old drag can survive the input epoch.
        self.cancel_gesture();
        self.cancel_primary_input();
        self.pointer_position = None;
        self.presentation_revision = Some((generation, revision));
        self.viewport_size = size;
    }

    /// Drain exactly one classified normal gesture's ordered continuation.
    /// A later press, even in the same frame, remains inaccessible here.
    pub(crate) fn take_selection_edges(&mut self) -> (Vec<GestureEdge>, bool) {
        if self.primary_edges_overflowed {
            self.retire_ordered_input();
            return (Vec::new(), true);
        }
        let Some(id) = self.selection_owner else {
            return (Vec::new(), false);
        };
        let mut edges = Vec::new();
        while self.primary_edges.front().is_some_and(|edge| {
            edge.gesture_revision == id && !matches!(edge.phase, GesturePhase::Navigation(_))
        }) {
            let Some(edge) = self.primary_edges.pop_front() else {
                break;
            };
            let terminal = matches!(
                edge.phase,
                GesturePhase::Release | GesturePhase::Cancel | GesturePhase::Escape
            );
            edges.push(edge);
            if terminal {
                self.selection_owner = None;
                break;
            }
        }
        (edges, false)
    }

    pub(crate) fn ordered_edges_overflowed(&self) -> bool {
        self.primary_edges_overflowed
    }

    pub(crate) fn pop_ordered_edge(&mut self) -> Option<GestureEdge> {
        self.primary_edges.pop_front()
    }

    pub(crate) fn held_gesture_id(&self) -> Option<u64> {
        (self.buttons != PointerButtons::default()).then_some(self.physical_gesture_id)
    }

    pub(crate) fn tool_drag_admitted(&self, gesture_id: u64) -> bool {
        self.tool_owns_pointer
            && self.held_gesture_id() == Some(gesture_id)
            && self.gesture.owner() == GestureOwner::Selection
            && self.focused
            && self.buttons.primary
            && !self.buttons.secondary
            && !self.buttons.auxiliary
    }

    pub(crate) fn moved_beyond_threshold(&self, start: Vec2, end: Vec2) -> bool {
        (start - end).length_squared() * self.logical_pixels_per_input_unit.powi(2)
            > DRAG_THRESHOLD_LOGICAL_PIXELS.powi(2)
    }

    /// Escape is an ordered cancellation barrier, not capture loss. Keep
    /// earlier completed gestures and later independent gestures intact.
    pub(crate) fn cancel_gesture(&mut self) {
        let kind = if self.gesture.owner() == GestureOwner::Context {
            PickGestureKind::Context
        } else {
            PickGestureKind::Selection
        };
        self.record_pick_edge(
            GesturePhase::Escape,
            kind,
            self.pointer_position,
            self.modifiers,
            self.buttons,
        );
        self.gesture_revision = self.gesture_revision.wrapping_add(1);
        self.gesture.retire(self.buttons);
        self.travel_start = None;
        self.travel_dragged = false;
        self.reset_frame_motion();
    }

    /// A discontinuity (not an ordinary tool handoff) retires all unresolved
    /// input. Never synthesize a press from an unordered button snapshot.
    pub(crate) fn retire_unordered_buttons(&mut self, buttons: PointerButtons) {
        self.buttons = buttons;
        self.gesture.retire(buttons);
        self.gesture_revision = self.gesture_revision.wrapping_add(1);
        self.travel_start = None;
        self.travel_dragged = false;
        self.cancel_primary_input();
        self.reset_frame_motion();
    }

    /// Reports whether unresolved ordered input requires destructive retirement.
    ///
    /// A validated idle `reliable_pointer` snapshot waiting to qualify a future
    /// `ButtonState` press is intentionally excluded: retiring on bare hover
    /// motion while unfocused would spuriously advance `primary_epoch` and
    /// cancel active manipulation tools. All invalidation boundaries
    /// (`apply_presentation_extent`, `transfer_focus`, `release_input`,
    /// `clear_remote_state`, `cancel_primary_input`, invalid/obsolete
    /// `PointerMotion`, and `ButtonState` all-up rejection while not armed)
    /// still drop or reject stale snapshots.
    pub(crate) fn has_pending_ordered_input(&self) -> bool {
        let gesture_unretired = if self.buttons == PointerButtons::default() {
            self.gesture.owner() != GestureOwner::Idle
        } else {
            self.gesture.owner() != GestureOwner::Retired
        };
        gesture_unretired
            || self.travel_start.is_some()
            || self.travel_dragged
            || !self.hierarchy_steps.is_empty()
            || self.tool_context.is_some()
            || self.tool_context_release.is_some()
            || self.selection_owner.is_some()
            || self.tool_gesture_id.is_some()
            || self.camera_authorized
            || self.ordered_pointer_anchor.is_some()
            || !self.primary_edges.is_empty()
            || self.primary_edges_overflowed
            || self.pointer_delta != Vec2::ZERO
            || self.wheel_delta != Vec2::ZERO
    }

    /// Drops any retained pre-press position snapshot so unauthorized origins
    /// or host UI pointer capture cannot qualify a subsequent button press.
    pub(crate) fn clear_reliable_pointer(&mut self) {
        self.reliable_pointer = None;
    }

    pub(crate) fn retire_ordered_input(&mut self) {
        self.retire_unordered_buttons(self.buttons);
    }

    /// Native and reliable remote adapters enter through this same ordered
    /// boundary. A completed all-up edge never starts a second gesture.
    pub(crate) fn record_button_state(&mut self, buttons: PointerButtons) {
        self.record_button_state_at(buttons, self.pointer_position, self.modifiers);
    }

    fn record_button_state_at(
        &mut self,
        buttons: PointerButtons,
        position: Option<Vec2>,
        modifiers: InputModifiers,
    ) {
        if self.ordered_camera {
            self.record_ordered_position(position);
        }
        let before = self.gesture.owner();
        if self.gesture.update(buttons) {
            let kind = match before {
                GestureOwner::Selection => Some(PickGestureKind::Selection),
                GestureOwner::Context => Some(PickGestureKind::Context),
                _ => None,
            };
            if let Some(kind) = kind {
                self.record_pick_edge(GesturePhase::Cancel, kind, position, modifiers, buttons);
            }
            self.tool_context = None;
            self.tool_context_release = None;
            self.reset_frame_motion();
        }
        let after = self.gesture.owner();
        if before == GestureOwner::Idle && after != GestureOwner::Idle {
            self.gesture_revision = self.gesture_revision.wrapping_add(1);
            self.physical_gesture_id = self.gesture_revision;
            self.tool_gesture_id = None;
            self.travel_start = position;
            self.travel_dragged = false;
            if self.tool_owns_pointer && !self.surface_pick && after == GestureOwner::Context {
                self.tool_context_release = None;
                self.tool_context = Some(GestureEdge {
                    phase: GesturePhase::Press,
                    buttons,
                    kind: PickGestureKind::Context,
                    dragged: false,
                    gesture_revision: self.physical_gesture_id,
                    position,
                    modifiers,
                    viewport_size: self.viewport_size,
                    generation: self.generation,
                });
            }
        }
        if self.tool_owns_pointer && !self.surface_pick && (buttons.primary || buttons.auxiliary) {
            self.tool_context = None;
            self.tool_context_release = None;
        }
        self.observe_gesture_position(position);
        let pick_owner = |owner| matches!(owner, GestureOwner::Selection | GestureOwner::Context);
        if before == GestureOwner::Idle && pick_owner(after) {
            let kind = if after == GestureOwner::Context {
                PickGestureKind::Context
            } else {
                PickGestureKind::Selection
            };
            self.record_pick_edge(GesturePhase::Press, kind, position, modifiers, buttons);
        } else if after == GestureOwner::Idle && pick_owner(before) {
            let kind = if before == GestureOwner::Context {
                PickGestureKind::Context
            } else {
                PickGestureKind::Selection
            };
            if self.tool_owns_pointer && !self.surface_pick && before == GestureOwner::Context {
                if let Some(press) = self.tool_context.take() {
                    if !self.travel_dragged
                        && press
                            .position
                            .zip(position)
                            .is_some_and(|(start, end)| !self.moved_beyond_threshold(start, end))
                        && press.generation == self.generation
                        && press.viewport_size == self.viewport_size
                    {
                        self.tool_context_release = Some(GestureEdge {
                            phase: GesturePhase::Release,
                            buttons,
                            position,
                            ..press
                        });
                    }
                }
            }
            self.record_pick_edge(GesturePhase::Release, kind, position, modifiers, buttons);
        }
        if after == GestureOwner::Idle {
            self.tool_gesture_id = None;
            self.travel_start = None;
            self.travel_dragged = false;
        }
        self.buttons = buttons;
        self.ordered_pointer_anchor = position;
    }

    pub(crate) fn gesture_revision(&self) -> u64 {
        self.gesture_revision
    }

    pub(crate) fn observe_gesture_position(&mut self, position: Option<Vec2>) {
        if let Some((start, current)) = self.travel_start.zip(position) {
            self.travel_dragged |= self.moved_beyond_threshold(start, current);
        }
    }

    fn record_pick_edge(
        &mut self,
        phase: GesturePhase,
        kind: PickGestureKind,
        position: Option<Vec2>,
        modifiers: InputModifiers,
        buttons: PointerButtons,
    ) {
        if self.primary_edges_overflowed {
            return;
        }
        if self.primary_edges.len() >= PRIMARY_EDGE_CAPACITY {
            self.primary_edges.clear();
            self.primary_edges_overflowed = true;
            bevy::log::warn!(target: "viewport::input", "primary button edge queue overflow; cancelling gesture");
            return;
        }
        self.primary_edges.push_back(GestureEdge {
            phase,
            buttons,
            kind,
            dragged: self.travel_dragged,
            gesture_revision: self.physical_gesture_id,
            position,
            modifiers,
            viewport_size: self.viewport_size,
            generation: self.generation,
        });
    }

    pub(crate) fn primary_epoch(&self) -> u64 {
        self.primary_epoch
    }

    fn cancel_primary_input(&mut self) {
        self.hierarchy_steps.clear();
        self.tool_context = None;
        self.tool_context_release = None;
        self.selection_owner = None;
        self.tool_gesture_id = None;
        self.camera_authorized = false;
        self.ordered_pointer_anchor = None;
        self.primary_edges.clear();
        self.primary_edges_overflowed = false;
        self.primary_epoch = self.primary_epoch.wrapping_add(1);
        self.reliable_pointer = None;
    }

    /// Begins a new authoritative stream coordinate mapping. Any movement or
    /// button state from the previous target must not affect the first frame
    /// of the new generation, so it is cleared before the client receives
    /// `ConfigurationApplied` and starts sending the matching generation.
    pub(crate) fn presented_css_height(&self, external_surface: bool) -> Option<f32> {
        let height = if external_surface {
            let (generation, _) = self.presentation_revision?;
            if generation != self.generation || generation == 0 {
                return None;
            }
            self.viewport_size.y
        } else {
            self.viewport_size.y * self.logical_pixels_per_input_unit
        };
        (height.is_finite() && height > 0.0).then_some(height)
    }

    pub(crate) fn begin_stream_generation(&mut self, generation: u64) {
        if generation == 0 || self.generation == generation {
            return;
        }
        self.release_input();
        self.focus_admission = FocusAdmission::Armed;
        self.generation = generation;
        self.presentation_revision = None;
        self.pan_multiplier = 1.0;
        self.last_input_sequence = 0;
        self.last_reliable_motion_sequence = 0;
        self.last_motion_sequence = 0;
        self.remote_last_activity = None;
    }

    pub(crate) fn apply_remote_command(&mut self, command: InputCommand) {
        match command {
            InputCommand::PointerMotion(motion) => {
                if motion.sequence > self.last_reliable_motion_sequence
                    && self.accept_motion_geometry(&motion)
                {
                    self.last_reliable_motion_sequence = motion.sequence;
                    let extent = Vec2::new(motion.viewport_css_width, motion.viewport_css_height)
                        .max(Vec2::ONE);
                    let position = Vec2::new(motion.x_css_pixels, motion.y_css_pixels)
                        .clamp(Vec2::ZERO, extent);
                    self.reliable_pointer = Some(motion);
                    if self.focus_admission == FocusAdmission::Armed {
                        if self.viewport_size != extent {
                            self.ordered_pointer_anchor = None;
                        }
                        self.viewport_size = extent;
                        self.pan_multiplier = REMOTE_PAN_MULTIPLIER;
                        self.record_ordered_position(Some(position));
                        self.record_ordered_scroll(Vec2::new(motion.wheel_x, motion.wheel_y));
                        if (self.ordered_camera && self.buttons != PointerButtons::default())
                            || self.pointer_position.is_none()
                        {
                            self.pointer_position = Some(position);
                        }
                        self.focused = true;
                        self.note_remote_activity();
                    }
                    self.apply_pointer_motion(motion);
                } else {
                    // Never let an obsolete reliable position qualify the next
                    // button edge; the edge itself must still retire held input.
                    self.reliable_pointer = None;
                }
            }
            InputCommand::ButtonState(ButtonState {
                sequence,
                buttons,
                modifiers,
                stream_generation,
            }) => {
                if !self.accept_generation(stream_generation) || !self.accept_sequence(sequence) {
                    return;
                }
                // Only an explicit focus event or a fresh reliable press with
                // its edge-position snapshot can rearm cancelled input.
                if (self.focus_admission != FocusAdmission::Armed)
                    && (buttons == PointerButtons::default() || self.reliable_pointer.is_none())
                {
                    return;
                }
                let rearming = self.focus_admission != FocusAdmission::Armed;
                self.modifiers = modifiers;
                self.focus_admission = FocusAdmission::Armed;
                self.logical_pixels_per_input_unit = 1.0;
                self.focused = true;
                // Edge coordinates are independent of a newer unordered packet.
                let pointer = self.pointer_position;
                let snapshot = self.reliable_pointer.take();
                if self.presentation_revision.is_some() && snapshot.is_none() {
                    // A missing/stale position cannot start or complete a hit.
                    // Preserve the physical button level so final all-up can
                    // rearm the retired gesture without fabricating a tap.
                    self.buttons = buttons;
                    self.cancel_gesture();
                    self.pointer_position = None;
                    self.note_remote_activity();
                    return;
                }
                if let Some(snapshot) = snapshot {
                    if self.presentation_revision.is_none() {
                        // Separate legacy/in-process input contract. A paired
                        // DOM client never uses unstamped motion.
                        self.viewport_size =
                            Vec2::new(snapshot.viewport_css_width, snapshot.viewport_css_height)
                                .max(Vec2::ONE);
                    }
                    self.pointer_position = Some(
                        Vec2::new(snapshot.x_css_pixels, snapshot.y_css_pixels)
                            .clamp(Vec2::ZERO, self.viewport_size),
                    );
                } else {
                    self.pointer_position = None;
                }
                let edge_position = self.pointer_position;
                self.record_button_state(buttons);
                self.pointer_position = if rearming {
                    edge_position
                } else {
                    pointer.or(edge_position)
                };
                self.pan_multiplier = REMOTE_PAN_MULTIPLIER;
                self.note_remote_activity();
            }
            InputCommand::Keyboard(KeyboardInput {
                sequence,
                modifiers,
                stream_generation,
                code,
                pressed,
                repeat,
                ..
            }) => {
                if !self.accept_generation(stream_generation) || !self.accept_sequence(sequence) {
                    return;
                }
                if self.focus_admission != FocusAdmission::Armed {
                    return;
                }
                self.modifiers = modifiers;
                self.focused = true;
                if pressed && !repeat && code == "Escape" {
                    self.cancel_gesture();
                } else if pressed
                    && !repeat
                    && code == "Tab"
                    && !modifiers.control
                    && !modifiers.meta
                    && !modifiers.alt
                {
                    self.record_hierarchy_step(modifiers.shift);
                }
                self.note_remote_activity();
            }
            InputCommand::FocusChanged(FocusState { focused, sequence }) => {
                if !self.accept_sequence(sequence) {
                    return;
                }
                self.focused = focused;
                if focused {
                    self.focus_admission = FocusAdmission::Armed;
                    self.note_remote_activity();
                } else {
                    self.transfer_focus();
                }
            }
            InputCommand::ReleaseAll(release) => {
                if self.accept_sequence(release.sequence) {
                    self.release_input();
                }
            }
            InputCommand::SetModifiers(modifiers) => {
                self.modifiers = modifiers;
                self.note_remote_activity();
            }
            InputCommand::PresentationExtent {
                sequence,
                stream_generation,
                geometry_revision,
                width_css_pixels,
                height_css_pixels,
            } => {
                let size = Vec2::new(width_css_pixels, height_css_pixels);
                self.apply_presentation_extent(
                    sequence,
                    stream_generation,
                    geometry_revision,
                    size,
                );
            }
        }
    }

    pub(crate) fn apply_pointer_motion(&mut self, motion: PointerMotion) {
        if !self.accept_motion_geometry(&motion) {
            return;
        }
        if motion.sequence <= self.last_motion_sequence {
            return;
        }
        self.last_motion_sequence = motion.sequence;
        if self.focus_admission != FocusAdmission::Armed {
            return;
        }
        if self.ordered_camera && self.buttons != PointerButtons::default() {
            // The reliable stream owns the held gesture's position. A late
            // unordered packet can neither move the tool nor the camera.
            return;
        }
        self.pointer_delta = if self.ordered_camera {
            Vec2::ZERO
        } else {
            Vec2::new(motion.dx_css_pixels, motion.dy_css_pixels)
        };
        self.wheel_delta = if self.ordered_camera {
            Vec2::ZERO
        } else {
            Vec2::new(motion.wheel_x, motion.wheel_y)
        };
        self.pan_multiplier = REMOTE_PAN_MULTIPLIER;
        if self.presentation_revision.is_none() {
            self.viewport_size = Vec2::new(
                motion.viewport_css_width.max(1.0),
                motion.viewport_css_height.max(1.0),
            );
        }
        self.pointer_position = Some(
            Vec2::new(motion.x_css_pixels, motion.y_css_pixels)
                .clamp(Vec2::ZERO, self.viewport_size),
        );
        self.focused = true;
        self.note_remote_activity();
    }

    /// Capture loss is not a new stream. Keep the sequence and generation
    /// fences so late packets cannot rebind the viewport to an obsolete stream.
    pub(crate) fn transfer_focus(&mut self) {
        self.hierarchy_steps.clear();
        if self.buttons != PointerButtons::default() {
            self.release_input();
            return;
        }
        // A completed context request may transfer focus to its menu. Do not
        // revoke the authority stamp merely for leaving the viewport surface.
        self.reset_frame_motion();
        self.focused = false;
        if self.focus_admission != FocusAdmission::Cancelled {
            self.focus_admission = FocusAdmission::MenuTransfer;
        }
        self.reliable_pointer = None;
        self.pointer_position = None;
        self.modifiers = InputModifiers::default();
    }

    pub(crate) fn release_input(&mut self) {
        self.gesture_revision = self.gesture_revision.wrapping_add(1);
        self.focus_admission = FocusAdmission::Cancelled;
        self.reset_frame_motion();
        self.buttons = PointerButtons::default();
        self.gesture = GestureArbitration::default();
        self.travel_start = None;
        self.travel_dragged = false;
        self.cancel_primary_input();
        self.modifiers = InputModifiers::default();
        self.pointer_position = None;
        self.focused = false;
        self.pan_multiplier = 1.0;
        self.remote_last_activity = None;
    }

    /// Only actual transport/session replacement resets ordering fences.
    pub(crate) fn clear_remote_state(&mut self) {
        self.release_input();
        self.focus_admission = FocusAdmission::Armed;
        self.gesture_revision = self.gesture_revision.wrapping_add(1);
        self.generation = 0;
        self.presentation_revision = None;
        self.last_input_sequence = 0;
        self.last_motion_sequence = 0;
        self.last_reliable_motion_sequence = 0;
    }

    pub(crate) fn expire_remote_input(&mut self) {
        if self
            .remote_last_activity
            .is_some_and(|last| last.elapsed() >= REMOTE_INPUT_TIMEOUT)
        {
            // The watchdog retires held input but preserves sequence fences.
            // A completed click may still be traversing multiple GPU batches.
            if self.buttons != PointerButtons::default() {
                self.release_input();
            } else {
                self.modifiers = InputModifiers::default();
                self.remote_last_activity = None;
            }
        }
    }

    fn accept_sequence(&mut self, sequence: u64) -> bool {
        if sequence == 0 || sequence <= self.last_input_sequence {
            return false;
        }
        self.last_input_sequence = sequence;
        true
    }

    fn accept_generation(&mut self, generation: u64) -> bool {
        if self.generation == 0 {
            self.generation = generation;
            return true;
        }
        self.generation == generation
    }

    fn note_remote_activity(&mut self) {
        self.remote_last_activity = Some(Instant::now());
    }
}

/// Clears only per-frame deltas; button/focus state persists until an
/// authoritative reliable release/focus message or the inactivity timeout.
pub(crate) fn reset_navigation_frame(mut input: ResMut<ViewportNavigationInput>) {
    input.reset_frame_motion();
}

/// Keeps the local native window behavior on the same camera input resource.
/// In headless mode the query is empty and the remote adapter is the only
/// producer.
pub(crate) fn apply_local_navigation_input(
    window: Query<(Entity, &Window), (With<PrimaryWindow>, Without<HeadlessInputWindow>)>,
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    window_events: Option<Res<Messages<WindowEvent>>>,
    mut window_event_cursor: Local<MessageCursor<WindowEvent>>,
    mut ordered_native: Local<NativeOrderedInput>,
    keys: Res<ButtonInput<KeyCode>>,
    scroll: Res<AccumulatedMouseScroll>,
    mut pan_anchor: Local<Option<Vec2>>,
    mut orbit_anchor: Local<Option<Vec2>>,
    mut input: ResMut<ViewportNavigationInput>,
    gate: ViewerInteractionGate,
    capture: Option<Res<HostUiInputCapture>>,
) {
    let Ok((window_entity, window)) = window.single() else {
        if let Some(events) = window_events.as_deref() {
            window_event_cursor.clear(events);
        }
        if ordered_native.window.is_some() {
            *ordered_native = NativeOrderedInput::default();
            *pan_anchor = None;
            *orbit_anchor = None;
            input.clear_remote_state();
        }
        return;
    };
    if ordered_native.window != Some(window_entity) {
        // On first binding, a focus event in the unread batch gives the
        // entrance state. Later batches start from our prior observation.
        let focused = window_events
            .as_deref()
            .and_then(|events| {
                window_event_cursor
                    .clone()
                    .read(events)
                    .find_map(|event| match event {
                        WindowEvent::WindowFocused(change) if change.window == window_entity => {
                            Some(!change.focused)
                        }
                        _ => None,
                    })
            })
            .unwrap_or(window.focused);
        *ordered_native = NativeOrderedInput {
            window: Some(window_entity),
            focused,
            ..Default::default()
        };
        *pan_anchor = None;
        *orbit_anchor = None;
        input.clear_remote_state();
    }

    input.pan_multiplier = 1.0;
    input.viewport_size = Vec2::new(
        window.resolution.width().max(1.0),
        window.resolution.height().max(1.0),
    );
    input.pointer_position = window.cursor_position();
    let sampled_buttons = PointerButtons {
        primary: mouse_buttons.pressed(MouseButton::Left),
        secondary: mouse_buttons.pressed(MouseButton::Right),
        auxiliary: mouse_buttons.pressed(MouseButton::Middle),
    };
    input.modifiers = InputModifiers {
        shift: keys.any_pressed([KeyCode::ShiftLeft, KeyCode::ShiftRight]),
        control: keys.any_pressed([KeyCode::ControlLeft, KeyCode::ControlRight]),
        alt: keys.any_pressed([KeyCode::AltLeft, KeyCode::AltRight]),
        meta: keys.any_pressed([KeyCode::SuperLeft, KeyCode::SuperRight]),
    };
    // The combined WindowEvent stream preserves OS order across CursorMoved,
    // KeyboardInput and MouseButtonInput. Never sample the end-of-frame cursor
    // for more than one edge, even if press/release happened in one Update.
    let locked = gate.locked()
        || capture
            .as_ref()
            .is_some_and(|capture| capture.wants_pointer);
    if let Some(events) = window_events.as_deref() {
        input.enable_ordered_camera();
        for event in window_event_cursor.read(events) {
            if !locked
                && !capture
                    .as_ref()
                    .is_some_and(|capture| capture.wants_keyboard)
                && matches!(event, WindowEvent::KeyboardInput(key)
                    if key.window == window_entity && key.key_code == KeyCode::Escape
                        && key.state.is_pressed() && !key.repeat)
            {
                input.cancel_gesture();
            }
            if !locked
                && !capture
                    .as_ref()
                    .is_some_and(|capture| capture.wants_keyboard)
                && matches!(event, WindowEvent::KeyboardInput(key)
                    if key.window == window_entity && key.key_code == KeyCode::Tab
                        && key.state.is_pressed() && !key.repeat)
                && !input.modifiers.control
                && !input.modifiers.meta
                && !input.modifiers.alt
            {
                let reverse = input.modifiers.shift;
                input.record_hierarchy_step(reverse);
            }
            let viewport_size = input.viewport_size;
            ordered_native.apply_event(event, window_entity, viewport_size, !locked, &mut input);
        }
    } else {
        // A level-only sample can drive navigation, never a selection edge.
        ordered_native.modifier_keys.clear();
        input.cancel_primary_input();
        input.gesture.update(sampled_buttons);
        input.buttons = sampled_buttons;
    }
    if ordered_native.focused != window.focused {
        ordered_native.focused = window.focused;
        ordered_native.modifier_keys.clear();
        ordered_native.reset_pointer(&mut input);
    }
    if locked {
        ordered_native.cursor = None;
        *pan_anchor = None;
        *orbit_anchor = None;
        input.clear_remote_state();
        return;
    }
    input.focused = window.focused;
    if window_events.is_some() {
        *pan_anchor = None;
        *orbit_anchor = None;
        return;
    }
    let navigation = input.navigation_motion();
    let pan_drag = navigation == NavigationMotion::Pan;
    let orbit_drag = navigation == NavigationMotion::Orbit;
    let cursor = window.cursor_position();

    if !pan_drag {
        *pan_anchor = None;
    }
    if !orbit_drag {
        *orbit_anchor = None;
    }

    if let Some(cursor) = cursor {
        if pan_drag {
            input.pointer_delta = pan_anchor
                .as_ref()
                .map_or(Vec2::ZERO, |previous| cursor - *previous);
            *pan_anchor = Some(cursor);
        } else if orbit_drag {
            input.pointer_delta = orbit_anchor
                .as_ref()
                .map_or(Vec2::ZERO, |previous| cursor - *previous);
            *orbit_anchor = Some(cursor);
        }
    }

    input.wheel_delta.y = match scroll.unit {
        MouseScrollUnit::Line => scroll.delta.y,
        MouseScrollUnit::Pixel => scroll.delta.y / 32.0,
    };
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/navigation_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/presentation_geometry_tests.rs"]
mod presentation_geometry_tests;
