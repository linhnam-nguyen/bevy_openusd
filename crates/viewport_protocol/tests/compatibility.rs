use viewport_protocol::{
    PROTOCOL_VERSION, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
    ViewportEventEnvelope, ViewportWireMessage, decode_json_line, encode_json_line,
};

#[test]
fn viewport_command_fixture_uses_the_current_json_shape() {
    let message = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "fixture-command",
        ViewportCommand::RequestSnapshot,
    ));
    let line = encode_json_line(&message).unwrap();

    assert_eq!(
        line,
        "{\"type\":\"command\",\"payload\":{\"protocol_version\":14,\"request_id\":\"fixture-command\",\"command\":{\"kind\":\"request_snapshot\"}}}\n"
    );
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn viewport_event_fixture_uses_the_current_json_shape() {
    let message = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        None,
        ViewportEvent::Ready {
            protocol_version: PROTOCOL_VERSION,
        },
    ));
    let line = encode_json_line(&message).unwrap();

    assert_eq!(
        line,
        "{\"type\":\"event\",\"payload\":{\"protocol_version\":14,\"request_id\":null,\"event\":{\"kind\":\"ready\",\"payload\":{\"protocol_version\":14}}}}\n"
    );
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn explicit_bim_catalogue_request_round_trips_through_json() {
    let message = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "catalogue-request",
        ViewportCommand::RequestBimClassificationFieldCatalogue {
            known_revision: Some(17),
        },
    ));
    let line = encode_json_line(&message).unwrap();

    assert!(line.contains("request_bim_classification_field_catalogue"));
    assert!(line.contains("\"known_revision\":17"));
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn hierarchy_visibility_intent_and_authoritative_event_round_trip() {
    let node_id = viewport_protocol::HierarchyNodeId::new("bim-group-windows");
    let command = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "visibility-command",
        ViewportCommand::SetHierarchyNodeVisibility {
            source: viewport_protocol::HierarchySource::BimClassification,
            node_id: node_id.clone(),
            visible: false,
        },
    ));
    assert_eq!(
        decode_json_line(&encode_json_line(&command).unwrap()).unwrap(),
        command
    );

    let event = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("visibility-command".into()),
        ViewportEvent::HierarchyVisibilityChanged {
            source: viewport_protocol::HierarchySource::BimClassification,
            target: node_id.clone(),
            visibility: viewport_protocol::HierarchyVisibilityState::Mixed,
            ancestors: vec![viewport_protocol::HierarchyNodeVisibility {
                node_id,
                visibility: viewport_protocol::HierarchyVisibilityState::Hidden,
            }],
        },
    ));
    assert_eq!(
        decode_json_line(&encode_json_line(&event).unwrap()).unwrap(),
        event
    );
}

#[test]
fn hierarchy_search_result_preserves_typed_visibility_on_wire() {
    let message = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("search-mixed".into()),
        ViewportEvent::HierarchySearchResults {
            source: viewport_protocol::HierarchySource::BimClassification,
            query: "fenêtres".to_owned(),
            offset: 0,
            total: 1,
            matches: vec![viewport_protocol::HierarchySearchMatch {
                node_id: viewport_protocol::HierarchyNodeId::new("bim-group-windows"),
                name: "Fenêtres".to_owned(),
                breadcrumb: "Fenêtres".to_owned(),
                anchor: None,
                parent_anchor: None,
                visible: true,
                visibility: viewport_protocol::HierarchyVisibilityState::Mixed,
                has_children: true,
                selectable_group: false,
                movable_import_root: false,
                reveal_pages: Vec::new(),
            }],
            has_more: false,
        },
    ));
    let line = encode_json_line(&message).unwrap();

    assert!(line.contains("\"visibility\":\"mixed\""));
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn selection_delta_event_round_trips_through_the_v11_wire_shape() {
    let target = viewport_protocol::SceneAnchor::active_session("/World/Cube");
    let message = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("selection-delta".into()),
        ViewportEvent::SelectionDeltaApplied {
            revision: 3,
            added: vec![target.clone()],
            removed: Vec::new(),
            primary: Some(target),
            count: 1,
        },
    ));
    let line = encode_json_line(&message).unwrap();

    assert!(line.contains("selection_delta_applied"));
    assert!(line.contains("\"revision\":3"));
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn ground_grid_origin_command_round_trips_through_json() {
    let message = ViewportWireMessage::Command(ViewportCommandEnvelope::new(
        "grid-origin",
        ViewportCommand::SetGroundGridOrigin {
            origin: viewport_protocol::GroundGridOrigin::WorldOrigin,
        },
    ));
    let line = encode_json_line(&message).unwrap();

    assert!(line.contains("set_ground_grid_origin"));
    assert!(line.contains("world_origin"));
    assert_eq!(decode_json_line(&line).unwrap(), message);
}

