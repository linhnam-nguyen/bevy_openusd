use viewport_protocol::viewport::interaction::{
    ActiveInteractionTool, InteractionReadModel, InteractionStamp, InteractionToolKind,
};
use viewport_protocol::{
    HierarchyNodeId, HierarchyNodeReadModel, HierarchySearchMatch, HierarchyVisibilityState,
    ImportRepositionPivotMode, ImportRepositionReadModel, ImportRepositionSubMode,
    PrimNodeReadModel, SceneAnchor, SceneSearchMatch, ViewportCommand, ViewportCommandEnvelope,
};

#[test]
fn import_reposition_commands_round_trip_and_validate() {
    let target = SceneAnchor::active_session("/SceneRoot/Member_1234");
    let commands = vec![
        ViewportCommand::BeginImportReposition {
            target: target.clone(),
        },
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [1.5, -2.25, 0.5],
            rotation_z_deg: 45.0,
        },
        ViewportCommand::SetImportRepositionPivotMode {
            mode: ImportRepositionPivotMode::Custom,
        },
        ViewportCommand::SetImportRepositionSubMode {
            sub_mode: ImportRepositionSubMode::SnapToVertex,
        },
        ViewportCommand::SetImportRepositionSnapIncrements { enabled: true },
        ViewportCommand::ResetImportReposition,
        ViewportCommand::ApplyImportReposition,
        ViewportCommand::CancelImportReposition,
    ];

    for (idx, command) in commands.into_iter().enumerate() {
        let envelope = ViewportCommandEnvelope::new(format!("req-{idx}"), command);
        envelope.validate().expect("valid command envelope");
        let encoded = serde_json::to_string(&envelope).expect("encode command");
        let decoded: ViewportCommandEnvelope =
            serde_json::from_str(&encoded).expect("decode command");
        assert_eq!(decoded, envelope);
    }

    // Non-finite numeric transform inputs must fail validation.
    let nan_cmd = ViewportCommandEnvelope::new(
        "req-nan",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [f64::NAN, 0.0, 0.0],
            rotation_z_deg: 0.0,
        },
    );
    assert!(nan_cmd.validate().is_err());

    let inf_rot = ViewportCommandEnvelope::new(
        "req-inf",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [0.0, 0.0, 0.0],
            rotation_z_deg: f64::INFINITY,
        },
    );
    assert!(inf_rot.validate().is_err());
}

#[test]
fn import_reposition_read_model_and_backwards_compatible_defaults() {
    let model = ImportRepositionReadModel {
        target: SceneAnchor::active_session("/SceneRoot/Member_abcd"),
        tool_token: 42,
        delta_project: [2.5, -1.0, 0.25],
        rotation_z_deg: -15.0,
        linear_unit: "m".to_owned(),
        meters_per_unit: 1.0,
        stage_up_axis: "Y".to_owned(),
        coordinate_convention: "right_handed_z_up".to_owned(),
        pivot_mode: ImportRepositionPivotMode::Custom,
        pivot_world: [12.0, 0.5, -8.0],
        sub_mode: ImportRepositionSubMode::PickPivot,
        snap_increments: true,
        snap_linear_step: 0.50,
        snap_angle_step_deg: 15.0,
        hover_snap_world: Some([12.5, 0.5, -8.0]),
        has_verified_original_placement: true,
        has_pending_changes: true,
        differs_from_original: true,
    };
    model.validate().expect("valid reposition read model");

    let interaction = InteractionReadModel {
        session: None,
        token: 7,
        stamp: InteractionStamp {
            stage_generation: 1,
            scene_revision: 2,
            hierarchy_revision: 3,
            stream_generation: 0,
            camera_revision: 4,
            selection_revision: 5,
            gesture_revision: 6,
        },
        raw_hit: None,
        resolved_hover: None,
        logical_hover: None,
        group_coverage: None,
        active_tool: Some(ActiveInteractionTool {
            token: 42,
            kind: InteractionToolKind::ImportReposition,
        }),
        crop: Default::default(),
        import_reposition: Some(model.clone()),
        available_actions: vec!["tool.cancel".to_owned()],
        context: None,
    };
    let json = serde_json::to_string(&interaction).expect("serialize interaction");
    let round_trip: InteractionReadModel =
        serde_json::from_str(&json).expect("deserialize interaction");
    assert_eq!(round_trip, interaction);

    // Backwards-compatible deserialization omitting movable_import_root & import_reposition.
    let legacy_prim_json = serde_json::json!({
        "anchor": { "prim_path": "/SceneRoot/Member_1" },
        "parent": null,
        "label": "Member_1",
        "visible": true,
        "has_children": true
    });
    let prim: PrimNodeReadModel =
        serde_json::from_value(legacy_prim_json).expect("legacy prim json");
    assert!(!prim.movable_import_root);

    let legacy_node_json = serde_json::json!({
        "id": "prim:/SceneRoot/Member_1:single",
        "parent_id": null,
        "kind": "object",
        "selectable": true,
        "name": "Member_1",
        "breadcrumb": "/SceneRoot/Member_1",
        "anchor": { "prim_path": "/SceneRoot/Member_1" },
        "parent_anchor": null,
        "visible": true,
        "visibility": "visible",
        "has_children": true
    });
    let node: HierarchyNodeReadModel =
        serde_json::from_value(legacy_node_json).expect("legacy node json");
    assert!(!node.movable_import_root);

    let legacy_match_json = serde_json::json!({
        "node_id": "prim:/SceneRoot/Member_1:single",
        "name": "Member_1",
        "breadcrumb": "/SceneRoot/Member_1",
        "anchor": { "prim_path": "/SceneRoot/Member_1" },
        "parent_anchor": null,
        "visible": true,
        "visibility": "visible",
        "has_children": true,
        "reveal_pages": []
    });
    let search_match: HierarchySearchMatch =
        serde_json::from_value(legacy_match_json).expect("legacy search match");
    assert!(!search_match.movable_import_root);

    let legacy_scene_match_json = serde_json::json!({
        "anchor": { "prim_path": "/SceneRoot/Member_1" },
        "parent": null,
        "label": "Member_1",
        "breadcrumb": "/SceneRoot/Member_1",
        "visible": true,
        "has_children": true,
        "reveal_pages": []
    });
    let scene_match: SceneSearchMatch =
        serde_json::from_value(legacy_scene_match_json).expect("legacy scene match");
    assert!(!scene_match.movable_import_root);
    let _ = (
        HierarchyNodeId::new("ok"),
        HierarchyVisibilityState::Visible,
    );
}
