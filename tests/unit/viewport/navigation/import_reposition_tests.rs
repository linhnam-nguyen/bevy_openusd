use std::fs;

use bevy::math::{DMat4, DQuat, DVec3};
use bevy::prelude::*;
use bevy_glacial::gizmo::GizmoMode;
use openusd::{usd::Stage, vt::Value};
use tempfile::tempdir;
use usd_bevy::LiveStage;
use usd_bevy::live::{current_transform_matrix, stage_root_transform_f64};
use usd_project::{
    ModelId, SceneId, SceneMember, SceneMemberId, SceneMemberTarget, ScenePlacementTransform,
};
use viewport_protocol::{
    ClassificationLevel, ClassificationRecipe, HierarchySource, ImportRepositionPivotMode,
    ImportRepositionSubMode, SceneAnchor, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
};

use super::gizmo::import_reposition_gizmo_modes;
use super::math::{COORDINATE_CONVENTION_Z_UP, project_meters_to_world, world_to_project_meters};
use super::{ImportRepositionSession, ImportRepositionState};
use crate::api::{ViewportBridgePlugin, ViewportCommandInbox, ViewportEventOutbox};
use crate::project::scene::authoring::{author_scene_atomic_with_members, scene_member_path};
use crate::project::scene::members::placement::read_root_layer_original_placement;
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::interaction::InteractionState;
use crate::viewport::navigation::section_box::SectionBoxState;
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, SceneAnchorIndex, SelectedPrim,
};
use crate::viewport::stage::{Spawned, StageHandle, StageInfo};

#[test]
fn right_handed_z_up_coordinate_mapping_and_vertical_yaw_on_z_up_and_y_up_stages() {
    // Basis check: (+X_w, -Z_w, +Y_w) is right-handed with det = +1.
    let ex = world_to_project_meters(DVec3::X);
    let ey = world_to_project_meters(-DVec3::Z);
    let ez = world_to_project_meters(DVec3::Y);
    assert_eq!(ex, DVec3::X);
    assert_eq!(ey, DVec3::Y);
    assert_eq!(ez, DVec3::Z);
    assert!((ex.cross(ey).dot(ez) - 1.0).abs() < 1e-12);

    let sample = DVec3::new(12.5, -3.25, 7.75);
    assert!((project_meters_to_world(world_to_project_meters(sample)) - sample).length() < 1e-12);

    // Case 1: Z-up stage in millimetres (e.g., CAD/Revit source coordinates).
    let z_stage = Stage::builder()
        .in_memory("z-up-mm.usda")
        .expect("z-up stage");
    z_stage
        .set_stage_metadata("upAxis", Value::Token("Z".into()))
        .expect("set upAxis Z");
    z_stage
        .set_stage_metadata("metersPerUnit", Value::Double(0.001))
        .expect("set metersPerUnit");
    z_stage
        .define_prim("/SceneRoot/Member_z")
        .expect("define z member");
    let mut z_session = ImportRepositionSession::from_stage(
        &z_stage,
        SceneAnchor::active_session("/SceneRoot/Member_z"),
        1,
    )
    .expect("z session");
    let z_rm = z_session.read_model();
    assert_eq!(z_rm.stage_up_axis, "Z");
    assert_eq!(z_rm.linear_unit, "mm");
    assert!((z_rm.meters_per_unit - 0.001).abs() < 1e-12);
    assert!((z_rm.snap_linear_step - 500.0).abs() < 1e-9);
    assert_eq!(z_rm.coordinate_convention, COORDINATE_CONVENTION_Z_UP);

    // Move +1000 mm along project +Z (vertical up) and rotate +90 deg around vertical Z.
    assert!(z_session.set_transform_project([0.0, 0.0, 1000.0], 90.0));
    let z_world = z_session.current_world();
    // +1000 mm = +1.0 m along Bevy world +Y (vertical up).
    assert!((z_world.w_axis.truncate() - DVec3::new(0.0, 1.0, 0.0)).length() < 1e-12);
    // In Z-up USD local space, +1000 mm vertical is +1000 along USD +Z!
    let z_local = z_session.current_local();
    assert!((z_local.w_axis.truncate() - DVec3::new(0.0, 0.0, 1000.0)).length() < 1e-9);
    // Vertical yaw rotates a horizontal world vector (+X_w -> -Z_w), never tilting +Y_w!
    let rotated_world_x = z_world.transform_vector3(DVec3::X);
    let stage_root = stage_root_transform_f64(&z_stage);
    let initial_world_x = stage_root.transform_vector3(DVec3::X);
    let expected_world_x = DQuat::from_rotation_y(90.0_f64.to_radians()) * initial_world_x;
    assert!((rotated_world_x - expected_world_x).length() < 1e-12);

    // Case 2: Genuinely Y-up stage in metres.
    let y_stage = Stage::builder()
        .in_memory("y-up-m.usda")
        .expect("y-up stage");
    y_stage
        .set_stage_metadata("upAxis", Value::Token("Y".into()))
        .expect("set upAxis Y");
    y_stage
        .set_stage_metadata("metersPerUnit", Value::Double(1.0))
        .expect("set metersPerUnit");
    y_stage
        .define_prim("/SceneRoot/Member_y")
        .expect("define y member");
    let mut y_session = ImportRepositionSession::from_stage(
        &y_stage,
        SceneAnchor::active_session("/SceneRoot/Member_y"),
        2,
    )
    .expect("y session");
    let y_rm = y_session.read_model();
    assert_eq!(y_rm.stage_up_axis, "Y");
    assert_eq!(y_rm.linear_unit, "m");
    assert!((y_rm.meters_per_unit - 1.0).abs() < 1e-12);
    assert!((y_rm.snap_linear_step - 0.5).abs() < 1e-12);

    // +90 deg Z rotation on a Y-up stage MUST still rotate horizontally around
    // vertical-up (+Y_w), NEVER rolling around renderer Z!
    assert!(y_session.set_transform_project([2.0, 3.0, 4.0], 90.0));
    let y_world = y_session.current_world();
    assert!((y_world.w_axis.truncate() - DVec3::new(2.0, 4.0, -3.0)).length() < 1e-12);
    // World +Y remains strictly vertical (+Y_w); world +X turns to -Z_w.
    assert!((y_world.transform_vector3(DVec3::Y) - DVec3::Y).length() < 1e-12);
    assert!((y_world.transform_vector3(DVec3::X) - (-DVec3::Z)).length() < 1e-12);
}

#[test]
fn gizmo_modes_restrict_to_translation_and_vertical_yaw_only() {
    let modes = import_reposition_gizmo_modes();
    assert!(modes.contains(GizmoMode::TranslateX));
    assert!(modes.contains(GizmoMode::TranslateY));
    assert!(modes.contains(GizmoMode::TranslateZ));
    assert!(modes.contains(GizmoMode::TranslateXY));
    assert!(modes.contains(GizmoMode::TranslateXZ));
    assert!(modes.contains(GizmoMode::TranslateYZ));
    assert!(modes.contains(GizmoMode::RotateY));

    assert!(!modes.contains(GizmoMode::RotateX));
    assert!(!modes.contains(GizmoMode::RotateZ));
    assert!(!modes.contains(GizmoMode::RotateView));
    assert!(!modes.contains(GizmoMode::Arcball));
    for scale_mode in GizmoMode::all_scale() {
        assert!(!modes.contains(scale_mode));
    }
}