#[test]
fn standard_views_use_the_complete_snake_case_wire_vocabulary() {
    for (view, expected) in [
        (viewport_protocol::StandardView::Front, "front"),
        (viewport_protocol::StandardView::Back, "back"),
        (viewport_protocol::StandardView::Left, "left"),
        (viewport_protocol::StandardView::Right, "right"),
        (viewport_protocol::StandardView::Top, "top"),
        (viewport_protocol::StandardView::Bottom, "bottom"),
    ] {
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            format!("\"{expected}\"")
        );
        let command = ViewportCommand::SetStandardView { view };
        let decoded: ViewportCommand =
            serde_json::from_value(serde_json::to_value(command).unwrap()).unwrap();
        assert_eq!(decoded, ViewportCommand::SetStandardView { view });
    }
}

#[test]
fn a_version_two_command_envelope_is_rejected_by_the_current_contract() {
    let mut envelope = ViewportCommandEnvelope::new("legacy", ViewportCommand::RequestSnapshot);
    envelope.protocol_version = 2;
    assert!(matches!(
        envelope.validate(),
        Err(
            viewport_protocol::ProtocolValidationError::UnsupportedProtocolVersion {
                received: 2,
                expected: 14,
            }
        )
    ));
}

#[test]
fn previous_protocol_version_is_rejected_after_hierarchy_wire_bump() {
    let mut envelope = ViewportCommandEnvelope::new("legacy-v5", ViewportCommand::RequestSnapshot);
    envelope.protocol_version = 5;
    assert!(matches!(
        envelope.validate(),
        Err(
            viewport_protocol::ProtocolValidationError::UnsupportedProtocolVersion {
                received: 5,
                expected: 14,
            }
        )
    ));
}

#[test]
fn nonfinite_camera_orientation_is_not_constructible_for_public_projection() {
    assert!(
        viewport_protocol::CameraOrientationReadModel::from_rotation_xyzw([
            f32::NAN,
            0.0,
            0.0,
            1.0,
        ])
        .is_none()
    );
}

#[test]
fn unchunked_selection_events_preserve_exact_wire_representation() {
    let target = viewport_protocol::SceneAnchor::active_session("/World/Wall_A");

    let changed = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("sel-changed".into()),
        ViewportEvent::SelectionChanged {
            selection: viewport_protocol::SelectionReadModel {
                targets: vec![target.clone()],
                primary: Some(target.clone()),
            },
        },
    ));
    let changed_line = encode_json_line(&changed).unwrap();
    assert_eq!(
        changed_line,
        "{\"type\":\"event\",\"payload\":{\"protocol_version\":14,\"request_id\":\"sel-changed\",\"event\":{\"kind\":\"selection_changed\",\"payload\":{\"selection\":{\"targets\":[{\"session_id\":null,\"prim_path\":\"/World/Wall_A\",\"instance_context\":null}],\"primary\":{\"session_id\":null,\"prim_path\":\"/World/Wall_A\",\"instance_context\":null}}}}}}\n"
    );
    assert_eq!(decode_json_line(&changed_line).unwrap(), changed);

    let delta = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("sel-delta".into()),
        ViewportEvent::SelectionDeltaApplied {
            revision: 4,
            added: vec![target.clone()],
            removed: Vec::new(),
            primary: Some(target),
            count: 1,
        },
    ));
    let delta_line = encode_json_line(&delta).unwrap();
    assert_eq!(
        delta_line,
        "{\"type\":\"event\",\"payload\":{\"protocol_version\":14,\"request_id\":\"sel-delta\",\"event\":{\"kind\":\"selection_delta_applied\",\"payload\":{\"revision\":4,\"added\":[{\"session_id\":null,\"prim_path\":\"/World/Wall_A\",\"instance_context\":null}],\"removed\":[],\"primary\":{\"session_id\":null,\"prim_path\":\"/World/Wall_A\",\"instance_context\":null},\"count\":1}}}}\n"
    );
    assert_eq!(decode_json_line(&delta_line).unwrap(), delta);
}

