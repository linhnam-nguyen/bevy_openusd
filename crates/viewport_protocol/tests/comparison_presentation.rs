use viewport_protocol::{
    ChangeCategory, ChangeCategorySet, ComparisonLegendRole, ComparisonPresentationFilter,
    ComparisonPresentationIntent, ComparisonPresentationMode, ComparisonPresentationReadModel,
    ProtocolValidationError, ServerCapabilities, TemporalQualifier, ViewportCommand,
    ViewportCommandEnvelope, ViewportEvent, ViewportEventEnvelope, ViewportWireMessage,
    decode_json_line, encode_json_line,
};

fn sample_intent() -> ComparisonPresentationIntent {
    let mut categories = ChangeCategorySet::empty();
    categories.insert(ChangeCategory::Geometry);
    categories.insert(ChangeCategory::Properties);
    ComparisonPresentationIntent {
        comparison_identity_key: "cmp-id:v1:sample".to_owned(),
        baseline_revision_id: "1111111111111111111111111111111111111111".to_owned(),
        target_revision_id: "2222222222222222222222222222222222222222".to_owned(),
        mode: ComparisonPresentationMode::Overlay,
        filter: ComparisonPresentationFilter {
            categories,
            temporal_qualifiers: vec![
                TemporalQualifier::TimeSamplesAdded,
                TemporalQualifier::TimeSamplesModified,
            ],
            include_indirect_impacts: false,
            show_unchanged: false,
            show_before_ghosts: true,
        },
        focused_occurrence_key: Some("/World/Structure/Beam_01".to_owned()),
    }
}

#[test]
fn comparison_filter_defaults_match_presence_first_presentation_policy() {
    let defaults = ComparisonPresentationFilter::default();
    assert!(defaults.categories.is_empty());
    assert!(defaults.temporal_qualifiers.is_empty());
    assert!(!defaults.include_indirect_impacts);
    assert!(!defaults.show_unchanged);
    assert!(defaults.show_before_ghosts);

    let from_empty_json: ComparisonPresentationFilter =
        serde_json::from_str("{}").expect("deserialize empty filter json");
    assert_eq!(from_empty_json, defaults);
}

#[test]
fn comparison_legend_role_orders_by_presence_first_precedence() {
    let mut roles = [
        ComparisonLegendRole::Unchanged,
        ComparisonLegendRole::Uncertain,
        ComparisonLegendRole::IndirectImpact,
        ComparisonLegendRole::Modified,
        ComparisonLegendRole::Deleted,
        ComparisonLegendRole::Created,
    ];
    roles.sort();
    assert_eq!(
        roles,
        [
            ComparisonLegendRole::Created,
            ComparisonLegendRole::Deleted,
            ComparisonLegendRole::Modified,
            ComparisonLegendRole::IndirectImpact,
            ComparisonLegendRole::Uncertain,
            ComparisonLegendRole::Unchanged,
        ]
    );
}

#[test]
fn comparison_presentation_intent_validation_rejects_malformed_inputs() {
    let valid = sample_intent();
    assert_eq!(valid.validate(), Ok(()));

    let mut empty_identity = sample_intent();
    empty_identity.comparison_identity_key = "   ".to_owned();
    assert_eq!(
        empty_identity.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.comparison_identity_key",
        })
    );

    let mut empty_baseline = sample_intent();
    empty_baseline.baseline_revision_id.clear();
    assert_eq!(
        empty_baseline.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.baseline_revision_id",
        })
    );

    let mut nul_target = sample_intent();
    nul_target.target_revision_id = "rev\0bad".to_owned();
    assert_eq!(
        nul_target.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.target_revision_id",
        })
    );

    let mut max_length_identity = sample_intent();
    max_length_identity.comparison_identity_key = "a".repeat(4096);
    assert_eq!(max_length_identity.validate(), Ok(()));

    let mut oversized_identity = sample_intent();
    oversized_identity.comparison_identity_key = "a".repeat(4097);
    assert_eq!(
        oversized_identity.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.comparison_identity_key",
        })
    );

    let mut empty_focus = sample_intent();
    empty_focus.focused_occurrence_key = Some(" \t ".to_owned());
    assert_eq!(
        empty_focus.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.focused_occurrence_key",
        })
    );

    let mut duplicate_temporal = sample_intent();
    duplicate_temporal.filter.temporal_qualifiers = vec![
        TemporalQualifier::SplineModified,
        TemporalQualifier::SplineModified,
    ];
    assert_eq!(
        duplicate_temporal.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.filter.temporal_qualifiers",
        })
    );
}

#[test]
fn set_comparison_presentation_command_and_event_round_trip_through_wire_json() {
    let intent = sample_intent();
    let set_command = ViewportCommandEnvelope::new(
        "cmp-cmd-1",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(intent.clone()),
        },
    );
    assert_eq!(set_command.validate(), Ok(()));

    let wire_command = ViewportWireMessage::Command(set_command);
    let encoded_command = encode_json_line(&wire_command).expect("encode comparison command");
    assert!(encoded_command.contains("\"kind\":\"set_comparison_presentation\""));
    assert_eq!(
        decode_json_line(&encoded_command).expect("decode comparison command"),
        wire_command
    );

    let clear_command = ViewportCommandEnvelope::new(
        "cmp-cmd-2",
        ViewportCommand::SetComparisonPresentation { intent: None },
    );
    assert_eq!(clear_command.validate(), Ok(()));

    let invalid_command = ViewportCommandEnvelope::new(
        "cmp-cmd-3",
        ViewportCommand::SetComparisonPresentation {
            intent: Some(ComparisonPresentationIntent {
                baseline_revision_id: String::new(),
                ..intent.clone()
            }),
        },
    );
    assert_eq!(
        invalid_command.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.baseline_revision_id",
        })
    );

    let event = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("cmp-cmd-1".to_owned()),
        ViewportEvent::ComparisonPresentationChanged {
            state: ComparisonPresentationReadModel {
                active: Some(intent),
                supported_modes: vec![
                    ComparisonPresentationMode::Before,
                    ComparisonPresentationMode::Overlay,
                    ComparisonPresentationMode::After,
                ],
                read_only_guaranteed: true,
            },
        },
    ));
    let encoded_event = encode_json_line(&event).expect("encode comparison event");
    assert!(encoded_event.contains("\"kind\":\"comparison_presentation_changed\""));
    assert!(encoded_event.contains("\"read_only_guaranteed\":true"));
    assert_eq!(
        decode_json_line(&encoded_event).expect("decode comparison event"),
        event
    );
}

#[test]
fn server_capabilities_deserializes_legacy_payload_without_comparison_presentation_flag() {
    let mut payload = serde_json::to_value(ServerCapabilities::default())
        .expect("serialize default server capabilities");
    let object = payload
        .as_object_mut()
        .expect("server capabilities must serialize as an object");
    assert_eq!(
        object.remove("supports_comparison_presentation"),
        Some(serde_json::Value::Bool(false))
    );

    let decoded: ServerCapabilities =
        serde_json::from_value(payload).expect("deserialize legacy server capabilities");
    assert!(!decoded.supports_comparison_presentation);
}