#[test]
fn zero_jump_pivot_switch_after_partial_drag_and_z_rotation() {
    let start_local = DMat4::from_scale_rotation_translation(
        DVec3::new(1.5, 1.5, 1.5),
        DQuat::from_rotation_y(0.35),
        DVec3::new(100_000.123456, 42.987654, -250_000.654321),
    );
    let mut session = ImportRepositionSession::new(
        SceneAnchor::active_session("/SceneRoot/Member_large"),
        10,
        DMat4::IDENTITY,
        start_local,
        Some(start_local),
        1.0,
        "Y".to_owned(),
    )
    .expect("session");

    // Apply partial translation + partial Z rotation first.
    assert!(session.set_transform_project([14.25, -8.75, 2.5], 37.5));
    let before_pick = session.current_world();
    let sample_local_vertex = DVec3::new(4.2, 1.8, -3.1);
    let sample_world_before = before_pick.transform_point3(sample_local_vertex);

    // Switch Origin -> Custom pivot at a picked world vertex.
    let picked_vertex = before_pick.transform_point3(DVec3::new(-2.0, 0.5, 6.0));
    assert!(session.set_custom_pivot_world(picked_vertex));
    let after_pick = session.current_world();
    let sample_world_after_pick = after_pick.transform_point3(sample_local_vertex);
    assert!(
        (sample_world_after_pick - sample_world_before).length() < 1e-10,
        "picking custom pivot after partial drag and yaw caused geometry jump"
    );
    assert!((session.pivot_world() - picked_vertex).length() < 1e-10);

    // Rotate another +22.5 deg around the custom pivot and check pivot stays pinned!
    session.begin_drag_snapshot();
    assert!(session.apply_gizmo_rotation(DVec3::Y, -22.5_f64.to_radians()));
    session.end_drag_snapshot();
    let after_custom_rot = session.current_world();
    let pivot_after_rot =
        after_custom_rot.transform_point3(before_pick.inverse().transform_point3(picked_vertex));
    assert!((pivot_after_rot - picked_vertex).length() < 1e-9);
    assert!((session.rotation_z_deg() - 60.0).abs() < 1e-9);

    // Switch Custom -> Model origin with ZERO jump!
    let before_origin = session.current_world();
    let sample_before_origin = before_origin.transform_point3(sample_local_vertex);
    session.set_pivot_mode_origin();
    let after_origin = session.current_world();
    let sample_after_origin = after_origin.transform_point3(sample_local_vertex);
    assert!(
        (sample_after_origin - sample_before_origin).length() < 1e-10,
        "returning pivot to model origin caused geometry jump"
    );
    assert_eq!(session.pivot_mode, ImportRepositionPivotMode::Origin);
}

#[test]
fn exact_f64_point_to_point_vertex_snap_after_partial_drag_and_z_rotation() {
    let start_local = DMat4::from_translation(DVec3::new(100_000.0, 0.0, -50_000.0));
    let mut session = ImportRepositionSession::new(
        SceneAnchor::active_session("/SceneRoot/Member_snap"),
        11,
        DMat4::IDENTITY,
        start_local,
        Some(start_local),
        1.0,
        "Y".to_owned(),
    )
    .expect("session");

    assert!(session.set_transform_project([3.5, -2.0, 1.25], 45.0));
    let source_local_corner = DVec3::new(2.0, 0.0, -1.5);
    let source_world_corner = session
        .current_world()
        .transform_point3(source_local_corner);
    assert!(session.set_custom_pivot_world(source_world_corner));

    let target_world_vertex = DVec3::new(100_018.875, 4.125, -49_982.375);
    assert!(session.snap_pivot_to_world(target_world_vertex));

    let snapped_corner = session
        .current_world()
        .transform_point3(source_local_corner);
    assert!(
        (snapped_corner - target_world_vertex).length() < 1e-9,
        "active pivot must land exact on target vertex: got {snapped_corner}, want {target_world_vertex}"
    );
    assert!(
        (session.rotation_z_deg() - 45.0).abs() < 1e-9,
        "point-to-point snap must preserve current Z° rotation"
    );
    assert_eq!(session.sub_mode, ImportRepositionSubMode::Manipulate);
}

#[test]
fn reset_to_original_and_legacy_reset_offset_semantics() {
    let original = DMat4::from_scale_rotation_translation(
        DVec3::ONE,
        DQuat::from_rotation_y(15.0_f64.to_radians()),
        DVec3::new(20.0, 1.5, -10.0),
    );
    let saved_moved = DMat4::from_scale_rotation_translation(
        DVec3::ONE,
        DQuat::from_rotation_y(45.0_f64.to_radians()),
        DVec3::new(28.0, 3.5, -14.0),
    );

    // Verified nonzero original placement: Reset previews exact original.
    let mut verified = ImportRepositionSession::new(
        SceneAnchor::active_session("/SceneRoot/Member_verified"),
        12,
        DMat4::IDENTITY,
        saved_moved,
        Some(original),
        1.0,
        "Y".to_owned(),
    )
    .expect("verified session");
    assert!(verified.read_model().has_verified_original_placement);
    assert!(!verified.has_pending_changes());
    assert!(verified.differs_from_original());

    verified.reset_preview();
    assert!(verified.has_pending_changes());
    assert!(!verified.differs_from_original());
    for (got, want) in verified
        .current_local()
        .to_cols_array()
        .iter()
        .zip(original.to_cols_array().iter())
    {
        assert!((got - want).abs() < 1e-12);
    }

    // Legacy member without usdhub:originalPlacement: Reset restores session start,
    // NEVER assuming identity/zero.
    let mut legacy = ImportRepositionSession::new(
        SceneAnchor::active_session("/SceneRoot/Member_legacy"),
        13,
        DMat4::IDENTITY,
        saved_moved,
        None,
        1.0,
        "Y".to_owned(),
    )
    .expect("legacy session");
    assert!(!legacy.read_model().has_verified_original_placement);
    assert!(!legacy.differs_from_original());
    assert!(legacy.set_transform_project([5.0, -3.0, 1.0], 20.0));
    assert!(legacy.has_pending_changes());

    legacy.reset_preview();
    assert!(!legacy.has_pending_changes());
    for (got, want) in legacy
        .current_local()
        .to_cols_array()
        .iter()
        .zip(saved_moved.to_cols_array().iter())
    {
        assert!((got - want).abs() < 1e-12);
    }
}

fn build_composed_project_scene() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    SceneMember,
    SceneMember,
) {
    let dir = tempdir().expect("tempdir");
    let scene_id = SceneId::new_v4();
    let model_id = ModelId::new_v4();
    let wrapper = crate::project::models::wrapper::model_wrapper_path(dir.path(), model_id);
    fs::create_dir_all(wrapper.parent().expect("wrapper parent")).expect("create wrapper dir");
    fs::write(
        &wrapper,
        format!(
            "#usda 1.0\n(\n    defaultPrim = \"ModelRoot\"\n)\ndef Xform \"ModelRoot\" (\n    customData = {{\n        string \"usdhub:modelId\" = \"{model_id}\"\n    }}\n)\n{{\n    def Xform \"Source\"\n    {{\n        def Xform \"Root_1\"\n        {{\n            def Cube \"Body\" {{}}\n        }}\n        def Xform \"Root_2\"\n        {{\n            def Cube \"Pipe\" {{}}\n        }}\n    }}\n}}\n"
        ),
    )
    .expect("write model wrapper");

    let member_a = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: Some("MEC".to_owned()),
        transform: ScenePlacementTransform::from_translation([10.0, 2.0, -5.0]),
    };
    let member_b = SceneMember {
        id: SceneMemberId::new_v4(),
        target: SceneMemberTarget::Model(model_id),
        name: Some("MEC_Sibling".to_owned()),
        transform: ScenePlacementTransform::from_translation([40.0, 0.0, 12.0]),
    };

    let scene_path = author_scene_atomic_with_members(
        dir.path(),
        scene_id,
        &[member_a.clone(), member_b.clone()],
    )
    .expect("author composed scene");
    (dir, scene_path, wrapper, member_a, member_b)
}