#[test]
fn selection_chunk_round_trips_and_enforces_strict_validation() {
    use viewport_protocol::{
        AssembledSelection, MAX_SELECTION_CHUNKS, MAX_SELECTION_TARGETS, SceneAnchor,
        SelectionChunk, SelectionChunkAssembler, SelectionChunkKind,
    };

    let a = SceneAnchor::active_session("/World/Mesh_A");
    let b = SceneAnchor::active_session("/World/Mesh_B");

    let delta_chunk_0 = SelectionChunk {
        transfer_id: "sel-r2-s10".to_owned(),
        kind: SelectionChunkKind::Delta,
        revision: Some(2),
        chunk_index: 0,
        chunk_count: 2,
        added: vec![a.clone()],
        removed: Vec::new(),
        primary: Some(b.clone()),
        count: 2,
    };
    let delta_chunk_1 = SelectionChunk {
        transfer_id: "sel-r2-s10".to_owned(),
        kind: SelectionChunkKind::Delta,
        revision: Some(2),
        chunk_index: 1,
        chunk_count: 2,
        added: vec![b.clone()],
        removed: Vec::new(),
        primary: None,
        count: 2,
    };

    let wire = ViewportWireMessage::Event(ViewportEventEnvelope::new(
        Some("chunk-req".into()),
        ViewportEvent::SelectionChunk {
            chunk: delta_chunk_0.clone(),
        },
    ));
    let line = encode_json_line(&wire).unwrap();
    assert!(line.contains("\"kind\":\"selection_chunk\""));
    assert!(line.contains("\"kind\":\"delta\""));
    assert!(!line.contains("\"removed\""));
    assert_eq!(decode_json_line(&line).unwrap(), wire);

    let compact_clear = SelectionChunk {
        transfer_id: "sel-r3-s12".to_owned(),
        kind: SelectionChunkKind::Replace,
        revision: Some(3),
        chunk_index: 0,
        chunk_count: 1,
        added: Vec::new(),
        removed: Vec::new(),
        primary: None,
        count: 0,
    };
    compact_clear
        .validate()
        .expect("single-chunk compact clear must validate");

    let mut invalid_cases = vec![
        SelectionChunk {
            chunk_count: 0,
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            chunk_count: MAX_SELECTION_CHUNKS + 1,
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            chunk_index: 2,
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            transfer_id: "   ".to_owned(),
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            kind: SelectionChunkKind::Replace,
            removed: vec![a.clone()],
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            kind: SelectionChunkKind::Delta,
            revision: None,
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            primary: Some(b.clone()),
            ..delta_chunk_1.clone()
        },
        SelectionChunk {
            primary: Some(a.clone()),
            ..compact_clear.clone()
        },
        SelectionChunk {
            added: vec![SceneAnchor::active_session("RelativePath")],
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            added: vec![a.clone(), a.clone()],
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            added: vec![a.clone()],
            removed: vec![a.clone()],
            ..delta_chunk_0.clone()
        },
        SelectionChunk {
            added: Vec::new(),
            removed: Vec::new(),
            ..delta_chunk_1.clone()
        },
        SelectionChunk {
            count: (MAX_SELECTION_TARGETS as u32) + 1,
            ..delta_chunk_0.clone()
        },
    ];
    for invalid in invalid_cases.drain(..) {
        assert!(
            invalid.validate().is_err(),
            "malformed selection chunk must fail validation: {invalid:?}"
        );
    }

    let mut assembler = SelectionChunkAssembler::default();
    assert!(
        assembler.push(delta_chunk_1.clone()).is_err(),
        "orphan non-zero chunk without active transfer must be rejected"
    );
    assert_eq!(assembler.push(delta_chunk_0.clone()).unwrap(), None);
    let assembled = assembler
        .push(delta_chunk_1)
        .unwrap()
        .expect("final chunk completes transfer");
    assert_eq!(
        assembled,
        AssembledSelection::Delta {
            revision: 2,
            added: vec![a.clone(), b.clone()],
            removed: Vec::new(),
            primary: Some(b.clone()),
            count: 2,
        }
    );

    // Rapid replacement at chunk 0 discards an earlier incomplete transfer.
    assert_eq!(assembler.push(delta_chunk_0).unwrap(), None);
    let replacement = assembler
        .push(compact_clear)
        .unwrap()
        .expect("single-chunk replacement completes immediately");
    assert_eq!(
        replacement,
        AssembledSelection::Replace {
            revision: Some(3),
            selection: viewport_protocol::SelectionReadModel::default(),
        }
    );

    // Cross-chunk duplicate in Replace fails closed on final chunk.
    let dup_0 = SelectionChunk {
        transfer_id: "sel-dup".to_owned(),
        kind: SelectionChunkKind::Replace,
        revision: None,
        chunk_index: 0,
        chunk_count: 2,
        added: vec![a.clone()],
        removed: Vec::new(),
        primary: Some(a.clone()),
        count: 2,
    };
    let dup_1 = SelectionChunk {
        chunk_index: 1,
        primary: None,
        ..dup_0.clone()
    };
    assert_eq!(assembler.push(dup_0).unwrap(), None);
    assert!(assembler.push(dup_1).is_err());
}
