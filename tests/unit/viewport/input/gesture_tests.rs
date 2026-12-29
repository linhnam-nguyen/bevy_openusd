use super::super::navigation::ViewportNavigationInput;
use super::{GestureArbitration, GestureOwner, NavigationMotion};
use viewport_protocol::PointerButtons;

fn buttons(primary: bool, secondary: bool, auxiliary: bool) -> PointerButtons {
    PointerButtons {
        primary,
        secondary,
        auxiliary,
    }
}

#[test]
fn either_chord_order_consumes_sequence_until_all_buttons_are_up() {
    for first in [buttons(true, false, false), buttons(false, true, false)] {
        for remainder in [buttons(true, false, false), buttons(false, true, false)] {
            let mut input = ViewportNavigationInput::default();
            input.record_button_state(first);
            let epoch = input.primary_epoch();
            input.record_button_state(buttons(true, true, false));
            assert_eq!(input.navigation_motion(), NavigationMotion::Orbit);
            assert_eq!(input.primary_epoch(), epoch);
            input.record_button_state(remainder);
            assert_eq!(input.gesture_owner(), GestureOwner::Navigation);
            assert_eq!(input.navigation_motion(), NavigationMotion::None);
            input.record_button_state(PointerButtons::default());
            assert_eq!(input.take_primary_edges().0.len(), 2);
            input.record_button_state(buttons(true, false, false));
            input.record_button_state(PointerButtons::default());
            let (edges, overflow) = input.take_primary_edges();
            assert!(!overflow);
            assert_eq!(
                edges.iter().map(|edge| edge.phase).collect::<Vec<_>>(),
                [
                    super::super::navigation::GesturePhase::Press,
                    super::super::navigation::GesturePhase::Release
                ]
            );
        }
    }
}

#[test]
fn middle_pan_preempts_pending_selection() {
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(buttons(true, false, true));
    assert_eq!(input.navigation_motion(), NavigationMotion::Pan);
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    assert_eq!(input.take_primary_edges().0.len(), 2);
}

#[test]
fn cancellation_retires_held_gesture_and_rearms_after_release() {
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    input.cancel_gesture();
    assert_eq!(input.gesture_owner(), GestureOwner::Retired);
    input.record_button_state(buttons(true, true, false));
    assert_eq!(input.navigation_motion(), NavigationMotion::None);
    input.record_button_state(PointerButtons::default());
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert_eq!(
        edges[1].phase,
        super::super::navigation::GesturePhase::Escape
    );
    assert_eq!(edges[0].gesture_revision, edges[1].gesture_revision);
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    assert_eq!(input.take_primary_edges().0.len(), 2);
}

#[test]
fn shift_does_not_change_navigation_ownership() {
    let mut input = ViewportNavigationInput::default();
    input.modifiers.shift = true;
    input.record_button_state(buttons(true, false, false));
    assert_eq!(input.gesture_owner(), GestureOwner::Selection);
    assert_eq!(input.navigation_motion(), NavigationMotion::None);
}

#[test]
fn button_swap_without_all_up_does_not_create_new_selection() {
    let mut arbitration = GestureArbitration::default();
    arbitration.update(buttons(false, true, false));
    assert!(arbitration.update(buttons(true, false, false)));
    assert_eq!(arbitration.owner(), GestureOwner::Retired);
    arbitration.update(PointerButtons::default());
    assert_eq!(arbitration.owner(), GestureOwner::Idle);
}

#[test]
fn chord_cancels_only_its_own_gesture() {
    use super::super::navigation::GesturePhase;
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(buttons(true, true, false));
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 4);
    assert_eq!(edges[1].phase, GesturePhase::Release);
    assert_eq!(edges[3].phase, GesturePhase::Cancel);
    assert_eq!(edges[0].gesture_revision, edges[1].gesture_revision);
    assert_eq!(edges[2].gesture_revision, edges[3].gesture_revision);
    assert_ne!(edges[1].gesture_revision, edges[3].gesture_revision);
}

#[test]
fn focus_transfer_and_capture_loss_have_distinct_revision_semantics() {
    let mut input = ViewportNavigationInput::default();
    let revision = input.gesture_revision();
    input.transfer_focus();
    assert_eq!(input.gesture_revision(), revision);
    input.release_input();
    assert_ne!(input.gesture_revision(), revision);
}

