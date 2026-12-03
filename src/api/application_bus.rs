//! Application command/input/event bridge shared by all viewport transports.

use std::path::Path;
use bevy::prelude::*;
use viewport_protocol::{InputCommand, ViewportEvent, ViewportEventEnvelope};

use super::{RenderServerInterface, ViewportBridgeSet, ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::navigation::camera::ArcballCameraSet;
use crate::viewport::navigation::input::{ViewerInteractionGate, ViewportNavigationInput, sync_headless_gizmo_input};

/// Shared ECS bridge used by both the Remote and in-process Native host.
pub(crate) fn install_application_bus(app: &mut App) {
    app.init_resource::<RenderServerInterface>()
        .add_systems(
            Update,
            apply_remote_navigation_input
                .after(ArcballCameraSet::PrepareInput)
                .before(ArcballCameraSet::ApplyInput),
        )
        .add_systems(
            Update,
            sync_headless_gizmo_input.after(apply_remote_navigation_input),
        )
        .add_systems(
            Update,
            drain_remote_commands.before(ViewportBridgeSet::ApplyCommands),
        )
        .add_systems(
            Update,
            publish_authoritative_events.after(ViewportBridgeSet::ReduceEvents),
        );
}

/// Applies validated input received through the application boundary. The adapter
/// never mutates Bevy state directly; it only feeds the neutral
/// [`ViewportNavigationInput`] resource owned by `viewport::navigation`.
pub(crate) fn apply_remote_navigation_input(
    interface: Option<Res<RenderServerInterface>>,
    native: Option<Res<crate::app::hosts::native::NativePresentation>>,
    mut input: ResMut<ViewportNavigationInput>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
    gate: ViewerInteractionGate,
    mut was_locked: Local<bool>,
) {
    let Some(interface) = interface else {
        return;
    };
    let locked = gate.locked();
    if locked || *was_locked {
        *was_locked = locked;
        interface.shared().clear_remote_input();
        input.clear_remote_state();
        return;
    }
    if interface.take_input_reset() {
        input.clear_remote_state();
    }
    if native.is_some() {
        while let Some((command, consumed)) = interface.pop_coalesced_native_input() {
            // The navigation resource stores the latest delta and button state
            // for the camera's later ApplyInput system. Adjacent compatible
            // nonzero motions are coalesced into one frame segment, while
            // never draining a motion and its subsequent button release into
            // the same frame. A zero-delta edge-position snapshot may precede
            // its edge in one frame.
            let boundary = native_input_frame_boundary(&command);
            if let Some(ref mut c) = counters {
                c.remote_inputs_applied += consumed as u64;
            }
            input.apply_remote_command(command);
            if boundary {
                break;
            }
        }
    } else {
        while let Some(command) = interface.pop_input() {
            if let Some(ref mut c) = counters {
                c.remote_inputs_applied += 1;
            }
            input.apply_remote_command(command);
        }
    }
    if native.is_none() && let Some(motion) = interface.take_latest_pointer_motion() {
        if let Some(ref mut c) = counters {
            c.remote_inputs_applied += 1;
        }
        input.apply_pointer_motion(motion);
    }
    input.expire_remote_input();
}

fn native_input_frame_boundary(command: &InputCommand) -> bool {
    match command {
        InputCommand::PointerMotion(motion) => motion.dx_css_pixels != 0.0
            || motion.dy_css_pixels != 0.0 || motion.wheel_x != 0.0 || motion.wheel_y != 0.0,
        _ => true,
    }
}

pub(crate) fn drain_remote_commands(
    interface: Res<RenderServerInterface>,
    mut inbox: ResMut<ViewportCommandInbox>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
) {
    while let Some(command) = interface.pop_viewport_command() {
        if let Some(ref mut c) = counters {
            c.remote_commands_drained += 1;
            if c.first_remote_command_received_frame.is_none() {
                c.first_remote_command_received_frame = Some(c.frame_count);
            }
        }
        inbox.push(command);
    }
}

pub(crate) fn publish_authoritative_events(
    interface: Res<RenderServerInterface>,
    mut outbox: ResMut<ViewportEventOutbox>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
) {
    while let Some(event) = outbox.pop() {
        let event = sanitize_event(event);
        if let Err(error) = interface.publish_viewport_event(event.clone()) {
            bevy::log::warn!(
                "[viewport-application] authoritative event queue rejected an event: {error:?}"
            );
            outbox.push_front(event);
            break;
        } else if let Some(ref mut c) = counters {
            c.authoritative_events_published += 1;
            if c.first_authoritative_event_published_frame.is_none() {
                c.first_authoritative_event_published_frame = Some(c.frame_count);
            }
        }
    }
}

fn sanitize_event(mut event: ViewportEventEnvelope) -> ViewportEventEnvelope {
    if let ViewportEvent::Snapshot { state } = &mut event.event {
        state.stage.display_name = Path::new(&state.stage.display_name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("remote-stage")
            .to_owned();
    }
    event
}