fn build_reposition_test_app(scene_path: &std::path::Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(ViewportBridgePlugin);
    app.init_resource::<InteractionState>();
    app.init_resource::<ImportRepositionState>();
    app.init_resource::<SectionBoxState>();
    app.init_resource::<ViewportNavigationInput>();
    app.init_resource::<crate::viewport::stage::ReloadRequest>();
    app.init_resource::<crate::viewport::stage::LoaderTuning>();
    app.init_resource::<crate::viewport::stage::StageInfo>();
    app.init_resource::<Spawned>();
    app.init_resource::<SelectedPrim>();
    app.init_resource::<crate::viewport::navigation::camera::CameraMount>();
    app.init_resource::<crate::viewport::navigation::camera::CameraOrientationState>();
    app.init_resource::<crate::viewport::navigation::camera::FlyTo>();
    app.init_resource::<crate::animation::UsdStageTime>();
    app.init_resource::<crate::viewport::rendering::scene::visualization::DisplayToggles>();
    app.init_resource::<crate::physics::PhysicsActive>();
    app.init_resource::<crate::viewport::rendering::sampling::SamplingCoordinatorState>();
    app.init_resource::<crate::viewport::rendering::sampling::DlssCapability>();
    app.init_resource::<crate::viewport::rendering::sampling::DlssCameraActivation>();
    app.init_resource::<usd_bevy::PendingStageChanges>();
    app.init_resource::<usd_bevy::PathStore>();
    app.init_resource::<usd_bevy::PrimEntities>();

    let live = LiveStage::open_document(scene_path).expect("open LiveStage");
    let semantic_config = usd_semantic::SemanticConfig::default();
    let semantic_snapshot = usd_semantic::extract_stage(
        &live.stage,
        usd_model::SnapshotSource::Working {
            session: "test".to_owned(),
            live_revision: 1,
        },
        &semantic_config,
    )
    .expect("extract semantic stage");
    let logical =
        crate::cache::scene::hierarchy::build_logical_hierarchy_from_stage(&live.stage, None)
            .expect("build logical hierarchy");
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    app.world_mut().resource_mut::<StageInfo>().path = scene_path.to_string_lossy().into_owned();
    app.world_mut().insert_resource(StageHandle {
        path: scene_path.to_path_buf(),
        error: None,
    });
    app.world_mut().resource_mut::<Spawned>().0 = true;

    let projection = {
        let mut index = app.world_mut().resource_mut::<SceneAnchorIndex>();
        index.install_canonical_logical_hierarchy(logical, 1, &live, None)
    };
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() = projection;
    app.world_mut().insert_non_send(live);

    app.world_mut().insert_resource(
        crate::semantic::viewport::SemanticSyncState::from_cached_read_model(
            semantic_config,
            Some(semantic_snapshot),
            1,
        ),
    );
    app
}

fn push_cmd(app: &mut App, id: &str, command: ViewportCommand) {
    let env = ViewportCommandEnvelope::new(id, command);
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push_trusted_local(env)
        .expect("push command");
}

fn drain_events(app: &mut App) -> Vec<ViewportEvent> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    std::iter::from_fn(|| outbox.pop())
        .map(|env| env.event)
        .collect()
}