#[test]
fn tool_owned_pointer_never_emits_normal_selection_or_navigation() {
    let mut input = ViewportNavigationInput::default();
    input.set_tool_ownership(true);
    input.record_button_state(buttons(true, false, false));
    let id = input.held_gesture_id().unwrap();
    assert!(input.tool_drag_admitted(id));
    input.record_button_state(buttons(true, true, false));
    assert!(!input.tool_drag_admitted(id));
    assert_eq!(input.navigation_motion(), NavigationMotion::None);
    input.record_button_state(buttons(true, false, false));
    assert!(!input.tool_drag_admitted(id));
    input.record_button_state(PointerButtons::default());
    assert!(!input.pick_admitted());
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert_eq!(
        edges[1].phase,
        super::super::navigation::GesturePhase::Cancel
    );
    input.set_tool_ownership(false);
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    assert_eq!(input.take_primary_edges().0.len(), 2);
}

#[test]
fn logical_threshold_is_independent_of_mara_pixel_density() {
    let mut input = ViewportNavigationInput::default();
    input.logical_pixels_per_input_unit = 0.5;
    assert!(!input.moved_beyond_threshold(
        bevy::prelude::Vec2::ZERO,
        bevy::prelude::Vec2::new(8.0, 0.0)
    ));
    assert!(input.moved_beyond_threshold(
        bevy::prelude::Vec2::ZERO,
        bevy::prelude::Vec2::new(9.0, 0.0)
    ));
}

#[test]
fn original_press_remains_eligible_until_its_ordered_cancellation() {
    use bevy::prelude::Vec2;
    let mut input = ViewportNavigationInput::default();
    input.pointer_position = Some(Vec2::new(100.0, 100.0));
    input.record_button_state(buttons(true, false, false));
    input.pointer_position = Some(Vec2::new(110.0, 120.0));
    let press = input.fresh_section_presses().next().unwrap();
    assert_eq!(press.position, Some(Vec2::new(100.0, 100.0)));
    input.take_primary_edges();
    assert!(input.fresh_section_presses().next().is_none());
    input.record_button_state(PointerButtons::default());
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(buttons(true, true, false));
    assert!(input.fresh_section_presses().next().is_none());
    input.prune_unowned_prefix();
    let press = input
        .fresh_section_presses()
        .next()
        .expect("the new press follows the retired gesture's orphan release");
    assert!(input.adopt_tool_gesture(press.gesture_revision));
    let cancel = input.pop_ordered_edge().unwrap();
    assert_eq!(cancel.phase, super::super::navigation::GesturePhase::Cancel);
    assert_eq!(cancel.gesture_revision, press.gesture_revision);
}

#[test]
fn tool_press_and_release_keep_exact_positions_in_one_batch() {
    use super::super::navigation::GesturePhase;
    use bevy::prelude::Vec2;
    let mut input = ViewportNavigationInput::default();
    input.set_tool_ownership(true);
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(buttons(true, false, false));
    input.pointer_position = Some(Vec2::new(70.0, 80.0));
    input.record_button_state(PointerButtons::default());
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[0].phase, GesturePhase::Press);
    assert_eq!(edges[1].phase, GesturePhase::Release);
    assert_eq!(edges[0].gesture_revision, edges[1].gesture_revision);
    assert_eq!(edges[1].position, Some(Vec2::new(70.0, 80.0)));
    assert!(input.take_primary_edges().0.is_empty());
}

#[test]
fn cancelled_remote_motion_cannot_rearm_without_reliable_admission() {
    use bevy::prelude::Vec2;
    use viewport_protocol::{ButtonState, FocusState, InputCommand, PointerMotion};
    let mut input = ViewportNavigationInput::default();
    input.begin_stream_generation(3);
    let motion = |sequence| PointerMotion {
        sequence,
        geometry_revision: 0,
        stream_generation: 3,
        x_css_pixels: 12.0,
        y_css_pixels: 20.0,
        dx_css_pixels: 1.0,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 1.0,
        viewport_css_width: 800.0,
        viewport_css_height: 600.0,
    };
    input.apply_pointer_motion(motion(1));
    assert!(input.focused);
    input.release_input();
    input.apply_pointer_motion(motion(2));
    assert!(!input.focused);
    assert_eq!(input.wheel_delta, Vec2::ZERO);
    input.apply_remote_command(InputCommand::ButtonState(ButtonState {
        sequence: 1,
        stream_generation: 3,
        buttons: PointerButtons::default(),
        modifiers: Default::default(),
    }));
    assert!(!input.focused);
    input.apply_remote_command(InputCommand::FocusChanged(FocusState {
        sequence: 2,
        focused: true,
    }));
    assert!(input.focused);
    input.release_input();
    input.apply_remote_command(InputCommand::PointerMotion(motion(3)));
    assert!(!input.focused);
    input.apply_remote_command(InputCommand::ButtonState(ButtonState {
        sequence: 3,
        stream_generation: 3,
        buttons: buttons(true, false, false),
        modifiers: Default::default(),
    }));
    assert!(input.focused);
    assert_eq!(input.pointer_position, Some(Vec2::new(12.0, 20.0)));
}

