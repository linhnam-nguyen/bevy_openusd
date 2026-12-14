//! Application command/input/event bridge shared by all viewport transports.

use bevy::prelude::*;
use std::path::Path;
use viewport_protocol::{InputCommand, ViewportEvent, ViewportEventEnvelope};

use super::{RenderServerInterface, ViewportBridgeSet, ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::navigation::camera::ArcballCameraSet;
use crate::viewport::navigation::input::{
    ViewerInteractionGate, ViewportNavigationInput, sync_headless_gizmo_input,
};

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
            drain_remote_commands
                .after(apply_remote_navigation_input)
                .before(ViewportBridgeSet::ApplyCommands),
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
    native_controller: Option<
        Res<crate::viewport::navigation::interaction::NativeInteractionController>,
    >,
    mut input: ResMut<ViewportNavigationInput>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
    gate: ViewerInteractionGate,
    mut was_locked: Local<bool>,
) {
    let Some(interface) = interface else {
        return;
    };
    let bus = interface.shared();
    // Keep owner replacement and its queue reset outside this drain. Later
    // renderer schedules get the latched origin, never a fresh lookup.
    let Ok(_permit) = bus.controller_execution() else {
        input.clear_remote_state();
        return;
    };
    let session = if native.is_some() {
        let Some(session) = native_controller
            .as_deref()
            .and_then(|owner| owner.0.input_controller())
        else {
            let _ = bus.try_clear_remote_input();
            input.clear_remote_state();
            return;
        };
        Some(session)
    } else {
        let Ok(session) = bus.handoff_controller() else {
            input.clear_remote_state();
            return;
        };
        // The live WebRTC callbacks can only enqueue for the current bus
        // controller. A controller-less drain is from trusted local input.
        session
    };
    input.bind_command_origin(session.map_or(
        crate::api::CommandOrigin::TrustedLocal,
        crate::api::CommandOrigin::Controller,
    ));
    let locked = gate.locked();
    if locked || *was_locked {
        *was_locked = locked;
        // Stage activation is not a new authenticated input session.
        if bus.try_release_remote_input().is_err() {
            bevy::log::warn!("Viewport input release failed during stage transition");
        }
        input.release_input();
        return;
    }
    input.enable_ordered_camera();
    if interface.take_input_reset() {
        input.clear_remote_state();
    } else if interface.take_input_release() {
        input.release_input();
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
    if native.is_none()
        && let Some(motion) = interface.take_latest_pointer_motion()
    {
        if let Some(ref mut c) = counters {
            c.remote_inputs_applied += 1;
        }
        input.apply_pointer_motion(motion);
    }
    input.expire_remote_input();
}

fn native_input_frame_boundary(command: &InputCommand) -> bool {
    match command {
        InputCommand::PointerMotion(motion) => {
            motion.dx_css_pixels != 0.0
                || motion.dy_css_pixels != 0.0
                || motion.wheel_x != 0.0
                || motion.wheel_y != 0.0
        }
        _ => true,
    }
}

pub(crate) fn drain_remote_commands(
    interface: Res<RenderServerInterface>,
    mut inbox: ResMut<ViewportCommandInbox>,
    mut counters: Option<ResMut<crate::diagnostics::performance::RendererCounters>>,
) {
    use viewport_streaming::application::ViewportCommandIngress;
    while let Some(ingress) = interface.pop_viewport_command_ingress() {
        if let Some(ref mut c) = counters {
            c.remote_commands_drained += 1;
            if c.first_remote_command_received_frame.is_none() {
                c.first_remote_command_received_frame = Some(c.frame_count);
            }
        }
        let admitted = match ingress {
            ViewportCommandIngress::TrustedLocal(envelope) => inbox.push_trusted_local(envelope),
            ViewportCommandIngress::Authenticated(envelope) => inbox.push_authenticated(envelope),
        };
        if let Err(envelope) = admitted {
            bevy::log::warn!(
                request_id = %envelope.request_id,
                "Viewport command ingress identity is missing or inconsistent"
            );
        }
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
