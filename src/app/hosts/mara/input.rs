//! Mara native input forwarding and keyboard shortcuts.
//!
//! Forwards egui pointer/wheel/modifier events inside the Mara viewport rect
//! into the shared `ViewportNavigationInput` resource and updates
//! `HostUiInputCapture` so Bevy camera/keyboard handlers yield whenever Mara UI
//! widgets hold focus or pointer capture.

use bevy::prelude::*;
use mara::host::MaraHostCtx;
use viewport_protocol::{InputModifiers, OverlayKind, PointerButtons, ViewportCommand};

use super::{MaraHostUiState, panels};
use crate::api::{ViewportCommandInbox, ViewportReadModelState};
use crate::viewport::navigation::input::{
    HostUiInputCapture, ViewportNavigationInput, viewer_interaction_locked,
};

/// Synchronizes `HostUiInputCapture` and forwards viewport pointer/scroll/button
/// input from Mara's `egui::Context` into `ViewportNavigationInput`.
pub(super) fn sync_viewport_input(
    egui_ctx: &egui::Context,
    viewport_rect: egui::Rect,
    viewport_layer: Option<egui::LayerId>,
    world: Option<&mut World>,
    ui_state: &mut MaraHostUiState,
) {
    let Some(world) = world else {
        return;
    };
    if viewer_interaction_locked(world) {
        ui_state.viewport_drag_active = false;
        ui_state.last_viewport_drag_pos = None;
        world
            .resource_mut::<ViewportNavigationInput>()
            .clear_remote_state();
        if let Some(mut capture) = world.get_resource_mut::<HostUiInputCapture>() {
            capture.wants_pointer = true;
            capture.wants_keyboard = true;
        }
        return;
    }

    let (pointer_pos, primary, secondary, middle, modifiers, focused) = egui_ctx.input(|i| {
        let pos = i.pointer.interact_pos().or_else(|| i.pointer.hover_pos());
        (
            pos,
            i.pointer.primary_down(),
            i.pointer.secondary_down(),
            i.pointer.middle_down(),
            InputModifiers {
                shift: i.modifiers.shift,
                control: i.modifiers.ctrl,
                alt: i.modifiers.alt,
                meta: i.modifiers.mac_cmd || i.modifiers.command,
            },
            i.focused,
        )
    });

    // Every ordered button edge participates in the shared chord arbitration.
    enum OrderedViewportEvent {
        Button {
            pos: egui::Pos2,
            button: egui::PointerButton,
            pressed: bool,
            modifiers: InputModifiers,
        },
        Move(egui::Pos2),
        Scroll(Vec2),
        Escape,
        HierarchyStep(bool),
        FocusAmbiguous,
    }
    // egui 0.37 may clear keyboard focus during begin_pass on Escape.
    // The previous capture must also be clear; consumed events have already
    // been removed from InputState::events by egui's consume_key path.
    let previous_keyboard_capture = world
        .get_resource::<HostUiInputCapture>()
        .is_none_or(|capture| capture.wants_keyboard);
    let mut viewport_accepts_escape = escape_focus_admitted(
        previous_keyboard_capture,
        egui_ctx.egui_wants_keyboard_input(),
    );
    let ordered_events = egui_ctx.input(|input| {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => Some(OrderedViewportEvent::Button {
                    pos: *pos,
                    button: *button,
                    pressed: *pressed,
                    modifiers: InputModifiers {
                        shift: modifiers.shift,
                        control: modifiers.ctrl,
                        alt: modifiers.alt,
                        meta: modifiers.mac_cmd || modifiers.command,
                    },
                }),
                egui::Event::PointerMoved(pos) => Some(OrderedViewportEvent::Move(*pos)),
                egui::Event::MouseWheel { unit, delta, .. } => {
                    let scale = match unit {
                        egui::MouseWheelUnit::Point => 1.0 / 32.0,
                        egui::MouseWheelUnit::Line => 1.0,
                        egui::MouseWheelUnit::Page => viewport_rect.height() / 32.0,
                    };
                    Some(OrderedViewportEvent::Scroll(
                        Vec2::new(delta.x, delta.y) * scale,
                    ))
                }
                event if is_viewport_escape(event, true) => Some(OrderedViewportEvent::Escape),
                egui::Event::Key {
                    key: egui::Key::Escape,
                    ..
                } => None,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if !modifiers.ctrl && !modifiers.command && !modifiers.alt => {
                    Some(OrderedViewportEvent::HierarchyStep(modifiers.shift))
                }
                egui::Event::Key { pressed: true, .. } => {
                    Some(OrderedViewportEvent::FocusAmbiguous)
                }
                // Other non-pointer events may include editor text or focus
                // requests. Do not guess event-time focus from final focus.
                _ => Some(OrderedViewportEvent::FocusAmbiguous),
            })
            .collect::<Vec<_>>()
    });

    let viewport_owns = |pos| {
        viewport_rect.contains(pos)
            && viewport_layer.is_some_and(|layer| egui_ctx.layer_id_at(pos) == Some(layer))
    };
    let pointer_in_viewport = pointer_pos.is_some_and(viewport_owns);
    // The background viewport widget itself uses egui pointer capture.
    // Only a different topmost layer should prevent viewport input.
    let wants_pointer = !pointer_in_viewport && egui_ctx.egui_wants_pointer_input();
    if let Some(mut capture) = world.get_resource_mut::<HostUiInputCapture>() {
        capture.wants_pointer = wants_pointer;
        capture.wants_keyboard = egui_ctx.egui_wants_keyboard_input();
    }
    let any_drag_button = primary || secondary || middle;
    if !wants_pointer && pointer_in_viewport && any_drag_button {
        ui_state.viewport_drag_active = true;
    } else if !any_drag_button {
        ui_state.viewport_drag_active = false;
        ui_state.last_viewport_drag_pos = None;
    }

    let can_drive_viewport =
        !wants_pointer && (pointer_in_viewport || ui_state.viewport_drag_active);
    let ppp = egui_ctx.pixels_per_point().max(f32::EPSILON);

    let mut nav = world.resource_mut::<ViewportNavigationInput>();
    if !focused || wants_pointer {
        if !focused {
            nav.release_input();
        } else {
            nav.transfer_focus();
        }
        ui_state.viewport_drag_active = false;
        ui_state.last_viewport_drag_pos = None;
        return;
    }
    nav.enable_ordered_camera();
    nav.focused = can_drive_viewport;
    nav.pan_multiplier = 1.0;
    nav.logical_pixels_per_input_unit = 1.0 / ppp;
    nav.viewport_size = Vec2::new(
        (viewport_rect.width() * ppp).max(1.0),
        (viewport_rect.height() * ppp).max(1.0),
    );
    nav.modifiers = modifiers;
    // Raw scroll has no event position. Qualify against the last observed
    // ordered cursor, not the end-of-frame pointer or keyboard focus.
    let mut ordered_cursor_in_viewport = nav.pointer_position.is_some();
    for event in ordered_events {
        let (pos, button, pressed, edge_modifiers) = match event {
            OrderedViewportEvent::Escape => {
                if viewport_accepts_escape {
                    nav.cancel_gesture();
                }
                continue;
            }
            OrderedViewportEvent::HierarchyStep(reverse) => {
                if viewport_accepts_escape && ordered_cursor_in_viewport {
                    nav.record_hierarchy_step(reverse);
                }
                continue;
            }
            OrderedViewportEvent::FocusAmbiguous => {
                viewport_accepts_escape = false;
                continue;
            }
            OrderedViewportEvent::Move(pos) => {
                ordered_cursor_in_viewport = viewport_owns(pos);
                if ordered_cursor_in_viewport {
                    let position = Vec2::new(
                        (pos.x - viewport_rect.left()) * ppp,
                        (pos.y - viewport_rect.top()) * ppp,
                    );
                    nav.record_ordered_position(Some(position));
                    nav.pointer_position = Some(position);
                } else if nav.buttons != PointerButtons::default() {
                    nav.release_input();
                } else {
                    nav.pointer_position = None;
                    nav.record_ordered_position(None);
                }
                continue;
            }
            OrderedViewportEvent::Scroll(delta) => {
                if ordered_cursor_in_viewport {
                    nav.record_ordered_scroll(delta);
                }
                continue;
            }
            OrderedViewportEvent::Button {
                pos,
                button,
                pressed,
                modifiers,
            } => (pos, button, pressed, modifiers),
        };
        ordered_cursor_in_viewport = viewport_owns(pos);
        if !ordered_cursor_in_viewport {
            viewport_accepts_escape = false;
            nav.release_input();
            continue;
        }
        nav.pointer_position = Some(Vec2::new(
            ((pos.x - viewport_rect.left()) * ppp).clamp(0.0, nav.viewport_size.x),
            ((pos.y - viewport_rect.top()) * ppp).clamp(0.0, nav.viewport_size.y),
        ));
        let position = nav.pointer_position;
        nav.record_ordered_position(position);
        nav.modifiers = edge_modifiers;
        let mut buttons = nav.buttons;
        match button {
            egui::PointerButton::Primary => buttons.primary = pressed,
            egui::PointerButton::Secondary => buttons.secondary = pressed,
            egui::PointerButton::Middle => buttons.auxiliary = pressed,
            _ => continue,
        }
        nav.record_button_state(buttons);
    }
    nav.modifiers = modifiers;
    let sampled = PointerButtons {
        primary,
        secondary,
        auxiliary: middle,
    };
    if nav.buttons != sampled {
        // Do not synthesize a selection from unordered held levels.
        nav.retire_unordered_buttons(sampled);
    }

    if can_drive_viewport {
        if let Some(pos) = pointer_pos {
            nav.pointer_position = Some(Vec2::new(
                ((pos.x - viewport_rect.left()) * ppp).clamp(0.0, nav.viewport_size.x),
                ((pos.y - viewport_rect.top()) * ppp).clamp(0.0, nav.viewport_size.y),
            ));
            ui_state.last_viewport_drag_pos = ui_state.viewport_drag_active.then_some(pos);
        }
    } else {
        nav.transfer_focus();
    }
}