#[test]
fn escape_is_an_ordered_barrier_not_a_queue_reset() {
    use super::super::navigation::GesturePhase;
    let mut input = ViewportNavigationInput::default();
    let epoch = input.primary_epoch();
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    input.cancel_gesture();
    input.record_button_state(buttons(false, true, false));
    input.record_button_state(PointerButtons::default());
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(input.primary_epoch(), epoch);
    assert_eq!(
        edges.iter().map(|edge| edge.phase).collect::<Vec<_>>(),
        [
            GesturePhase::Press,
            GesturePhase::Release,
            GesturePhase::Escape,
            GesturePhase::Press,
            GesturePhase::Release,
        ]
    );
    assert_eq!(edges[0].gesture_revision, edges[1].gesture_revision);
    assert_eq!(edges[1].buttons, PointerButtons::default());
    assert_eq!(edges[3].gesture_revision, edges[4].gesture_revision);
    assert_ne!(edges[0].gesture_revision, edges[3].gesture_revision);
}

#[test]
fn cancelled_prefix_can_rearm_without_discarding_a_later_press() {
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    input.cancel_gesture();
    input.record_button_state(PointerButtons::default());
    input.record_button_state(buttons(true, false, false));
    let next = input.held_gesture_id().unwrap();
    assert!(input.classify_normal_head());
    assert_eq!(input.take_selection_edges().0.len(), 2);
    input.prune_unowned_prefix();
    assert_eq!(
        input
            .fresh_section_presses()
            .next()
            .unwrap()
            .gesture_revision,
        next
    );
}

#[test]
fn earlier_context_press_prevents_later_gizmo_admission() {
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(false, true, false));
    input.record_button_state(PointerButtons::default());
    input.record_button_state(buttons(true, false, false));
    assert!(input.fresh_section_presses().next().is_none());
    assert_eq!(input.take_primary_edges().0.len(), 3);
}

#[test]
fn destructive_retirement_drops_unresolved_edges_and_rearms_only_after_all_up() {
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    let epoch = input.primary_epoch();
    input.retire_ordered_input();
    assert_ne!(input.primary_epoch(), epoch);
    input.record_button_state(PointerButtons::default());
    assert!(input.take_primary_edges().0.is_empty());
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    assert_eq!(input.take_primary_edges().0.len(), 2);
}

#[test]
fn ordinary_consumer_cannot_drain_a_later_unclassified_press() {
    use bevy::prelude::Vec2;
    let mut input = ViewportNavigationInput::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    input.pointer_position = Some(Vec2::new(50.0, 60.0));
    input.record_button_state(buttons(true, false, false));
    input.record_button_state(PointerButtons::default());
    assert!(input.take_selection_edges().0.is_empty());
    assert!(input.classify_normal_head());
    let (edges, overflow) = input.take_selection_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert!(input.take_selection_edges().0.is_empty());
    let deferred = input.fresh_section_presses().next().unwrap();
    assert_ne!(deferred.gesture_revision, edges[0].gesture_revision);
    assert_eq!(deferred.position, Some(Vec2::new(50.0, 60.0)));
    input.reject_unclassified_gesture(deferred.gesture_revision);
    assert!(input.take_selection_edges().0.is_empty());
    assert!(input.fresh_section_presses().next().is_none());
}

