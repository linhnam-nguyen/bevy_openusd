use viewport_protocol::{
    ChangeCategory, ChangeCategorySet, CodecId, ColorRgb8, ComparisonAvailabilitySummary,
    ComparisonLegendColorSpec, ComparisonLegendRole, ComparisonPresentationFilter,
    ComparisonPresentationIntent, ComparisonPresentationMode, ComparisonPresentationReadModel,
    ComparisonSide, HistoricalBimProperty, HistoricalGeometryAvailabilityStatus,
    HistoricalSelectionReadModel, ProtocolValidationError, SceneAnchor, ServerCapabilities,
    TemporalQualifier, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
    ViewportEventEnvelope, ViewportReadModel, ViewportWireMessage, decode_json_line,
    encode_json_line,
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

fn sample_historical_selection_linked() -> HistoricalSelectionReadModel {
    let mut categories = ChangeCategorySet::empty();
    categories.insert(ChangeCategory::Geometry);
    categories.insert(ChangeCategory::Properties);
    HistoricalSelectionReadModel {
        comparison_identity_key: "cmp-id:v1:sample".to_owned(),
        side: ComparisonSide::After,
        source_revision_id: "2222222222222222222222222222222222222222".to_owned(),
        occurrence_key: "/World/Structure/Beam_01".to_owned(),
        engineering_key: Some("BEAM-001".to_owned()),
        display_name: "Beam 01".to_owned(),
        prim_path: "/World/Structure/Beam_01".to_owned(),
        legend_role: ComparisonLegendRole::Modified,
        categories,
        linked_current_anchor: Some(SceneAnchor::active_session("/World/Structure/Beam_01")),
        geometry_available: true,
        geometry_unavailable_reason: None,
        read_only: true,
        properties: vec![
            HistoricalBimProperty {
                name: "FireRating".to_owned(),
                value: "120".to_owned(),
                group: Some("Pset_BeamCommon".to_owned()),
                unit: Some("min".to_owned()),
            },
            HistoricalBimProperty {
                name: "Comments".to_owned(),
                value: String::new(),
                group: None,
                unit: None,
            },
        ],
    }
}

fn sample_historical_selection_deleted() -> HistoricalSelectionReadModel {
    let mut categories = ChangeCategorySet::empty();
    categories.insert(ChangeCategory::Geometry);
    HistoricalSelectionReadModel {
        comparison_identity_key: "cmp-id:v1:sample".to_owned(),
        side: ComparisonSide::Before,
        source_revision_id: "1111111111111111111111111111111111111111".to_owned(),
        occurrence_key: "/World/Structure/LegacyBrace_04".to_owned(),
        engineering_key: None,
        display_name: "Legacy Brace 04".to_owned(),
        prim_path: "/World/Structure/LegacyBrace_04".to_owned(),
        legend_role: ComparisonLegendRole::Deleted,
        categories,
        linked_current_anchor: None,
        geometry_available: false,
        geometry_unavailable_reason: Some("baseline mesh blob unavailable".to_owned()),
        read_only: true,
        properties: vec![HistoricalBimProperty {
            name: "Mark".to_owned(),
            value: "LB-04".to_owned(),
            group: Some("Identity".to_owned()),
            unit: None,
        }],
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
fn comparison_legend_role_orders_by_presence_first_precedence_and_default_legend() {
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

    let legend = ComparisonLegendRole::default_legend();
    assert_eq!(
        legend,
        vec![
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::Created,
                color: ColorRgb8::new(52, 211, 153),
                ghost_opacity_percent: None,
            },
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::Deleted,
                color: ColorRgb8::new(244, 63, 94),
                ghost_opacity_percent: Some(38),
            },
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::Modified,
                color: ColorRgb8::new(245, 158, 11),
                ghost_opacity_percent: Some(38),
            },
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::IndirectImpact,
                color: ColorRgb8::new(56, 189, 248),
                ghost_opacity_percent: None,
            },
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::Uncertain,
                color: ColorRgb8::new(168, 85, 247),
                ghost_opacity_percent: None,
            },
            ComparisonLegendColorSpec {
                role: ComparisonLegendRole::Unchanged,
                color: ColorRgb8::new(148, 163, 184),
                ghost_opacity_percent: None,
            },
        ]
    );
    let legend_roles: Vec<ComparisonLegendRole> = legend.iter().map(|spec| spec.role).collect();
    assert_eq!(legend_roles, roles);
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

    let state = ComparisonPresentationReadModel {
        active: Some(intent),
        supported_modes: vec![
            ComparisonPresentationMode::Before,
            ComparisonPresentationMode::Overlay,
            ComparisonPresentationMode::After,
        ],
        read_only_guaranteed: true,
        generation: 4,
        availability: ComparisonAvailabilitySummary {
            status: HistoricalGeometryAvailabilityStatus::Partial,
            resolved_before_occurrences: 12,
            missing_before_occurrences: 2,
            missing_reasons: vec!["external asset payload missing in baseline".to_owned()],
            packed_route_active: true,
            solari_supported: false,
        },
        historical_selection: Some(sample_historical_selection_linked()),
        legend: ComparisonLegendRole::default_legend(),
    };
    assert_eq!(state.validate(), Ok(()));

    let event = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("cmp-cmd-1".to_owned()),
        ViewportEvent::ComparisonPresentationChanged {
            state: state.clone(),
        },
    ));
    let encoded_event = encode_json_line(&event).expect("encode comparison event");
    assert!(encoded_event.contains("\"kind\":\"comparison_presentation_changed\""));
    assert!(encoded_event.contains("\"read_only_guaranteed\":true"));
    assert!(encoded_event.contains("\"status\":\"partial\""));
    assert!(encoded_event.contains("\"side\":\"after\""));
    assert_eq!(
        decode_json_line(&encoded_event).expect("decode comparison event"),
        event
    );

    let mut snapshot = ViewportReadModel::unloaded("comparison.usda");
    snapshot.comparison_presentation = Some(state);
    let snapshot_event = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        None,
        ViewportEvent::Snapshot {
            state: Box::new(snapshot),
        },
    ));
    let encoded_snapshot = encode_json_line(&snapshot_event).expect("encode snapshot event");
    assert!(encoded_snapshot.contains("\"comparison_presentation\""));
    assert_eq!(
        decode_json_line(&encoded_snapshot).expect("decode snapshot event"),
        snapshot_event
    );
}