#[test]
fn end_to_end_reposition_lifecycle_noop_single_undo_redo_save_sibling_isolation_and_classified_cancel()
 {
    let (_dir, scene_path, wrapper_path, member_a, member_b) = build_composed_project_scene();
    let wrapper_bytes_before = fs::read(&wrapper_path).expect("read model wrapper before");
    let path_a = scene_member_path(member_a.id);
    let path_b = scene_member_path(member_b.id);
    let anchor_a = SceneAnchor::active_session(&path_a);
    let anchor_b = SceneAnchor::active_session(&path_b);
    let child_anchor = SceneAnchor::active_session(format!("{path_a}/Source/Root_1/Body"));

    let mut app = build_reposition_test_app(&scene_path);

    // 1. Prim hierarchy marks ONLY direct Member_* roots as movable_import_root.
    {
        let projection = app.world().resource::<CurrentHierarchyProjection>();
        assert_eq!(projection.source(), HierarchySource::Prim);
        let snap = projection.snapshot();
        let node_a = snap
            .nodes
            .iter()
            .find(|n| n.anchor.as_ref() == Some(&anchor_a))
            .expect("Member_A row");
        let node_b = snap
            .nodes
            .iter()
            .find(|n| n.anchor.as_ref() == Some(&anchor_b))
            .expect("Member_B row");
        let node_child = snap
            .nodes
            .iter()
            .find(|n| n.anchor.as_ref() == Some(&child_anchor))
            .expect("child row");
        let node_root = snap
            .nodes
            .iter()
            .find(|n| {
                n.anchor
                    .as_ref()
                    .is_some_and(|a| a.prim_path == "/SceneRoot")
            })
            .expect("SceneRoot row");
        assert!(node_a.movable_import_root);
        assert!(node_b.movable_import_root);
        assert!(!node_child.movable_import_root);
        assert!(!node_root.movable_import_root);
    }

    // 2. Reject ineligible descendants and /SceneRoot.
    push_cmd(
        &mut app,
        "rej-child",
        ViewportCommand::BeginImportReposition {
            target: child_anchor.clone(),
        },
    );
    push_cmd(
        &mut app,
        "rej-root",
        ViewportCommand::BeginImportReposition {
            target: SceneAnchor::active_session("/SceneRoot"),
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert!(events.iter().any(|ev| matches!(ev, ViewportEvent::CommandRejected { request_id, .. } if request_id == "rej-child")));
    assert!(events.iter().any(|ev| matches!(ev, ViewportEvent::CommandRejected { request_id, .. } if request_id == "rej-root")));
    assert!(!app.world().resource::<ImportRepositionState>().is_active());

    // 3. No-op Apply closes cleanly with 0 undo entries and is_dirty == false.
    push_cmd(
        &mut app,
        "noop-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    app.update();
    assert!(app.world().resource::<ImportRepositionState>().is_active());
    assert_eq!(
        app.world()
            .resource::<InteractionState>()
            .import_reposition_active(),
        true
    );
    push_cmd(
        &mut app,
        "noop-apply",
        ViewportCommand::ApplyImportReposition,
    );
    app.update();
    let noop_events = drain_events(&mut app);
    assert!(!app.world().resource::<ImportRepositionState>().is_active());
    assert!(
        !noop_events
            .iter()
            .any(|ev| matches!(ev, ViewportEvent::EditorCommandCompleted { .. })),
        "no-op Apply must not emit an editor mutation or undo entry"
    );
    assert!(
        !crate::api::owner_document_is_dirty(app.world()),
        "no-op Apply must not dirty the owner document"
    );

    // 4. Switching Prim -> Classified mid-Move immediately cancels preview without auto-apply,
    //    hides movable_import_root everywhere, rejects BeginImportReposition in Classified mode,
    //    and returning to Prim does NOT reopen a stale Move session.
    push_cmd(
        &mut app,
        "cls-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "cls-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [7.0, -3.0, 1.0],
            rotation_z_deg: 25.0,
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert!(
        app.world()
            .resource::<ImportRepositionState>()
            .read_model()
            .expect("active move")
            .has_pending_changes
    );

    let recipe = ClassificationRecipe {
        levels: vec![ClassificationLevel::new(
            "category",
            viewport_protocol::BimFieldKey::Category,
        )],
    };
    push_cmd(
        &mut app,
        "switch-cls",
        ViewportCommand::SetHierarchySource {
            source: HierarchySource::BimClassification,
            classification_recipe: Some(recipe),
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert!(
        !app.world().resource::<ImportRepositionState>().is_active(),
        "Prim -> Classified must immediately cancel active Move"
    );
    assert!(
        !app.world()
            .resource::<InteractionState>()
            .import_reposition_active()
    );
    assert_eq!(
        app.world()
            .resource::<CurrentHierarchyProjection>()
            .source(),
        HierarchySource::BimClassification
    );
    assert!(
        app.world()
            .resource::<CurrentHierarchyProjection>()
            .snapshot()
            .nodes
            .iter()
            .all(|node| !node.movable_import_root),
        "Classified hierarchy must NEVER mark any row as movable_import_root"
    );
    // Confirm USD was NOT auto-applied on Prim -> Classified switch.
    {
        let live = app.world().non_send::<LiveStage>();
        let current = current_transform_matrix(&live.stage, &path_a).expect("Member_A transform");
        assert_eq!(current.0, member_a.transform.0);
    }
    // Reject BeginImportReposition while in Classified mode.
    push_cmd(
        &mut app,
        "rej-cls-move",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert!(events.iter().any(|ev| matches!(ev, ViewportEvent::CommandRejected { request_id, .. } if request_id == "rej-cls-move")));

    // Return to Prim: must NOT resume stale Move session.
    push_cmd(
        &mut app,
        "switch-prim",
        ViewportCommand::SetHierarchySource {
            source: HierarchySource::Prim,
            classification_recipe: None,
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert!(!app.world().resource::<ImportRepositionState>().is_active());

    // 5. Real Apply: mixed preview -> single atomic Undo entry, sibling & ModelRoot untouched,
    //    usdhub:originalPlacement preserved, Undo/Redo/Save round-trip exact f64.
    let before_b = {
        let live = app.world().non_send::<LiveStage>();
        current_transform_matrix(&live.stage, &path_b).expect("Member_B before")
    };
    push_cmd(
        &mut app,
        "real-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "real-edit-1",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [4.5, -1.25, 0.75],
            rotation_z_deg: 30.0,
        },
    );
    push_cmd(
        &mut app,
        "real-edit-2",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [6.125, -2.5, 1.5],
            rotation_z_deg: 90.0,
        },
    );
    push_cmd(
        &mut app,
        "real-apply",
        ViewportCommand::ApplyImportReposition,
    );
    app.update();
    let apply_events = drain_events(&mut app);
    assert!(!app.world().resource::<ImportRepositionState>().is_active());
    assert!(apply_events.iter().any(|ev| matches!(
        ev,
        ViewportEvent::EditorCommandCompleted { state, .. } if state.can_undo && state.is_dirty
    )));

    let applied_a = {
        let live = app.world().non_send::<LiveStage>();
        let m_a = current_transform_matrix(&live.stage, &path_a).expect("Member_A after apply");
        let m_b = current_transform_matrix(&live.stage, &path_b).expect("Member_B after apply");
        assert_eq!(
            m_b.0, before_b.0,
            "sibling Member_B must remain bit-for-bit untouched"
        );
        assert_eq!(
            read_root_layer_original_placement(&live.stage, &path_a).expect("original placement"),
            Some(member_a.transform),
            "usdhub:originalPlacement must remain preserved after Apply"
        );
        m_a
    };
    assert_eq!(
        fs::read(&wrapper_path).expect("read model wrapper after"),
        wrapper_bytes_before,
        "referenced ModelRoot source asset must remain bit-for-bit untouched"
    );

    // Single Undo restores exact M_start (even after multiple preview edits!).
    push_cmd(&mut app, "undo-1", ViewportCommand::UndoEditor);
    app.update();
    let undo_events = drain_events(&mut app);
    assert!(
        undo_events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::EditorCommandCompleted { state, .. } if !state.can_undo && state.can_redo
        )),
        "multiple preview edits must commit as ONE atomic undo entry"
    );
    {
        let live = app.world().non_send::<LiveStage>();
        let after_undo = current_transform_matrix(&live.stage, &path_a).expect("after undo");
        for (got, want) in after_undo.0.iter().zip(member_a.transform.0.iter()) {
            assert!((got - want).abs() < 1e-12);
        }
    }

    // Single Redo reapplies exact applied_a.
    push_cmd(&mut app, "redo-1", ViewportCommand::RedoEditor);
    app.update();
    let redo_events = drain_events(&mut app);
    assert!(redo_events.iter().any(|ev| matches!(
        ev,
        ViewportEvent::EditorCommandCompleted { state, .. } if state.can_undo && !state.can_redo
    )));
    {
        let live = app.world().non_send::<LiveStage>();
        let after_redo = current_transform_matrix(&live.stage, &path_a).expect("after redo");
        for (got, want) in after_redo.0.iter().zip(applied_a.0.iter()) {
            assert!((got - want).abs() < 1e-12);
        }
    }

    // SaveStage persists exact f64 matrix4d and usdhub:originalPlacement across reopen.
    push_cmd(&mut app, "save-1", ViewportCommand::SaveStage);
    app.update();
    let save_events = drain_events(&mut app);
    assert!(save_events.iter().any(|ev| matches!(
        ev,
        ViewportEvent::EditorCommandCompleted { state, .. } if !state.is_dirty
    )));
    let reopened = Stage::open(scene_path.to_string_lossy().as_ref()).expect("reopen saved scene");
    let reopened_a = current_transform_matrix(&reopened, &path_a).expect("reopened Member_A");
    for (got, want) in reopened_a.0.iter().zip(applied_a.0.iter()) {
        assert!((got - want).abs() < 1e-12);
    }
    assert_eq!(
        read_root_layer_original_placement(&reopened, &path_a).expect("reopened original"),
        Some(member_a.transform)
    );
}

#[test]
fn cancel_and_reset_commands_preserve_prior_unsaved_edits_and_are_preview_only() {
    let (_dir, scene_path, _wrapper_path, member_a, _member_b) = build_composed_project_scene();
    let path_a = scene_member_path(member_a.id);
    let anchor_a = SceneAnchor::active_session(&path_a);
    let mut app = build_reposition_test_app(&scene_path);

    // Move #1: Apply an unsaved offset -> leaves member at M_1 with is_dirty == true.
    push_cmd(
        &mut app,
        "m1-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "m1-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [5.0, -2.0, 1.0],
            rotation_z_deg: 30.0,
        },
    );
    push_cmd(&mut app, "m1-apply", ViewportCommand::ApplyImportReposition);
    app.update();
    let _ = drain_events(&mut app);
    assert!(crate::api::owner_document_is_dirty(app.world()));
    let moved_m1 = {
        let live = app.world().non_send::<LiveStage>();
        current_transform_matrix(&live.stage, &path_a).expect("Member_A after Move #1")
    };
    assert_ne!(moved_m1.0, member_a.transform.0);

    // Move #2: Move further, trigger ResetImportReposition (preview-only!), then Cancel.
    push_cmd(
        &mut app,
        "m2-begin",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    push_cmd(
        &mut app,
        "m2-move",
        ViewportCommand::SetImportRepositionTransform {
            delta_project: [3.0, 4.0, 0.0],
            rotation_z_deg: 15.0,
        },
    );
    push_cmd(&mut app, "m2-reset", ViewportCommand::ResetImportReposition);
    app.update();
    let reset_events = drain_events(&mut app);
    assert!(
        !reset_events
            .iter()
            .any(|ev| matches!(ev, ViewportEvent::EditorCommandCompleted { .. })),
        "ResetImportReposition must be preview-only and never commit to USD or Undo"
    );
    {
        let state = app.world().resource::<ImportRepositionState>();
        let rm = state.read_model().expect("active Move after Reset");
        assert!(rm.has_pending_changes);
        assert!(!rm.differs_from_original);
        // USD stage MUST still hold the pre-session unsaved matrix M_1!
        let live = app.world().non_send::<LiveStage>();
        let staged = current_transform_matrix(&live.stage, &path_a).expect("staged during preview");
        assert_eq!(staged.0, moved_m1.0);
    }

    push_cmd(
        &mut app,
        "m2-cancel",
        ViewportCommand::CancelImportReposition,
    );
    app.update();
    let cancel_events = drain_events(&mut app);
    assert!(!app.world().resource::<ImportRepositionState>().is_active());
    assert!(
        !cancel_events
            .iter()
            .any(|ev| matches!(ev, ViewportEvent::EditorCommandCompleted { .. })),
        "CancelImportReposition must not create an editor command or undo entry"
    );
    assert!(
        crate::api::owner_document_is_dirty(app.world()),
        "CancelImportReposition must preserve prior unsaved dirty state"
    );
    {
        let live = app.world().non_send::<LiveStage>();
        let after_cancel = current_transform_matrix(&live.stage, &path_a).expect("after cancel");
        assert_eq!(
            after_cancel.0, moved_m1.0,
            "CancelImportReposition must restore exact pre-session unsaved placement M_1"
        );
    }

    // Move #3: ResetImportReposition + ApplyImportReposition commits exact original placement.
    push_cmd(
        &mut app,
        "m3-begin",
        ViewportCommand::BeginImportReposition { target: anchor_a },
    );
    push_cmd(&mut app, "m3-reset", ViewportCommand::ResetImportReposition);
    push_cmd(&mut app, "m3-apply", ViewportCommand::ApplyImportReposition);
    app.update();
    let _ = drain_events(&mut app);
    {
        let live = app.world().non_send::<LiveStage>();
        let restored = current_transform_matrix(&live.stage, &path_a).expect("after reset apply");
        for (got, want) in restored.0.iter().zip(member_a.transform.0.iter()) {
            assert!((got - want).abs() < 1e-12);
        }
        assert_eq!(
            read_root_layer_original_placement(&live.stage, &path_a).expect("original metadata"),
            Some(member_a.transform)
        );
    }
}

#[test]
fn gizmo_options_saved_and_restored_across_import_reposition_session() {
    use super::gizmo::{ImportRepositionGizmoTarget, sync_import_reposition_gizmo};
    use bevy_glacial::gizmo::{
        Color32, GizmoHotkeys, GizmoOptions, GizmoOrientation, GizmoVisuals,
    };

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .init_resource::<ImportRepositionState>()
        .init_resource::<InteractionState>()
        .init_resource::<StageInfo>()
        .init_resource::<Spawned>()
        .add_systems(Update, sync_import_reposition_gizmo);
    app.world_mut().resource_mut::<Spawned>().0 = true;

    let sentinel_color = Color32::from_rgb(12, 34, 56);
    let initial_hotkeys = GizmoHotkeys::default();
    let initial_options = GizmoOptions {
        gizmo_modes: GizmoMode::all(),
        gizmo_orientation: GizmoOrientation::Local,
        visuals: GizmoVisuals {
            x_color: sentinel_color,
            ..Default::default()
        },
        snapping: false,
        snap_distance: 2.25,
        snap_angle: 0.42,
        mode_override: Some(GizmoMode::ScaleX),
        hotkeys: Some(initial_hotkeys),
        ..Default::default()
    };
    app.insert_resource(initial_options);

    // Millimetre stage (`0.001`) with snap_increments = true:
    // `snap_linear_step` is 500.0 mm, so Bevy world `snap_distance` MUST be 0.50 m!
    let mut session = ImportRepositionSession::new(
        SceneAnchor::active_session("/SceneRoot/Member_mm"),
        1,
        DMat4::IDENTITY,
        DMat4::from_translation(DVec3::new(3.0, 1.0, -2.0)),
        None,
        0.001,
        "Z".to_owned(),
    )
    .expect("mm session");
    session.snap_increments = true;
    app.world_mut()
        .resource_mut::<ImportRepositionState>()
        .begin(session, None, None);

    app.update();
    {
        let opts = app.world().resource::<GizmoOptions>();
        assert_eq!(opts.gizmo_modes, import_reposition_gizmo_modes());
        assert_eq!(opts.gizmo_orientation, GizmoOrientation::Global);
        assert!(opts.snapping);
        assert!(
            (opts.snap_distance - 0.50).abs() < 1e-6,
            "world snap_distance must convert 500 mm -> 0.50 m, got {}",
            opts.snap_distance
        );
        assert!((opts.snap_angle - 15.0_f32.to_radians()).abs() < 1e-6);
        assert_eq!(opts.mode_override, None);
        assert!(opts.hotkeys.is_none());
    }
    let mut gizmo_query = app
        .world_mut()
        .query_filtered::<Entity, With<ImportRepositionGizmoTarget>>();
    assert_eq!(gizmo_query.iter(app.world()).count(), 1);

    // Entering PickPivot hides the transient gizmo entity cleanly.
    app.world_mut()
        .resource_mut::<ImportRepositionState>()
        .session_mut()
        .expect("session")
        .sub_mode = ImportRepositionSubMode::PickPivot;
    app.update();
    assert_eq!(gizmo_query.iter(app.world()).count(), 0);

    // Ending Move restores every saved GizmoOptions field bit-for-bit.
    let _ = app
        .world_mut()
        .resource_mut::<ImportRepositionState>()
        .take_session();
    app.update();
    assert_eq!(gizmo_query.iter(app.world()).count(), 0);
    {
        let opts = app.world().resource::<GizmoOptions>();
        assert_eq!(opts.gizmo_modes, GizmoMode::all());
        assert_eq!(opts.gizmo_orientation, GizmoOrientation::Local);
        assert_eq!(opts.visuals.x_color, sentinel_color);
        assert!(!opts.snapping);
        assert_eq!(opts.snap_distance, 2.25);
        assert_eq!(opts.snap_angle, 0.42);
        assert_eq!(opts.mode_override, Some(GizmoMode::ScaleX));
        let restored_hotkeys = opts.hotkeys.expect("hotkeys restored");
        assert_eq!(restored_hotkeys.enable_snapping, Some(KeyCode::ControlLeft));
        assert_eq!(restored_hotkeys.toggle_scale, Some(KeyCode::KeyS));
    }
}

#[test]
fn raycast_snap_vertex_respects_scope_clipping_and_residual_affine() {
    use super::picking::{
        SceneTransformQuery, SnapMeshQuery, VertexSnapScope, raycast_snap_vertex,
    };
    use crate::viewport::navigation::section_box::SectionBoxClipPlanes;
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::RenderTargetInfo;
    use bevy::camera::primitives::Aabb;
    use bevy::ecs::hierarchy::ChildOf;
    use bevy::math::{Affine3A, Mat3A, Vec3A};
    use bevy::mesh::{Indices, PrimitiveTopology};
    use bevy::picking::mesh_picking::ray_cast::MeshRayCast;
    use bevy::transform::TransformPlugin;
    use usd_bevy::UsdPrimRef;
    use usd_bevy::route::xform::UsdResidualAffine;

    #[derive(Resource, Default)]
    struct SnapProbe {
        scope: Option<VertexSnapScope>,
        target_path: String,
        member_anchor: Option<(Entity, DMat4)>,
        result: Option<DVec3>,
    }

    fn run_probe(
        mut probe: ResMut<SnapProbe>,
        cameras: Query<(&Camera, &GlobalTransform), With<Camera3d>>,
        section: Res<SectionBoxState>,
        scene: Res<SceneAnchorIndex>,
        mut mesh_ray_cast: MeshRayCast,
        meshes: Res<Assets<Mesh>>,
        mesh_query: SnapMeshQuery,
        prim_refs: Query<&UsdPrimRef>,
        transforms: SceneTransformQuery,
        parents: Query<&ChildOf>,
    ) {
        let Some(scope) = probe.scope.take() else {
            return;
        };
        let (camera, cam_global) = cameras.single().expect("single camera");
        probe.result = raycast_snap_vertex(
            camera,
            cam_global,
            Vec2::new(400.0, 300.0),
            scope,
            &probe.target_path,
            probe.member_anchor,
            Some(&section),
            None,
            None,
            &scene,
            &mut mesh_ray_cast,
            &meshes,
            &mesh_query,
            &prim_refs,
            &transforms,
            &parents,
        );
    }

    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default(), TransformPlugin))
        .init_asset::<Mesh>()
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<SectionBoxState>()
        .init_resource::<SnapProbe>()
        .add_systems(Update, run_probe);

    // Camera at (0, 0, 10) looking straight down -Z toward origin.
    let mut camera = Camera::default();
    let projection = Projection::Perspective(PerspectiveProjection::default());
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let cam_transform = Transform::from_xyz(0.0, 0.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        camera,
        projection,
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    // Moving Member_A root + child mesh with a non-trivial UsdResidualAffine shear (+2.0*y into x).
    let mut moving_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    moving_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    moving_mesh.insert_indices(Indices::U32(vec![0, 1, 2]));
    let moving_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(moving_mesh);

    let member_root = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/SceneRoot/Member_A"),
            Transform::from_xyz(0.0, 0.0, 2.0),
            GlobalTransform::from(Transform::from_xyz(0.0, 0.0, 2.0)),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let residual_affine = Affine3A {
        matrix3: Mat3A::from_cols(
            Vec3A::new(1.0, 0.0, 0.0),
            Vec3A::new(2.0, 1.0, 0.0),
            Vec3A::new(0.0, 0.0, 1.0),
        ),
        translation: Vec3A::new(0.25, 0.0, 0.0),
    };
    let moving_child_global = GlobalTransform::from(
        Affine3A::from_translation(Vec3::new(0.0, 0.0, 2.0)) * residual_affine,
    );
    let moving_child = app
        .world_mut()
        .spawn((
            ChildOf(member_root),
            UsdPrimRef::new("/SceneRoot/Member_A/Body"),
            Mesh3d(moving_handle),
            Transform::IDENTITY,
            UsdResidualAffine(residual_affine),
            moving_child_global,
            Aabb::from_min_max(Vec3::new(-2.0, -1.0, -1.0), Vec3::new(4.0, 2.0, 1.0)),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
            ViewVisibility::VISIBLE,
        ))
        .id();

    // Sibling Member_B mesh: front triangle at z = +1.0 (faces +Z) AND rear triangle at z = -1.0
    // (wound backwards to prove two-sided interior face snapping behind a Section cut plane!).
    let mut sibling_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    sibling_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            // Front triangle at z = +1.0
            [-2.0, -2.0, 1.0],
            [2.0, -2.0, 1.0],
            [0.0, 2.0, 1.0],
            // Rear interior triangle at z = -1.0 (reversed winding)
            [-2.0, -2.0, -1.0],
            [0.0, 2.0, -1.0],
            [2.0, -2.0, -1.0],
        ],
    );
    sibling_mesh.insert_indices(Indices::U32(vec![0, 1, 2, 3, 4, 5]));
    let sibling_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(sibling_mesh);
    let sibling_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/SceneRoot/Member_B/Wall"),
            Mesh3d(sibling_handle),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(Vec3::new(-3.0, -3.0, -2.0), Vec3::new(3.0, 3.0, 2.0)),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
            ViewVisibility::VISIBLE,
        ))
        .id();

    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (
                SceneAnchor::active_session("/SceneRoot/Member_A/Body"),
                moving_child,
            ),
            (
                SceneAnchor::active_session("/SceneRoot/Member_B/Wall"),
                sibling_entity,
            ),
        ]);

    let exact_member_world = DMat4::from_translation(DVec3::new(0.0, 0.0, 2.0));

    // 1. MovingSubtree hits Member_A child and preserves UsdResidualAffine exact f64 world position!
    // Center ray hits around (0, 0, 2); transformed vertices are (-0.75, 0, 2), (1.25, 0, 2), (2.25, 1, 2).
    // Nearest vertex to (0, 0, 2) is (-0.75, 0, 2) (NOT un-sheared (-1, 0, 2)!).
    {
        let mut probe = app.world_mut().resource_mut::<SnapProbe>();
        probe.scope = Some(VertexSnapScope::MovingSubtree);
        probe.target_path = "/SceneRoot/Member_A".to_owned();
        probe.member_anchor = Some((member_root, exact_member_world));
    }
    app.update();
    let moving_hit = app
        .world()
        .resource::<SnapProbe>()
        .result
        .expect("moving subtree snap hit");
    assert!(
        (moving_hit - DVec3::new(-0.75, 0.0, 2.0)).length() < 1e-6,
        "expected residual-affine vertex (-0.75, 0, 2), got {moving_hit}"
    );

    // 2. OtherSceneObjects ignores Member_A (at z = 2) and hits Member_B front face (at z = +1).
    {
        let mut probe = app.world_mut().resource_mut::<SnapProbe>();
        probe.scope = Some(VertexSnapScope::OtherSceneObjects);
        probe.target_path = "/SceneRoot/Member_A".to_owned();
        probe.member_anchor = Some((member_root, exact_member_world));
    }
    app.update();
    let sibling_unclipped = app
        .world()
        .resource::<SnapProbe>()
        .result
        .expect("sibling unclipped snap hit");
    assert!(
        (sibling_unclipped.z - 1.0).abs() < 1e-6,
        "unclipped OtherSceneObjects should hit Member_B front face at z = 1, got {sibling_unclipped}"
    );

    // 3. Active SectionBox clipping z > 0.0 cuts Member_B's front face and exposes rear interior face at z = -1.0!
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = true;
        section.visible = true;
        // Single plane -z + 0.0 >= 0 keeps z <= 0.0 (remaining planes trivially satisfied).
        section.clip_planes = SectionBoxClipPlanes {
            planes: [
                Vec4::new(0.0, 0.0, -1.0, 0.0),
                Vec4::new(0.0, 0.0, 0.0, 1.0),
                Vec4::new(0.0, 0.0, 0.0, 1.0),
                Vec4::new(0.0, 0.0, 0.0, 1.0),
                Vec4::new(0.0, 0.0, 0.0, 1.0),
                Vec4::new(0.0, 0.0, 0.0, 1.0),
            ],
        };
    }
    {
        let mut probe = app.world_mut().resource_mut::<SnapProbe>();
        probe.scope = Some(VertexSnapScope::OtherSceneObjects);
        probe.target_path = "/SceneRoot/Member_A".to_owned();
        probe.member_anchor = Some((member_root, exact_member_world));
    }
    app.update();
    let sibling_clipped_interior = app
        .world()
        .resource::<SnapProbe>()
        .result
        .expect("clipped interior rear face must snap cleanly");
    assert!(
        (sibling_clipped_interior.z - (-1.0)).abs() < 1e-6,
        "clipped OtherSceneObjects must bypass clipped z=+1 face and snap to rear vertex at z=-1, got {sibling_clipped_interior}"
    );

    // 4. SectionBox clipping z > -5.0 clips ALL of Member_B -> returns None.
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.clip_planes.planes[0] = Vec4::new(0.0, 0.0, -1.0, -5.0);
    }
    {
        let mut probe = app.world_mut().resource_mut::<SnapProbe>();
        probe.scope = Some(VertexSnapScope::OtherSceneObjects);
        probe.target_path = "/SceneRoot/Member_A".to_owned();
        probe.member_anchor = Some((member_root, exact_member_world));
    }
    app.update();
    assert!(
        app.world().resource::<SnapProbe>().result.is_none(),
        "completely clipped target mesh must return None"
    );
}

