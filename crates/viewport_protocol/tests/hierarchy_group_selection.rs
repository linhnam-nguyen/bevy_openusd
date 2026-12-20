use viewport_protocol::{
    HierarchyGroupSelectionIntent, HierarchyNodeId, HierarchySource, ViewportCommand,
};

fn group_command(id: &str) -> ViewportCommand {
    ViewportCommand::SelectHierarchyGroup {
        intent: HierarchyGroupSelectionIntent {
            source: HierarchySource::BimClassification,
            node_id: HierarchyNodeId::new(id),
            hierarchy_revision: 12,
            selection_revision: 5,
            mode: viewport_protocol::HierarchyGroupSelectionMode::All,
            additive: true,
            frame: false,
        },
    }
}

#[test]
fn group_intent_round_trips_without_fabricated_physical_anchors() {
    let command = group_command("classification:group");
    command.validate().expect("valid group identity");
    let encoded = serde_json::to_string(&command).expect("serialize intent");
    let decoded: ViewportCommand = serde_json::from_str(&encoded).expect("deserialize intent");
    assert_eq!(decoded, command);
    assert!(group_command("").validate().is_err());
    assert!(group_command("\0").validate().is_err());
}

#[test]
fn logical_hover_round_trip_preserves_the_original_surface_hit() {
    use viewport_protocol::viewport::interaction::InteractionReadModel;
    use viewport_protocol::{HierarchyGroupHover, HierarchyGroupHoverAvailability};

    // Legacy messages do not contain the optional logical hover field.
    let legacy = serde_json::json!({
        "session": null,
        "token": 1,
        "stamp": {
            "stage_generation": 1, "scene_revision": 2, "hierarchy_revision": 3,
            "stream_generation": 4, "camera_revision": 5,
            "selection_revision": 6, "gesture_revision": 7
        },
        "raw_hit": null, "resolved_hover": null,
        "active_tool": null, "available_actions": [], "context": null
    });
    let mut model: InteractionReadModel = serde_json::from_value(legacy).expect("legacy message");
    assert!(model.logical_hover.is_none());
    use viewport_protocol::viewport::interaction::GeometricHit;
    model.raw_hit = Some(GeometricHit {
        anchor: viewport_protocol::SceneAnchor::active_session("/Leaf"),
        world_point: [1.0, 2.0, 3.0],
    });
    for availability in [
        HierarchyGroupHoverAvailability::Available,
        HierarchyGroupHoverAvailability::Unavailable,
    ] {
        model.logical_hover = Some(HierarchyGroupHover {
            source: HierarchySource::BimClassification,
            node_id: HierarchyNodeId::new("classification:group"),
            availability,
        });
        let encoded = serde_json::to_string(&model).expect("encode logical focus");
        let decoded: InteractionReadModel =
            serde_json::from_str(&encoded).expect("decode logical focus");
        assert_eq!(decoded, model);
        assert!(decoded.resolved_hover.is_none());
        assert_eq!(
            decoded.raw_hit.as_ref().expect("raw hit").world_point,
            [1.0, 2.0, 3.0]
        );
    }
}

#[test]
fn group_search_eligibility_is_explicit_and_legacy_results_are_ineligible() {
    use viewport_protocol::HierarchySearchMatch;
    let mut value = serde_json::json!({
        "node_id": "classification:group",
        "name": "Walls", "breadcrumb": "/Walls", "anchor": null,
        "parent_anchor": null, "visible": true, "visibility": "visible",
        "has_children": true, "reveal_pages": []
    });
    let legacy: HierarchySearchMatch =
        serde_json::from_value(value.clone()).expect("legacy result");
    assert!(!legacy.selectable_group);
    value["selectable_group"] = serde_json::json!(true);
    let qualified: HierarchySearchMatch = serde_json::from_value(value).expect("provider result");
    assert!(qualified.selectable_group);
    assert!(qualified.anchor.is_none());
}

#[test]
fn sparse_group_coverage_never_claims_an_unqualified_row_is_unselected() {
    use viewport_protocol::{HierarchyGroupCoverage, HierarchyGroupCoverageSnapshot};
    let known = HierarchyNodeId::new("classification:known");
    let missing = HierarchyNodeId::new("classification:missing");
    let mut snapshot = HierarchyGroupCoverageSnapshot {
        source: HierarchySource::BimClassification,
        hierarchy_revision: 10,
        selection_revision: 2,
        complete: false,
        groups: [(known.clone(), HierarchyGroupCoverage::Partial)].into(),
    };
    assert_eq!(snapshot.coverage(&known), HierarchyGroupCoverage::Partial);
    assert_eq!(
        snapshot.coverage(&missing),
        HierarchyGroupCoverage::Unavailable
    );
    snapshot.complete = true;
    let encoded = serde_json::to_string(&snapshot).unwrap();
    let decoded: HierarchyGroupCoverageSnapshot = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, snapshot);
    assert_eq!(decoded.coverage(&missing), HierarchyGroupCoverage::None);
}

#[test]
fn group_frame_is_opt_in_and_cannot_toggle_members() {
    let mut command = group_command("group");
    let ViewportCommand::SelectHierarchyGroup { intent } = &mut command else {
        unreachable!()
    };
    intent.frame = true;
    assert!(command.validate().is_err());
    let ViewportCommand::SelectHierarchyGroup { intent } = &mut command else {
        unreachable!()
    };
    intent.additive = false;
    command.validate().unwrap();
    let mut wire = serde_json::to_value(&command).unwrap();
    let payload = wire.get_mut("payload").unwrap().get_mut("intent").unwrap();
    payload.as_object_mut().unwrap().remove("frame");
    let ViewportCommand::SelectHierarchyGroup { intent } = serde_json::from_value(wire).unwrap()
    else {
        unreachable!()
    };
    assert!(!intent.frame);
}

#[test]
fn hierarchy_selection_mode_round_trip_and_legacy_default() {
    use viewport_protocol::HierarchyGroupSelectionMode;
    let ViewportCommand::SelectHierarchyGroup { mut intent } = group_command("group") else {
        panic!("expected hierarchy selection intent");
    };
    let mut legacy = serde_json::to_value(&intent).unwrap();
    legacy.as_object_mut().unwrap().remove("mode");
    let decoded: HierarchyGroupSelectionIntent = serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.mode, HierarchyGroupSelectionMode::All);
    intent.mode = HierarchyGroupSelectionMode::Visible;
    assert!(
        ViewportCommand::SelectHierarchyGroup {
            intent: intent.clone()
        }
        .validate()
        .is_err()
    );
    intent.additive = false;
    let command = ViewportCommand::SelectHierarchyGroup {
        intent: intent.clone(),
    };
    assert!(command.validate().is_ok());
    assert_eq!(
        serde_json::from_str::<ViewportCommand>(&serde_json::to_string(&command).unwrap()).unwrap(),
        command
    );
    intent.frame = true;
    assert!(
        ViewportCommand::SelectHierarchyGroup { intent }
            .validate()
            .is_err()
    );
}
