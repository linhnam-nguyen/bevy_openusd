use viewport_protocol::input::{MAX_INPUT_SEQUENCE, MAX_PRESENTATION_REVISION};
use viewport_protocol::{InputCommand, PointerMotion};

#[test]
fn independent_geometry_revision_round_trips_at_js_exact_limit() {
    let motion = PointerMotion {
        sequence: 7,
        geometry_revision: MAX_PRESENTATION_REVISION,
        stream_generation: 4,
        x_css_pixels: 10.0,
        y_css_pixels: 10.0,
        dx_css_pixels: 0.0,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 800.0,
        viewport_css_height: 600.0,
    };
    let command = InputCommand::PointerMotion(motion);
    assert!(command.validate().is_ok());
    let encoded = serde_json::to_string(&command).unwrap();
    assert_eq!(
        serde_json::from_str::<InputCommand>(&encoded).unwrap(),
        command
    );
    assert_eq!((MAX_INPUT_SEQUENCE as f64) as u64, MAX_INPUT_SEQUENCE);
    let invalid = PointerMotion {
        geometry_revision: MAX_PRESENTATION_REVISION + 1,
        ..motion
    };
    assert!(InputCommand::PointerMotion(invalid).validate().is_err());
    let invalid = PointerMotion {
        sequence: MAX_INPUT_SEQUENCE + 1,
        ..motion
    };
    assert!(InputCommand::PointerMotion(invalid).validate().is_err());
}
