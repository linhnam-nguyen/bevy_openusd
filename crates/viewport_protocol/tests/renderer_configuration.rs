use viewport_protocol::{
    DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG, MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
    MIN_FEATURE_EDGE_CREASE_ANGLE_DEG, PROTOCOL_VERSION, ProtocolValidationError, QualityFloor,
    QualityPolicy, RenderMode, RendererConfiguration, ViewportCommand, ViewportCommandEnvelope,
    ViewportWireMessage, decode_json_line, encode_json_line,
};

#[test]
fn renderer_configuration_defaults_are_explicit() {
    let configuration = RendererConfiguration::default();

    assert_eq!(PROTOCOL_VERSION, 14);
    assert!(configuration.grid);
    assert!(configuration.shadows);
    assert!(!configuration.edges);
    assert_eq!(configuration.render_mode, RenderMode::Shaded);
    assert_eq!(configuration.preferred_fps, Some(60));
    assert!(!configuration.feature_edges);
    assert_eq!(
        configuration.feature_edge_crease_angle_deg,
        DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG
    );
    assert_eq!(configuration.quality_policy, QualityPolicy::Fixed);
    assert_eq!(configuration.quality_floor, QualityFloor::Medium);
    configuration.validate().unwrap();
}

#[test]
fn renderer_configuration_round_trips_with_an_uncapped_fps() {
    let configuration = RendererConfiguration {
        grid: false,
        shadows: false,
        edges: true,
        render_mode: RenderMode::Wireframe,
        preferred_fps: None,
        feature_edges: true,
        feature_edge_crease_angle_deg: 45,
        quality_policy: QualityPolicy::Adaptive,
        quality_floor: QualityFloor::High,
    };

    let json = serde_json::to_string(&configuration).expect("renderer config serializes");
    let decoded: RendererConfiguration =
        serde_json::from_str(&json).expect("renderer config deserializes");

    assert_eq!(decoded, configuration);
    assert!(json.contains("wireframe"));
    assert!(json.contains("preferred_fps"));
    assert!(json.contains("feature_edges"));
    assert!(json.contains("adaptive"));
}

#[test]
fn legacy_v14_renderer_configuration_json_deserializes_with_safe_defaults() {
    let legacy_json =
        r#"{"grid":true,"shadows":false,"edges":true,"render_mode":"shaded","preferred_fps":60}"#;
    let decoded: RendererConfiguration =
        serde_json::from_str(legacy_json).expect("legacy v14 payload must deserialize");

    assert!(decoded.grid);
    assert!(!decoded.shadows);
    assert!(decoded.edges);
    assert!(!decoded.feature_edges);
    assert_eq!(
        decoded.feature_edge_crease_angle_deg,
        DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG
    );
    assert_eq!(decoded.quality_policy, QualityPolicy::Fixed);
    assert_eq!(decoded.quality_floor, QualityFloor::Medium);
    decoded.validate().unwrap();
}

#[test]
fn renderer_configuration_validates_feature_edge_crease_angle_bounds() {
    for valid_deg in [
        MIN_FEATURE_EDGE_CREASE_ANGLE_DEG,
        DEFAULT_FEATURE_EDGE_CREASE_ANGLE_DEG,
        MAX_FEATURE_EDGE_CREASE_ANGLE_DEG,
    ] {
        let config = RendererConfiguration {
            feature_edge_crease_angle_deg: valid_deg,
            ..Default::default()
        };
        config.validate().unwrap();
    }

    for invalid_deg in [0u8, 180u8, 255u8] {
        let config = RendererConfiguration {
            feature_edge_crease_angle_deg: invalid_deg,
            ..Default::default()
        };
        assert!(matches!(
            config.validate(),
            Err(ProtocolValidationError::InvalidInput {
                field: "renderer.feature_edge_crease_angle_deg"
            })
        ));
    }
}

#[test]
fn renderer_configuration_rejects_out_of_range_fps() {
    for preferred_fps in [Some(0), Some(241)] {
        let configuration = RendererConfiguration {
            preferred_fps,
            ..Default::default()
        };

        assert!(matches!(
            configuration.validate(),
            Err(ProtocolValidationError::InvalidFrameRate { value }) if value == preferred_fps.unwrap()
        ));
    }
}

#[test]
fn unsupported_render_mode_is_an_explicit_decode_error() {
    let error = serde_json::from_str::<RendererConfiguration>(
        r#"{"grid":true,"shadows":true,"edges":false,"render_mode":"flat","preferred_fps":60}"#,
    )
    .expect_err("unsupported modes must not silently fall back");

    assert!(error.to_string().contains("unknown variant"));
}

#[test]
fn uniform_color_is_valid_for_b2_renderer_presentation() {
    let configuration = RendererConfiguration {
        render_mode: RenderMode::UniformColor,
        ..Default::default()
    };

    configuration.validate().unwrap();
}

#[test]
fn ray_traced_is_protocol_valid_and_runtime_capability_gated() {
    let configuration = RendererConfiguration {
        render_mode: RenderMode::RayTraced,
        ..Default::default()
    };

    configuration.validate().unwrap();
}

#[test]
fn typed_renderer_command_preserves_request_correlation() {
    let message = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "renderer-42",
        ViewportCommand::SetRendererConfiguration {
            configuration: RendererConfiguration::default(),
        },
    ));

    if let ViewportWireMessage::Command(command) = &message {
        command.validate().unwrap();
    } else {
        unreachable!("message is constructed as a command");
    }

    let encoded = encode_json_line(&message).expect("renderer command serializes");
    let decoded = decode_json_line(&encoded).expect("renderer command deserializes");

    assert_eq!(decoded, message);
    let ViewportWireMessage::Command(command) = decoded else {
        unreachable!("decoded message is constructed as a command");
    };
    assert_eq!(command.request_id, "renderer-42");
}