#[test]
fn select_historical_occurrence_command_validates_and_round_trips() {
    let select_before = ViewportCommandEnvelope::new(
        "hist-select-1",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("/World/Structure/LegacyBrace_04".to_owned()),
            side: Some(ComparisonSide::Before),
        },
    );
    assert_eq!(select_before.validate(), Ok(()));
    let wire_select = ViewportWireMessage::Command(select_before);
    let encoded = encode_json_line(&wire_select).expect("encode select historical occurrence");
    assert!(encoded.contains("\"kind\":\"select_historical_occurrence\""));
    assert!(encoded.contains("\"side\":\"before\""));
    assert_eq!(
        decode_json_line(&encoded).expect("decode select historical occurrence"),
        wire_select
    );

    let select_after_max = ViewportCommandEnvelope::new(
        "hist-select-max",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("k".repeat(4096)),
            side: Some(ComparisonSide::After),
        },
    );
    assert_eq!(select_after_max.validate(), Ok(()));

    let clear = ViewportCommandEnvelope::new(
        "hist-clear",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: None,
            side: None,
        },
    );
    assert_eq!(clear.validate(), Ok(()));

    let missing_side = ViewportCommandEnvelope::new(
        "hist-missing-side",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("/World/Structure/Beam_01".to_owned()),
            side: None,
        },
    );
    assert_eq!(
        missing_side.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.side",
        })
    );

    let stray_side = ViewportCommandEnvelope::new(
        "hist-stray-side",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: None,
            side: Some(ComparisonSide::Before),
        },
    );
    assert_eq!(
        stray_side.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.side",
        })
    );

    let empty_key = ViewportCommandEnvelope::new(
        "hist-empty-key",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("   ".to_owned()),
            side: Some(ComparisonSide::Before),
        },
    );
    assert_eq!(
        empty_key.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.historical_selection.occurrence_key",
        })
    );

    let nul_key = ViewportCommandEnvelope::new(
        "hist-nul-key",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("/World/Bad\0Key".to_owned()),
            side: Some(ComparisonSide::After),
        },
    );
    assert_eq!(
        nul_key.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.occurrence_key",
        })
    );

    let oversized_key = ViewportCommandEnvelope::new(
        "hist-oversized-key",
        ViewportCommand::SelectHistoricalOccurrence {
            occurrence_key: Some("k".repeat(4097)),
            side: Some(ComparisonSide::After),
        },
    );
    assert_eq!(
        oversized_key.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.occurrence_key",
        })
    );
}

#[test]
fn historical_selection_read_model_validates_deleted_linked_and_malformed_cases() {
    let linked = sample_historical_selection_linked();
    assert_eq!(linked.validate(), Ok(()));

    let deleted = sample_historical_selection_deleted();
    assert_eq!(deleted.validate(), Ok(()));

    let mut mutable_selection = linked.clone();
    mutable_selection.read_only = false;
    assert_eq!(
        mutable_selection.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.read_only",
        })
    );

    let mut invalid_anchor = linked.clone();
    invalid_anchor.linked_current_anchor =
        Some(SceneAnchor::active_session("World/NoLeadingSlash"));
    assert_eq!(
        invalid_anchor.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "selection.target.prim_path",
        })
    );

    let mut invalid_prim_path = deleted.clone();
    invalid_prim_path.prim_path = "World/Relative".to_owned();
    assert_eq!(
        invalid_prim_path.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.prim_path",
        })
    );

    let mut too_many_properties = linked.clone();
    too_many_properties.properties = (0..257)
        .map(|index| HistoricalBimProperty {
            name: format!("Prop_{index}"),
            value: "ok".to_owned(),
            group: None,
            unit: None,
        })
        .collect();
    assert_eq!(
        too_many_properties.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.properties",
        })
    );

    let mut bad_property = linked.clone();
    bad_property.properties[0].name = "  ".to_owned();
    assert_eq!(
        bad_property.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.historical_selection.property.name",
        })
    );

    let mut nul_property_value = linked;
    nul_property_value.properties[0].value = "bad\0value".to_owned();
    assert_eq!(
        nul_property_value.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.historical_selection.property.value",
        })
    );

    let mut omitted_read_only =
        serde_json::to_value(deleted).expect("serialize historical selection");
    omitted_read_only
        .as_object_mut()
        .expect("historical selection must serialize as object")
        .remove("read_only");
    let decoded: HistoricalSelectionReadModel =
        serde_json::from_value(omitted_read_only).expect("deserialize without read_only");
    assert!(decoded.read_only);
    assert_eq!(decoded.validate(), Ok(()));
}