#[test]
fn classified_held_gesture_receives_only_its_own_continuation() {
    use super::super::navigation::GesturePhase;
    let mut input = ViewportNavigationInput::default();
    input.record_button_state(buttons(true, false, false));
    assert!(input.classify_normal_head());
    let press = input.take_selection_edges().0[0];
    assert!(input.has_selection_owner());
    input.record_button_state(PointerButtons::default());
    input.record_button_state(buttons(true, false, false));
    let edges = input.take_selection_edges().0;
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].phase, GesturePhase::Release);
    assert_eq!(edges[0].gesture_revision, press.gesture_revision);
    assert!(!input.has_selection_owner());
    assert!(input.take_selection_edges().0.is_empty());
    let next = input.fresh_section_presses().next().unwrap();
    input.reject_unclassified_gesture(next.gesture_revision);
    input.record_button_state(PointerButtons::default());
    assert!(input.take_selection_edges().0.is_empty());
    input.record_button_state(buttons(true, false, false));
    assert!(input.classify_normal_head());
    assert_eq!(input.take_selection_edges().0.len(), 1);
}

#[test]
fn ordered_navigation_requires_dispatch_and_retires_on_stream_replacement() {
    use bevy::prelude::Vec2;
    let mut input = ViewportNavigationInput::default();
    input.enable_ordered_camera();
    input.pointer_position = Some(Vec2::new(20.0, 30.0));
    input.record_button_state(buttons(false, false, true));
    input.record_ordered_position(Some(Vec2::new(24.0, 35.0)));
    input.pointer_position = Some(Vec2::new(24.0, 35.0));
    input.record_button_state(PointerButtons::default());
    assert_eq!(input.take_camera_sample().delta, Vec2::ZERO);
    assert!(input.authorize_navigation_head(true));
    input.begin_stream_generation(17);
    assert_eq!(input.take_camera_sample().delta, Vec2::ZERO);
    assert!(!input.authorize_navigation_head(true));
    assert!(input.take_selection_edges().0.is_empty());
}

#[test]
fn bare_reliable_pointer_is_not_pending_ordered_input_and_clear_blocks_rearm() {
    use bevy::prelude::Vec2;
    use viewport_protocol::{ButtonState, InputCommand, InputModifiers, PointerMotion};

    let mut input = ViewportNavigationInput::default();
    input.begin_stream_generation(5);
    input.release_input();
    assert!(!input.has_pending_ordered_input());

    let motion = |sequence| PointerMotion {
        sequence,
        geometry_revision: 0,
        stream_generation: 5,
        x_css_pixels: 42.0,
        y_css_pixels: 84.0,
        dx_css_pixels: 3.0,
        dy_css_pixels: -2.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 800.0,
        viewport_css_height: 600.0,
    };

    input.apply_remote_command(InputCommand::PointerMotion(motion(1)));
    assert!(!input.focused);
    assert!(!input.can_resolve_pick());
    assert!(
        !input.has_pending_ordered_input(),
        "validated idle reliable_pointer snapshot must not count as pending ordered input"
    );

    // Genuine ordered input (non-zero delta, queued button edge) still reports pending work.
    input.pointer_delta = Vec2::new(1.0, 0.0);
    assert!(input.has_pending_ordered_input());
    input.reset_frame_motion();
    assert!(!input.has_pending_ordered_input());

    input.record_button_state(buttons(true, false, false));
    assert!(input.has_pending_ordered_input());

    // Clearing reliable_pointer prevents a subsequent bare ButtonState(primary=true) from rearming.
    input.release_input();
    input.apply_remote_command(InputCommand::PointerMotion(motion(2)));
    assert!(!input.has_pending_ordered_input());
    input.clear_reliable_pointer();
    input.apply_remote_command(InputCommand::ButtonState(ButtonState {
        sequence: 1,
        stream_generation: 5,
        buttons: buttons(true, false, false),
        modifiers: InputModifiers::default(),
    }));
    assert!(
        !input.focused && !input.can_resolve_pick(),
        "cleared reliable_pointer must not allow bare ButtonState(primary=true) to rearm"
    );

    // A fresh reliable PointerMotion followed by ButtonState(primary=true) still rearms cleanly.
    input.apply_remote_command(InputCommand::PointerMotion(motion(3)));
    input.apply_remote_command(InputCommand::ButtonState(ButtonState {
        sequence: 2,
        stream_generation: 5,
        buttons: buttons(true, false, false),
        modifiers: InputModifiers::default(),
    }));
    assert!(input.focused);
    assert!(input.can_resolve_pick());
    assert!(input.has_pending_ordered_input());
}
