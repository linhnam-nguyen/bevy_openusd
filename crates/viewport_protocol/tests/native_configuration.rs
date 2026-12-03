use viewport_protocol::native::{
    NativePresentationTelemetry, NativeReply, NativeSurfaceRect, NativeViewportConfiguration,
};
use viewport_protocol::ViewportMetrics;

fn configuration() -> NativeViewportConfiguration {
    NativeViewportConfiguration {
        metrics: ViewportMetrics {
            css_width: 800, css_height: 600, device_pixel_ratio: 2.0,
            requested_width: 1200, requested_height: 900,
            preferred_fps: None, generation: 1,
        },
        surface: Some(NativeSurfaceRect { left: 20, top: 30, width: 1600, height: 1200 }),
        vsync: true,
    }
}

#[test]
fn native_resolution_and_presentation_are_independent() {
    let c = configuration().normalized().unwrap();
    assert_eq!(c.metrics.preferred_fps, None);
    assert_eq!(c.surface.unwrap().width, 1600);
    assert_eq!(c.render_position(400.0, 300.0), Some((600.0, 450.0)));
    assert!(c.render_position(800.0, 300.0).is_none());
    assert!(c.render_position(f32::NAN, 1.0).is_none());
}

#[test]
fn native_hidden_and_invalid_geometry_are_distinct() {
    let mut c = configuration();
    c.surface = None;
    assert!(c.clone().normalized().is_ok());
    assert!(c.render_position(1.0, 1.0).is_none());
    c.surface = Some(NativeSurfaceRect { left: u32::MAX, top: 0, width: 2, height: 1 });
    assert!(c.normalized().is_err());
}

#[test]
fn native_config_rejects_stale_zero_generation_and_invalid_dpi() {
    let mut c = configuration();
    c.metrics.generation = 0;
    assert!(c.clone().normalized().is_err());
    c.metrics.generation = 1;
    c.metrics.device_pixel_ratio = f32::INFINITY;
    assert!(c.normalized().is_err());
}

#[test]
fn native_presentation_telemetry_defaults_and_roundtrips() {
    let telemetry = NativePresentationTelemetry {
        rendered_frames: 42,
        submitted_presents: 40,
        target_fps: Some(60),
        vsync: true,
    };
    let reply: NativeReply<()> = NativeReply::Polled {
        events: Vec::new(),
        activations: Vec::new(),
        applied: None,
        failure: None,
        configuration_status: viewport_protocol::native::NativeConfigurationStatus {
            generation: 1,
            phase: viewport_protocol::native::NativeConfigurationPhase::Preparing,
        },
        telemetry,
    };
    let encoded = serde_json::to_string(&reply).unwrap();
    let decoded: NativeReply<()> = serde_json::from_str(&encoded).unwrap();
    let NativeReply::Polled { telemetry: decoded_telemetry, configuration_status, .. } = decoded else {
        panic!("expected polled reply");
    };
    assert_eq!(decoded_telemetry, telemetry);
    assert_eq!(configuration_status.generation, 1);
    assert_eq!(configuration_status.phase, viewport_protocol::native::NativeConfigurationPhase::Preparing);
}

#[test]
fn recovery_only_is_distinct_from_ready_on_the_wire() {
    use viewport_protocol::native::{NativeHostMode, NativeViewportAvailability};
    let availability = NativeViewportAvailability::RecoveryOnly;
    let mode = NativeHostMode::NativeRecoveryOnly;
    assert_eq!(serde_json::to_value(&availability).unwrap(), serde_json::json!({"status":"recovery_only"}));
    assert_eq!(serde_json::to_value(&mode).unwrap(), serde_json::json!({"kind":"native_recovery_only"}));
    assert_eq!(serde_json::from_value::<NativeViewportAvailability>(serde_json::to_value(&availability).unwrap()).unwrap(), availability);
    assert_eq!(serde_json::from_value::<NativeHostMode>(serde_json::to_value(&mode).unwrap()).unwrap(), mode);
}
