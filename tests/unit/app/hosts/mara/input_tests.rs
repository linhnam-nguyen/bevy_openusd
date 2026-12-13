use super::*;

fn escape(pressed: bool, repeat: bool) -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: Some(egui::Key::Escape),
        pressed,
        repeat,
        modifiers: egui::Modifiers::NONE,
    }
}

#[test]
fn viewport_escape_requires_initial_keydown_and_keyboard_admission() {
    assert!(is_viewport_escape(&escape(true, false), true));
    assert!(!is_viewport_escape(&escape(true, false), false));
    assert!(!is_viewport_escape(&escape(true, true), true));
    assert!(!is_viewport_escape(&escape(false, false), true));
    assert!(!is_viewport_escape(
        &egui::Event::PointerMoved(egui::Pos2::ZERO),
        true
    ));
}

#[test]
fn escape_after_editor_loses_focus_is_not_viewport_escape() {
    assert!(escape_focus_admitted(false, false));
    assert!(!escape_focus_admitted(true, false));
    assert!(!escape_focus_admitted(false, true));
    assert!(!escape_focus_admitted(true, true));
}