/// Conservative focus policy for egui's frame-wide focus API. Escape itself
/// can clear focus, so require both the prior and the current frame to be free.
fn escape_focus_admitted(previous_capture: bool, current_capture: bool) -> bool {
    !previous_capture && !current_capture
}

fn is_viewport_escape(event: &egui::Event, viewport_accepts_escape: bool) -> bool {
    viewport_accepts_escape
        && matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: true,
                repeat: false,
                ..
            }
        )
}

#[cfg(test)]
#[path = "../../../../tests/unit/app/hosts/mara/input_tests.rs"]
mod tests;

/// Processes native viewer hotkeys (`T`, `I`, `O`, `?`, `G`, `X`, `P`, `B`, `Y`,
/// `C`, `R`, `Ctrl+Z`, `Ctrl+Shift+Z`/`Ctrl+Y`), yielding when Mara UI text
/// inputs hold keyboard focus.
pub(super) fn handle_shortcuts(host: &MaraHostCtx<'_>, world: Option<&mut World>) {
    let egui_ctx = host.__internal_egui();
    if egui_ctx.egui_wants_keyboard_input() {
        return;
    }

    let (t, i_key, o, slash, g, x, p, b, y, c, r, ctrl_z, ctrl_y) = egui_ctx.input(|inp| {
        let ctrl = inp.modifiers.ctrl || inp.modifiers.command;
        let shift = inp.modifiers.shift;
        (
            !ctrl && inp.key_pressed(egui::Key::T),
            !ctrl && inp.key_pressed(egui::Key::I),
            !ctrl && inp.key_pressed(egui::Key::O),
            !ctrl && inp.key_pressed(egui::Key::Slash),
            !ctrl && inp.key_pressed(egui::Key::G),
            !ctrl && inp.key_pressed(egui::Key::X),
            !ctrl && inp.key_pressed(egui::Key::P),
            !ctrl && inp.key_pressed(egui::Key::B),
            !ctrl && inp.key_pressed(egui::Key::Y),
            !ctrl && inp.key_pressed(egui::Key::C),
            !ctrl && inp.key_pressed(egui::Key::R),
            ctrl && !shift && inp.key_pressed(egui::Key::Z),
            (ctrl && shift && inp.key_pressed(egui::Key::Z))
                || (ctrl && !shift && inp.key_pressed(egui::Key::Y)),
        )
    });

    if t {
        host.toggle_rail_pane(panels::RIBBON_LEFT, panels::PANE_TREE);
    }
    if i_key {
        host.toggle_rail_pane(panels::RIBBON_LEFT, panels::PANE_INFO);
    }
    if o {
        host.toggle_rail_pane(panels::RIBBON_LEFT, panels::PANE_OVERLAYS);
    }
    if slash {
        host.toggle_rail_pane(panels::RIBBON_LEFT, panels::PANE_KEYS);
    }

    let Some(world) = world else {
        return;
    };
    let presentation = world
        .get_resource::<ViewportReadModelState>()
        .and_then(|rm| rm.snapshot())
        .map(|s| s.presentation.clone());

    let mut commands = world.resource_mut::<ViewportCommandInbox>();
    if ctrl_z {
        commands.send(ViewportCommand::UndoEditor);
    }
    if ctrl_y {
        commands.send(ViewportCommand::RedoEditor);
    }
    if r {
        commands.send(ViewportCommand::ReloadSession);
    }
    if let Some(pres) = presentation {
        if g {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::GroundGrid,
                enabled: !pres.ground_grid,
            });
        }
        if x {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::WorldAxes,
                enabled: !pres.world_axes,
            });
        }
        if p {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::PrimMarkers,
                enabled: !pres.prim_markers,
            });
        }
        if b {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::Skeleton,
                enabled: !pres.skeleton,
            });
        }
        if y {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::Physics,
                enabled: !pres.physics,
            });
        }
        if c {
            commands.send(ViewportCommand::SetOverlay {
                overlay: OverlayKind::Colliders,
                enabled: !pres.colliders,
            });
        }
    }
}