#[test]
fn camera_navigation_coexists_with_idle_move_and_ordered_escape_exits_cleanly() {
    use crate::viewport::navigation::input::{HostUiInputCapture, NavigationMotion};
    use crate::viewport::navigation::interaction::prepare_interaction;
    use crate::viewport::navigation::selection::{HoveredTarget, PointClick, SelectedTargets};
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::RenderTargetInfo;
    use bevy::window::PrimaryWindow;
    use bevy_glacial::gizmo::{GizmoCamera, GizmoOptions};
    use viewport_protocol::PointerButtons;

    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<Mesh>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<InteractionState>()
        .init_resource::<ImportRepositionState>()
        .init_resource::<SectionBoxState>()
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<SelectedTargets>()
        .init_resource::<HoveredTarget>()
        .init_resource::<PointClick>()
        .init_resource::<StageInfo>()
        .init_resource::<Spawned>()
        .init_resource::<GizmoOptions>()
        .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
        .init_resource::<HostUiInputCapture>()
        .add_systems(Update, prepare_interaction);

    app.world_mut().resource_mut::<Spawned>().0 = true;
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 1;
    app.world_mut().spawn((Window::default(), PrimaryWindow));
    let mut camera = Camera::default();
    let projection = Projection::Perspective(PerspectiveProjection::default());
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1280, 720),
        scale_factor: 1.0,
    });
    let cam_transform = Transform::from_xyz(0.0, 4.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        GizmoCamera,
        camera,
        projection,
        cam_transform,
        GlobalTransform::from(cam_transform),
    ));

    // Begin an active ImportReposition lease with ordered camera input enabled.
    let nav_anchor = SceneAnchor::active_session("/SceneRoot/Member_nav");
    let nav_entity = app.world_mut().spawn(Transform::IDENTITY).id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entity(nav_anchor.clone(), nav_entity);
    let session = ImportRepositionSession::new(
        nav_anchor,
        1,
        DMat4::IDENTITY,
        DMat4::IDENTITY,
        None,
        1.0,
        "Y".to_owned(),
    )
    .expect("nav session");
    app.world_mut()
        .resource_mut::<ImportRepositionState>()
        .begin(session, None, None);
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.enable_ordered_camera();
        input.focused = true;
        input.viewport_size = Vec2::new(1280.0, 720.0);
        input.pointer_position = Some(Vec2::new(640.0, 360.0));
    }
    app.world_mut()
        .resource_scope::<InteractionState, _>(|world, mut interaction| {
            let input = world.resource::<ViewportNavigationInput>();
            let origin = input.command_origin().clone();
            let stream = input.generation;
            assert!(
                interaction
                    .begin_import_reposition(Some(input), &origin, 1, stream)
                    .is_some()
            );
        });

    // 1. Wheel zoom coexists with idle ImportReposition while ordinary picking stays blocked.
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .record_ordered_scroll(Vec2::new(0.0, 2.0));
    app.update();
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        assert!(input.camera_navigation_admitted());
        assert!(!input.pick_admitted());
        let sample = input.take_camera_sample();
        assert_eq!(sample.wheel, Vec2::new(0.0, 2.0));
    }
    assert!(app.world().resource::<ImportRepositionState>().is_active());

    // 2. Middle-mouse pan coexists with idle ImportReposition.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.pointer_position = Some(Vec2::new(640.0, 360.0));
        input.record_button_state(PointerButtons {
            primary: false,
            secondary: false,
            auxiliary: true,
        });
        input.pointer_position = Some(Vec2::new(680.0, 350.0));
        input.record_ordered_position(Some(Vec2::new(680.0, 350.0)));
    }
    app.update();
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        let sample = input.take_camera_sample();
        assert_eq!(sample.motion, NavigationMotion::Pan);
        assert_eq!(sample.delta, Vec2::new(40.0, -10.0));
        input.record_button_state(PointerButtons::default());
    }

    // 3. LMB + RMB orbit chord coexists with idle ImportReposition.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.pointer_position = Some(Vec2::new(680.0, 350.0));
        input.record_button_state(PointerButtons {
            primary: true,
            secondary: true,
            auxiliary: false,
        });
        input.pointer_position = Some(Vec2::new(710.0, 370.0));
        input.record_ordered_position(Some(Vec2::new(710.0, 370.0)));
    }
    app.update();
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        let sample = input.take_camera_sample();
        assert_eq!(sample.motion, NavigationMotion::Orbit);
        assert_eq!(sample.delta, Vec2::new(30.0, 20.0));
        input.record_button_state(PointerButtons::default());
    }

    // 4. Ordered Escape exits PickPivot first (never swallowed by prefix pruning),
    //    and a second ordered Escape cancels Move cleanly.
    app.world_mut()
        .resource_mut::<ImportRepositionState>()
        .session_mut()
        .expect("active session")
        .sub_mode = ImportRepositionSubMode::PickPivot;
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .cancel_gesture();
    app.update();
    assert!(
        app.world().resource::<ImportRepositionState>().is_active(),
        "first Escape in PickPivot must only return to Manipulate"
    );
    assert_eq!(
        app.world()
            .resource::<ImportRepositionState>()
            .session()
            .expect("still active")
            .sub_mode,
        ImportRepositionSubMode::Manipulate
    );

    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .cancel_gesture();
    app.update();
    assert!(
        !app.world().resource::<ImportRepositionState>().is_active(),
        "second Escape in Manipulate must cancel ImportReposition"
    );
    assert!(
        !app.world()
            .resource::<InteractionState>()
            .import_reposition_active()
    );
}