#[test]
fn comparison_read_model_and_availability_validate_invariants_and_decode_legacy_json() {
    let inactive = ComparisonPresentationReadModel::inactive(9);
    assert_eq!(inactive.validate(), Ok(()));
    assert_eq!(inactive.generation, 9);
    assert!(inactive.read_only_guaranteed);
    assert_eq!(inactive.active, None);
    assert_eq!(inactive.historical_selection, None);
    assert_eq!(inactive.legend, ComparisonLegendRole::default_legend());

    let mut writable = inactive.clone();
    writable.read_only_guaranteed = false;
    assert_eq!(
        writable.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.read_only_guaranteed",
        })
    );

    let mut bad_opacity = inactive.clone();
    bad_opacity.legend[1].ghost_opacity_percent = Some(101);
    assert_eq!(
        bad_opacity.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.legend.ghost_opacity_percent",
        })
    );

    let mut max_opacity = inactive.clone();
    max_opacity.legend[1].ghost_opacity_percent = Some(100);
    assert_eq!(max_opacity.validate(), Ok(()));

    let too_many_reasons = ComparisonAvailabilitySummary {
        missing_reasons: (0..65).map(|i| format!("reason {i}")).collect(),
        ..ComparisonAvailabilitySummary::default()
    };
    assert_eq!(
        too_many_reasons.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.availability.missing_reasons",
        })
    );

    let oversized_reason = ComparisonAvailabilitySummary {
        missing_reasons: vec!["x".repeat(513)],
        ..ComparisonAvailabilitySummary::default()
    };
    assert_eq!(
        oversized_reason.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.availability.missing_reasons",
        })
    );

    let empty_reason = ComparisonAvailabilitySummary {
        missing_reasons: vec!["   ".to_owned()],
        ..ComparisonAvailabilitySummary::default()
    };
    assert_eq!(
        empty_reason.validate(),
        Err(ProtocolValidationError::EmptyField {
            field: "comparison.availability.missing_reasons",
        })
    );

    let nul_reason = ComparisonAvailabilitySummary {
        missing_reasons: vec!["missing\0asset".to_owned()],
        ..ComparisonAvailabilitySummary::default()
    };
    assert_eq!(
        nul_reason.validate(),
        Err(ProtocolValidationError::InvalidInput {
            field: "comparison.availability.missing_reasons",
        })
    );

    let legacy_comparison_json = serde_json::json!({
        "active": null,
        "supported_modes": ["before", "overlay", "after"],
        "read_only_guaranteed": true
    });
    let decoded_comparison: ComparisonPresentationReadModel =
        serde_json::from_value(legacy_comparison_json)
            .expect("deserialize legacy comparison presentation read model");
    assert_eq!(decoded_comparison.generation, 0);
    assert_eq!(
        decoded_comparison.availability,
        ComparisonAvailabilitySummary::default()
    );
    assert_eq!(decoded_comparison.historical_selection, None);
    assert!(decoded_comparison.legend.is_empty());
    assert_eq!(decoded_comparison.validate(), Ok(()));

    let mut legacy_viewport_json = serde_json::to_value(ViewportReadModel::unloaded("legacy.usda"))
        .expect("serialize unloaded viewport read model");
    legacy_viewport_json
        .as_object_mut()
        .expect("viewport read model must serialize as object")
        .remove("comparison_presentation");
    let decoded_viewport: ViewportReadModel = serde_json::from_value(legacy_viewport_json)
        .expect("deserialize legacy viewport read model");
    assert_eq!(decoded_viewport.comparison_presentation, None);
}

#[test]
fn server_capabilities_advertises_comparison_for_codec_and_decodes_legacy_payload() {
    let default_caps = ServerCapabilities::default();
    assert!(!default_caps.supports_comparison_presentation);

    let codec_caps = ServerCapabilities::for_codec(CodecId::H264);
    assert!(codec_caps.supports_comparison_presentation);
    assert!(codec_caps.supports_interaction_state);

    let mut payload =
        serde_json::to_value(default_caps).expect("serialize default server capabilities");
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