#[test]
fn begin_import_reposition_cancels_active_section_and_alignment_leases_and_rejects_finish_tool() {
    use crate::viewport::navigation::interaction::ToolScope;
    use viewport_protocol::viewport::interaction::{
        InteractionActionId, InteractionRequest, InteractionStamp,
    };

    let (_dir, scene_path, _wrapper_path, member_a, _member_b) = build_composed_project_scene();
    let path_a = scene_member_path(member_a.id);
    let anchor_a = SceneAnchor::active_session(&path_a);
    let mut app = build_reposition_test_app(&scene_path);

    // 1. Activate an Alignment lease, then BeginImportReposition replaces Alignment cleanly.
    app.world_mut()
        .resource_scope::<InteractionState, _>(|world, mut interaction| {
            let input = world.resource::<ViewportNavigationInput>();
            let origin = input.command_origin().clone();
            let stream = input.generation;
            let scope = ToolScope {
                stage: 1,
                scene: 0,
                selection: 0,
                stream,
            };
            assert!(interaction.begin_alignment(input, &origin, scope));
            assert!(interaction.alignment_active());
        });
    push_cmd(
        &mut app,
        "move-over-align",
        ViewportCommand::BeginImportReposition {
            target: anchor_a.clone(),
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert!(app.world().resource::<ImportRepositionState>().is_active());
    assert!(
        !app.world()
            .resource::<InteractionState>()
            .alignment_active()
    );
    assert!(
        app.world()
            .resource::<InteractionState>()
            .import_reposition_active()
    );

    // 2. Cancel Move, activate an explicit Section Box lease, then BeginImportReposition replaces Section cleanly.
    push_cmd(
        &mut app,
        "cancel-before-section",
        ViewportCommand::CancelImportReposition,
    );
    app.update();
    let _ = drain_events(&mut app);
    {
        let mut section = app.world_mut().resource_mut::<SectionBoxState>();
        section.enabled = true;
        section.visible = true;
    }
    app.world_mut()
        .resource_scope::<InteractionState, _>(|world, mut interaction| {
            assert!(
                interaction.take_gizmo_reset(),
                "CancelImportReposition must request gizmo reset"
            );
            let input = world.resource::<ViewportNavigationInput>();
            let origin = input.command_origin().clone();
            let stream = input.generation;
            let section = world.resource::<SectionBoxState>();
            let scope = ToolScope {
                stage: 1,
                scene: 0,
                selection: 0,
                stream,
            };
            assert!(interaction.begin_section(true, input, &origin, scope, section));
            assert!(interaction.active());
        });

    push_cmd(
        &mut app,
        "move-over-section",
        ViewportCommand::BeginImportReposition { target: anchor_a },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert!(app.world().resource::<ImportRepositionState>().is_active());
    assert!(
        app.world()
            .resource::<InteractionState>()
            .import_reposition_active()
    );

    // 3. While ImportReposition is active, invoking FinishTool is explicitly rejected
    //    and leaves Move active.
    let current_stamp = InteractionStamp {
        stage_generation: 1,
        scene_revision: app.world().resource::<SceneAnchorIndex>().revision(),
        hierarchy_revision: app
            .world()
            .resource::<CurrentHierarchyProjection>()
            .revision(),
        stream_generation: app.world().resource::<ViewportNavigationInput>().generation,
        camera_revision: 0,
        selection_revision: 0,
        gesture_revision: app
            .world()
            .resource::<ViewportNavigationInput>()
            .gesture_revision(),
    };
    app.world_mut()
        .resource_mut::<InteractionState>()
        .subscribe(None);
    push_cmd(
        &mut app,
        "reject-finish",
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: InteractionActionId::FinishTool.stable_id().into(),
                token: 1,
                stamp: current_stamp,
                context_id: None,
                tool_token: Some(4),
            },
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            ViewportEvent::CommandRejected { request_id, .. } if request_id == "reject-finish"
        )),
        "FinishTool during ImportReposition must be rejected"
    );
    assert!(
        app.world().resource::<ImportRepositionState>().is_active(),
        "rejected FinishTool must not cancel active Move"
    );
}

#[test]
fn surface_alignment_and_selection_owner_handoff_to_move_preserves_navigation_and_escape() {
    use crate::viewport::navigation::input::HostUiInputCapture;
    use crate::viewport::navigation::interaction::{ToolScope, prepare_interaction};
    use crate::viewport::navigation::selection::{HoveredTarget, PointClick, SelectedTargets};
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::RenderTargetInfo;
    use bevy::window::PrimaryWindow;
    use bevy_glacial::gizmo::{GizmoCamera, GizmoOptions};
    use viewport_protocol::PointerButtons;

    let build_app = || {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_resource::<ViewportNavigationInput>()
            .init_resource::<InteractionState>()
            .init_resource::<ImportRepositionState>()
            .init_resource::<SectionBoxState>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<SelectedTargets>()
            .init_resource::<HoveredTarget>()
            .init_resource::<PointClick>()
            .init_resource::<StageInfo>()
            .init_resource::<Spawned>()
            .init_resource::<GizmoOptions>()
            .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
            .init_resource::<HostUiInputCapture>()
            .add_systems(Update, prepare_interaction);

        app.world_mut().resource_mut::<Spawned>().0 = true;
        app.world_mut()
            .resource_mut::<StageInfo>()
            .activation_generation = 1;
        app.world_mut().spawn((Window::default(), PrimaryWindow));
        let mut camera = Camera::default();
        let projection = Projection::Perspective(PerspectiveProjection::default());
        camera.computed.clip_from_view = projection.get_clip_from_view();
        camera.computed.target_info = Some(RenderTargetInfo {
            physical_size: UVec2::new(1280, 720),
            scale_factor: 1.0,
        });
        let cam_transform = Transform::from_xyz(0.0, 4.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y);
        app.world_mut().spawn((
            Camera3d::default(),
            GizmoCamera,
            camera,
            projection,
            cam_transform,
            GlobalTransform::from(cam_transform),
        ));
        let anchor = SceneAnchor::active_session("/SceneRoot/Member_handoff");
        let entity = app.world_mut().spawn(Transform::IDENTITY).id();
        *app.world_mut().resource_mut::<SceneAnchorIndex>() =
            SceneAnchorIndex::from_test_entity(anchor.clone(), entity);
        {
            let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
            input.enable_ordered_camera();
            input.focused = true;
            input.viewport_size = Vec2::new(1280.0, 720.0);
            input.pointer_position = Some(Vec2::new(640.0, 360.0));
        }
        (app, anchor)
    };

    // Case 1: Active SurfaceAlignment (prepare_interaction latches surface_pick == true)
    // replaced by Move must clear surface_pick, admit wheel/orbit/pan, block picking,
    // and deliver ordered Escape without deadlocking primary_edges.
    {
        let (mut app, anchor) = build_app();
        app.world_mut()
            .resource_scope::<InteractionState, _>(|world, mut interaction| {
                let input = world.resource::<ViewportNavigationInput>();
                let origin = input.command_origin().clone();
                let scope = ToolScope {
                    stage: 1,
                    scene: world.resource::<SceneAnchorIndex>().revision(),
                    selection: 0,
                    stream: input.generation,
                };
                assert!(interaction.begin_alignment(input, &origin, scope));
            });
        app.update();
        assert!(
            app.world()
                .resource::<ViewportNavigationInput>()
                .surface_pick_active(),
            "prepare_interaction must latch surface_pick during SurfaceAlignment"
        );

        let session = ImportRepositionSession::new(
            anchor,
            1,
            DMat4::IDENTITY,
            DMat4::IDENTITY,
            None,
            1.0,
            "Z".to_owned(),
        )
        .expect("reposition session");
        app.world_mut()
            .resource_mut::<ImportRepositionState>()
            .begin(session, None, None);
        app.world_mut()
            .resource_scope::<InteractionState, _>(|world, mut interaction| {
                world.resource_scope::<SectionBoxState, _>(|world, mut section| {
                    let input = world.resource::<ViewportNavigationInput>();
                    interaction.end_current_tool(true, &mut section, None, input);
                    let origin = input.command_origin().clone();
                    assert!(
                        interaction
                            .begin_import_reposition(Some(input), &origin, 1, input.generation)
                            .is_some()
                    );
                });
            });
        app.update();
        assert!(
            app.world().resource::<ImportRepositionState>().is_active(),
            "Move must remain active after replacing SurfaceAlignment"
        );
        {
            let input = app.world().resource::<ViewportNavigationInput>();
            assert!(
                !input.surface_pick_active(),
                "stale surface_pick must be cleared upon entering Move"
            );
            assert!(!input.has_selection_owner());
            assert!(
                input.camera_navigation_admitted(),
                "idle Move must admit camera navigation after SurfaceAlignment handoff"
            );
            assert!(
                !input.pick_admitted(),
                "ordinary viewport picking must stay blocked during Move"
            );
        }

        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .record_ordered_scroll(Vec2::new(0.0, 2.0));
        app.update();
        {
            let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
            let sample = input.take_camera_sample();
            assert_eq!(
                sample.wheel,
                Vec2::new(0.0, 2.0),
                "ordered scroll must not deadlock primary_edges after SurfaceAlignment handoff"
            );
        }

        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .cancel_gesture();
        app.update();
        assert!(
            !app.world().resource::<ImportRepositionState>().is_active(),
            "ordered Escape must exit Move cleanly without FIFO deadlock"
        );
    }

    // Case 2: Starting Move while input.has_selection_owner() == true retires stale
    // selection ownership cleanly without self-cancelling Move or deadlocking navigation.
    {
        let (mut app, anchor) = build_app();
        {
            let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
            input.record_button_state(PointerButtons {
                primary: true,
                secondary: false,
                auxiliary: false,
            });
            input.record_button_state(PointerButtons::default());
            assert!(input.classify_normal_head());
            assert!(input.has_selection_owner());
        }
        let session = ImportRepositionSession::new(
            anchor,
            1,
            DMat4::IDENTITY,
            DMat4::IDENTITY,
            None,
            1.0,
            "Z".to_owned(),
        )
        .expect("reposition session");
        app.world_mut()
            .resource_mut::<ImportRepositionState>()
            .begin(session, None, None);
        app.world_mut()
            .resource_scope::<InteractionState, _>(|world, mut interaction| {
                let input = world.resource::<ViewportNavigationInput>();
                let origin = input.command_origin().clone();
                assert!(
                    interaction
                        .begin_import_reposition(Some(input), &origin, 1, input.generation)
                        .is_some()
                );
            });
        app.update();
        assert!(
            app.world().resource::<ImportRepositionState>().is_active(),
            "Move must latch post-retire input_epoch and stay active"
        );
        {
            let input = app.world().resource::<ViewportNavigationInput>();
            assert!(
                !input.has_selection_owner(),
                "stale selection_owner must be retired upon entering Move"
            );
            assert!(input.camera_navigation_admitted());
            assert!(!input.pick_admitted());
        }

        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .record_ordered_scroll(Vec2::new(0.0, 1.0));
        app.update();
        {
            let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
            let sample = input.take_camera_sample();
            assert_eq!(sample.wheel, Vec2::new(0.0, 1.0));
        }

        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .cancel_gesture();
        app.update();
        assert!(!app.world().resource::<ImportRepositionState>().is_active());
    }

    // Case 3: Negative boundary — a physically held button during SurfaceAlignment
    // latches blocked_gesture on end_current_tool so begin_import_reposition refuses
    // to hijack the held gesture.
    {
        let (mut app, _anchor) = build_app();
        app.world_mut()
            .resource_scope::<InteractionState, _>(|world, mut interaction| {
                let input = world.resource::<ViewportNavigationInput>();
                let origin = input.command_origin().clone();
                let scope = ToolScope {
                    stage: 1,
                    scene: world.resource::<SceneAnchorIndex>().revision(),
                    selection: 0,
                    stream: input.generation,
                };
                assert!(interaction.begin_alignment(input, &origin, scope));
            });
        app.update();
        assert!(
            app.world()
                .resource::<ViewportNavigationInput>()
                .surface_pick_active()
        );
        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .record_button_state(PointerButtons {
                primary: true,
                secondary: false,
                auxiliary: false,
            });
        app.world_mut()
            .resource_scope::<InteractionState, _>(|world, mut interaction| {
                world.resource_scope::<SectionBoxState, _>(|world, mut section| {
                    let input = world.resource::<ViewportNavigationInput>();
                    interaction.end_current_tool(true, &mut section, None, input);
                    let origin = input.command_origin().clone();
                    assert!(
                        interaction
                            .begin_import_reposition(Some(input), &origin, 1, input.generation)
                            .is_none(),
                        "Move must not hijack an actively held SurfaceAlignment button gesture"
                    );
                });
            });
    }
}

#[path = "import_reposition_parity_tests.rs"]
mod parity_tests;
