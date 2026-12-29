//! Pre-first-click interaction readiness and stale/foreign invocation checks.

use bevy::camera::RenderTargetInfo;
use bevy::camera::primitives::Aabb;
use bevy::picking::backend::PointerHits;
use bevy::picking::hover::HoverMap;
use bevy::prelude::*;
use bevy::shader::Shader;
use bevy::window::PrimaryWindow;
use bevy_glacial::gizmo::{GizmoCamera, GizmoOptions, ScreenGizmoSize, TransformGizmoPlugin};
use viewport_protocol::viewport::interaction::{
    InteractionActionId, InteractionReadModel, InteractionRequest, InteractionStamp,
    InteractionToolKind,
};
use viewport_protocol::{
    ButtonState, InputCommand, InputModifiers, PointerButtons, PointerMotion, SceneAnchor,
    SessionId, ViewportCommand, ViewportCommandEnvelope, ViewportEvent,
};

use super::support::command_test_app;
use crate::api::{CommandOrigin, ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraNavigationConfig, default_pan_orbit_camera,
};
use crate::viewport::navigation::input::{HostUiInputCapture, ViewportNavigationInput};
use crate::viewport::navigation::interaction::{
    InteractionState, prepare_interaction, publish_interaction,
};
use crate::viewport::navigation::section_box::crop::ViewportCrop;
use crate::viewport::navigation::section_box::{
    SectionBoxState, sync_section_box_gizmo_target, sync_section_box_state,
};
use crate::viewport::navigation::selection::{
    HoverPickStats, HoveredTarget, PointClick, SelectedRenderableProjection, SelectedTargets,
    sync_selected_renderable_projection, update_hover_target,
};
use crate::viewport::rendering::scene::{SceneAnchorIndex, SceneExtent};
use crate::viewport::stage::{Spawned, StageInfo};

fn readiness_test_app() -> (App, SceneAnchor) {
    let mut app = command_test_app();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<InteractionState>()
        .init_resource::<HoveredTarget>()
        .init_resource::<PointClick>()
        .init_resource::<HoverPickStats>()
        .init_resource::<SectionBoxState>()
        .init_resource::<ViewportCrop>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SceneExtent>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<bevy_glacial::gizmo::GizmoOptions>()
        .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
        .insert_resource(Spawned(true))
        .insert_resource(StageInfo {
            path: "fixtures/readiness.usda".to_owned(),
            activation_generation: 1,
            ..default()
        });

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Cuboid::new(2.0, 2.0, 2.0));
    let anchor = SceneAnchor::active_session("/World/Box");
    let mesh_entity = app
        .world_mut()
        .spawn((
            Mesh3d(mesh_handle),
            Transform::from_xyz(0.0, 1.0, 0.0),
            GlobalTransform::from(Transform::from_xyz(0.0, 1.0, 0.0)),
            Aabb::from_min_max(Vec3::splat(-1.0), Vec3::splat(1.0)),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![(anchor.clone(), mesh_entity)]);
    *app.world_mut().resource_mut::<SceneExtent>() = SceneExtent {
        min: Vec3::new(-1.0, 0.0, -1.0),
        max: Vec3::new(1.0, 2.0, 1.0),
        count: 1,
        geometry_min: Vec3::new(-1.0, 0.0, -1.0),
        geometry_max: Vec3::new(1.0, 2.0, 1.0),
        geometry_count: 1,
        visible_geometry_min: Vec3::new(-1.0, 0.0, -1.0),
        visible_geometry_max: Vec3::new(1.0, 2.0, 1.0),
        visible_geometry_count: 1,
    };

    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1280, 720),
        scale_factor: 1.0,
    });
    let cam_transform = Transform::from_xyz(0.0, 4.0, 10.0).looking_at(Vec3::Y, Vec3::Y);
    app.world_mut().spawn((
        Camera3d::default(),
        GizmoCamera,
        camera,
        cam_transform,
        GlobalTransform::from(cam_transform),
        Projection::Perspective(PerspectiveProjection::default()),
        ArcballCamera {
            focus: Vec3::Y,
            distance: 10.0,
            ..default()
        },
        default_pan_orbit_camera(10.0),
    ));

    // Match fresh post-stage-activation input state before any user click/drag:
    // `release_input()` leaves `focused == false` and `can_resolve_pick() == false`.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.begin_stream_generation(1);
        input.release_input();
    }

    app.add_systems(
        Update,
        (
            prepare_interaction,
            sync_selected_renderable_projection,
            sync_section_box_state,
        )
            .chain()
            .after(crate::api::bridge::commands::apply_viewport_commands),
    )
    .add_systems(
        PostUpdate,
        (update_hover_target, publish_interaction).chain(),
    );

    (app, anchor)
}

fn push_local(app: &mut App, request_id: &str, command: ViewportCommand) {
    let mut envelope = ViewportCommandEnvelope::new(request_id.to_owned(), command);
    envelope.stage_generation = Some(1);
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push_trusted_local(envelope)
        .expect("trusted local push");
}

fn drain_events(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    std::iter::from_fn(|| outbox.pop()).collect()
}

fn latest_interaction(
    events: &[viewport_protocol::ViewportEventEnvelope],
) -> Option<InteractionReadModel> {
    events
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            ViewportEvent::InteractionChanged { state } => Some(state.clone()),
            _ => None,
        })
}

fn assert_no_rejections(events: &[viewport_protocol::ViewportEventEnvelope], context: &str) {
    let rejections: Vec<_> = events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            ViewportEvent::CommandRejected { request_id, reason } => {
                Some(format!("{request_id}: {reason}"))
            }
            _ => None,
        })
        .collect();
    assert!(
        rejections.is_empty(),
        "unexpected rejections during {context}: {rejections:?}"
    );
}

fn invoke_action(
    app: &mut App,
    request_id: &str,
    model: &InteractionReadModel,
    action: InteractionActionId,
) {
    assert!(
        model
            .available_actions
            .iter()
            .any(|id| id == action.stable_id()),
        "action {} must be offered before first viewport click; offered={:?}",
        action.stable_id(),
        model.available_actions
    );
    push_local(
        app,
        request_id,
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: action.stable_id().to_owned(),
                token: model.token,
                stamp: model.stamp,
                context_id: None,
                tool_token: model.active_tool.map(|tool| tool.token),
            },
        },
    );
}

#[test]
fn pre_first_click_interaction_actions_succeed_across_idle_unfocused_frames() {
    let (mut app, anchor) = readiness_test_app();

    // Subscribe without any pointer click, hover, or focus event on the viewport.
    push_local(
        &mut app,
        "sub-1",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let initial_events = drain_events(&mut app);
    assert_no_rejections(&initial_events, "subscribe");
    let first_model =
        latest_interaction(&initial_events).expect("initial InteractionChanged published");
    assert!(first_model.stamp.camera_revision > 0);
    let initial_gesture_revision = app
        .world()
        .resource::<ViewportNavigationInput>()
        .gesture_revision();

    // Several idle frames pass while the user reads the UI before clicking a
    // toolbar button (never having clicked the viewport canvas).
    for _ in 0..5 {
        app.update();
    }
    let idle_events = drain_events(&mut app);
    assert_eq!(
        app.world()
            .resource::<ViewportNavigationInput>()
            .gesture_revision(),
        initial_gesture_revision,
        "unfocused idle frames must not churn gesture_revision before first click"
    );
    assert!(
        latest_interaction(&idle_events).is_none(),
        "idle unfocused frames must not continuously invalidate published tokens"
    );

    // 1. FitView succeeds immediately before any viewport click.
    invoke_action(
        &mut app,
        "req-fit",
        &first_model,
        InteractionActionId::FitView,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "FitView");
    let model = latest_interaction(&events).expect("post-FitView interaction state");

    // 2. CropView ("Crop loaded scene") succeeds immediately, then Uncrop succeeds.
    invoke_action(&mut app, "req-crop", &model, InteractionActionId::CropView);
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "CropView");
    assert!(app.world().resource::<ViewportCrop>().enabled());
    let model = latest_interaction(&events).expect("post-CropView interaction state");

    invoke_action(&mut app, "req-uncrop", &model, InteractionActionId::Uncrop);
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "Uncrop");
    assert!(!app.world().resource::<ViewportCrop>().enabled());
    let model = latest_interaction(&events).expect("post-Uncrop interaction state");

    // 3. AlignToSurface ("Align view to surface") succeeds immediately, then CancelTool.
    invoke_action(
        &mut app,
        "req-align",
        &model,
        InteractionActionId::AlignToSurface,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "AlignToSurface");
    let model = latest_interaction(&events).expect("post-AlignToSurface interaction state");
    assert!(model.active_tool.is_some());

    invoke_action(
        &mut app,
        "req-cancel-align",
        &model,
        InteractionActionId::CancelTool,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "CancelTool");

    // Select via Hierarchy (still without ever clicking or focusing the viewport).
    push_local(
        &mut app,
        "req-select",
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor.clone()],
            primary: Some(anchor),
        },
    );
    app.update();
    // Run one extra update so projection bounds settle and publish updated actions.
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ReplaceSelection");
    let model = latest_interaction(&events).expect("post-selection interaction state");

    // Wait several more unfocused idle frames before clicking Frame / Section / Clear.
    for _ in 0..4 {
        app.update();
    }
    let _ = drain_events(&mut app);

    // 4. FrameSelection succeeds before any viewport click.
    invoke_action(
        &mut app,
        "req-frame-sel",
        &model,
        InteractionActionId::FrameSelection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "FrameSelection");
    let model = latest_interaction(&events).expect("post-FrameSelection interaction state");

    // 5. EnableSection ("Section objects") succeeds before any viewport click.
    invoke_action(
        &mut app,
        "req-section",
        &model,
        InteractionActionId::EnableSection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "EnableSection");
    assert!(app.world().resource::<SectionBoxState>().enabled);
    let model = latest_interaction(&events).expect("post-EnableSection interaction state");

    // Release section cleanly.
    invoke_action(
        &mut app,
        "req-release-section",
        &model,
        InteractionActionId::ReleaseSection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ReleaseSection");
    assert!(!app.world().resource::<SectionBoxState>().enabled);
    let model = latest_interaction(&events).expect("post-ReleaseSection interaction state");

    // 6. ClearSelection succeeds before any viewport click.
    invoke_action(
        &mut app,
        "req-clear",
        &model,
        InteractionActionId::ClearSelection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ClearSelection");
    assert!(
        app.world()
            .resource::<SelectedTargets>()
            .0
            .targets
            .is_empty()
    );
}

#[test]
fn genuine_stale_foreign_and_active_gesture_invocations_remain_rejected() {
    let (mut app, _) = readiness_test_app();
    push_local(
        &mut app,
        "sub-1",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let events = drain_events(&mut app);
    let model = latest_interaction(&events).expect("published interaction state");

    // Stale token is rejected.
    push_local(
        &mut app,
        "bad-token",
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: InteractionActionId::FitView.stable_id().to_owned(),
                token: model.token + 99,
                stamp: model.stamp,
                context_id: None,
                tool_token: None,
            },
        },
    );
    // Stale stage_generation stamp is rejected.
    push_local(
        &mut app,
        "bad-stamp",
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: InteractionActionId::FitView.stable_id().to_owned(),
                token: model.token,
                stamp: InteractionStamp {
                    stage_generation: model.stamp.stage_generation + 1,
                    ..model.stamp
                },
                context_id: None,
                tool_token: None,
            },
        },
    );
    // Foreign session invocation is rejected.
    let mut foreign = ViewportCommandEnvelope::new(
        "foreign-session".to_owned(),
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: InteractionActionId::FitView.stable_id().to_owned(),
                token: model.token,
                stamp: model.stamp,
                context_id: None,
                tool_token: None,
            },
        },
    );
    foreign.source_session = Some(SessionId::new("foreign"));
    foreign.stage_generation = Some(1);
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push_authenticated(foreign)
        .expect("push foreign");

    app.update();
    let events = drain_events(&mut app);
    for id in ["bad-token", "bad-stamp", "foreign-session"] {
        assert!(
            events.iter().any(|env| matches!(
                &env.event,
                ViewportEvent::CommandRejected { request_id, .. } if request_id == id
            )),
            "expected rejection for {id}"
        );
    }

    // Active pointer button press invalidates prior idle invocation token.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.focused = true;
        input.record_button_state(PointerButtons {
            primary: true,
            ..default()
        });
    }
    push_local(
        &mut app,
        "during-gesture",
        ViewportCommand::Interaction {
            request: InteractionRequest::Invoke {
                action_id: InteractionActionId::FitView.stable_id().to_owned(),
                token: model.token,
                stamp: model.stamp,
                context_id: None,
                tool_token: None,
            },
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::CommandRejected { request_id, .. } if request_id == "during-gesture"
        )),
        "active gesture must reject prior idle token"
    );
}

#[test]
fn fit_view_matches_initial_fit_and_frame_selection_centers_single_and_multi_targets_in_usable_viewport()
 {
    use crate::api::ViewportTreeCommandInbox;
    use crate::api::bridge::tree::apply_tree_commands;
    use crate::viewport::navigation::camera::{FlyTo, apply_fly_to, apply_rig, fit_camera_once};
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use bevy::camera::CameraProjection;
    use usd_bevy::UsdPrimRef;

    let mut app = command_test_app();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<InteractionState>()
        .init_resource::<HoveredTarget>()
        .init_resource::<PointClick>()
        .init_resource::<HoverPickStats>()
        .init_resource::<SectionBoxState>()
        .init_resource::<ViewportCrop>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<bevy_glacial::gizmo::GizmoOptions>()
        .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
        .insert_resource(Spawned(true))
        .insert_resource(StageInfo {
            path: "fixtures/asymmetric_500m.usda".to_owned(),
            activation_generation: 1,
            ..default()
        });

    let offset = Vec3::new(-286.0, 0.0, 404.0);
    let tower_min = offset + Vec3::new(-4.0, -16.0, 4.0);
    let tower_max = offset + Vec3::new(32.0, 15.0, 34.0);
    let slab_min = offset + Vec3::new(-33.0, -16.0, -34.0);
    let slab_max = offset + Vec3::new(-2.0, -14.0, 26.0);

    let mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Cuboid::new(1.0, 1.0, 1.0));
    let tower_anchor = SceneAnchor::active_session("/World/Tower");
    let slab_anchor = SceneAnchor::active_session("/World/Slab");
    let tower_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Tower"),
            Mesh3d(mesh_handle.clone()),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(tower_min, tower_max),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let slab_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Slab"),
            Mesh3d(mesh_handle),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(slab_min, slab_max),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (tower_anchor.clone(), tower_entity),
            (slab_anchor.clone(), slab_entity),
        ]);

    let viewport = Vec2::new(1120.0, 760.0);
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1120, 760),
        scale_factor: 1.0,
    });
    let mut persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: viewport.x / viewport.y,
        ..default()
    };
    persp.update(viewport.x, viewport.y);
    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            GizmoCamera,
            camera,
            Transform::default(),
            GlobalTransform::IDENTITY,
            Projection::Perspective(persp),
            ArcballCamera::default(),
            default_pan_orbit_camera(4.0),
        ))
        .id();

    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.begin_stream_generation(1);
        input.release_input();
    }

    app.add_systems(
        Update,
        (
            apply_tree_commands,
            apply_fly_to,
            compute_extent,
            fit_camera_once,
            prepare_interaction,
            sync_selected_renderable_projection,
            sync_section_box_state,
        )
            .chain()
            .after(crate::api::bridge::commands::apply_viewport_commands),
    )
    .add_systems(
        PostUpdate,
        (update_hover_target, publish_interaction).chain(),
    );

    // Let compute_extent + fit_camera_once settle.
    for _ in 0..4 {
        app.update();
    }
    let initial_cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .unwrap()
        .clone();
    assert!(
        initial_cam.distance > 20.0 && initial_cam.distance < 250.0,
        "initial fit must frame the 500 m asymmetric building, got dist={}",
        initial_cam.distance
    );

    // Move camera away manually, subscribe, then invoke FitView (Frame All) — must match fit_camera_once exactly.
    {
        let mut cam = app
            .world_mut()
            .get_mut::<ArcballCamera>(cam_entity)
            .unwrap();
        cam.set_focus_dvec3(bevy::math::DVec3::ZERO);
        cam.distance = 5.0;
    }
    push_local(
        &mut app,
        "sub-parity",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "subscribe parity");
    let model = latest_interaction(&events).expect("interaction model before FitView");
    invoke_action(
        &mut app,
        "fit-all-parity",
        &model,
        InteractionActionId::FitView,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "FitView parity");

    let fit_all_cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .unwrap()
        .clone();
    assert!(
        (fit_all_cam.focus - initial_cam.focus).length() < 1.0e-3
            && (fit_all_cam.distance - initial_cam.distance).abs() < 1.0e-3
            && fit_all_cam.yaw == initial_cam.yaw
            && fit_all_cam.elevation == initial_cam.elevation,
        "FitView and fit_camera_once must share single framing authority: initial=({:?}, {}) vs fit_all=({:?}, {})",
        initial_cam.focus,
        initial_cam.distance,
        fit_all_cam.focus,
        fit_all_cam.distance
    );

    // Single- and multi-selection FrameSelection must execute the real
    // apply_tree_commands -> apply_fly_to pipeline from an unrelated parked
    // pose and center target bounds in the usable viewport with clearance.
    let assert_selection_centered = |app: &mut App,
                                     req_id: &str,
                                     targets: Vec<SceneAnchor>,
                                     min: Vec3,
                                     max: Vec3,
                                     max_expected_distance: f32|
     -> (Vec3, f32) {
        push_local(
            app,
            &format!("sel-{req_id}"),
            ViewportCommand::ReplaceSelection {
                primary: targets.first().cloned(),
                targets,
            },
        );
        // Park the camera at an unrelated pose so a stale FitView pose can
        // never mask an unexecuted FocusTarget command.
        {
            let mut cam = app
                .world_mut()
                .get_mut::<ArcballCamera>(cam_entity)
                .unwrap();
            cam.set_focus_dvec3(bevy::math::DVec3::ZERO);
            cam.distance = 5.0;
            let cam_snapshot = cam.clone();
            let mut tr = app.world_mut().get_mut::<Transform>(cam_entity).unwrap();
            apply_rig(&cam_snapshot, &mut tr);
        }
        app.update();
        app.update();
        let events = drain_events(app);
        assert_no_rejections(&events, &format!("select-{req_id}"));
        let model = latest_interaction(&events).expect("interaction model for FrameSelection");

        invoke_action(app, req_id, &model, InteractionActionId::FrameSelection);
        app.update();
        let events = drain_events(app);
        assert_no_rejections(&events, req_id);
        assert!(
            events.iter().any(|envelope| {
                envelope.request_id.as_deref() == Some(req_id)
                    && matches!(
                        envelope.event,
                        ViewportEvent::CameraTransitionStarted { .. }
                    )
            }),
            "{req_id}: FrameSelection must emit CameraTransitionStarted"
        );
        assert_eq!(
            app.world()
                .resource::<ViewportTreeCommandInbox>()
                .pending_focus_count(),
            0,
            "{req_id}: apply_tree_commands must drain ViewportTreeCommandInbox"
        );
        assert!(
            app.world().resource::<FlyTo>().framing_intent.is_some(),
            "{req_id}: apply_tree_commands must arm FlyTo framing_intent"
        );

        // Complete the FlyTo transition deterministically and verify real motion.
        app.world_mut().resource_mut::<FlyTo>().duration = 0.0;
        app.update();
        {
            let fly = app.world().resource::<FlyTo>();
            assert_eq!(fly.remaining, 0.0, "{req_id}: FlyTo must complete");
            assert!(
                fly.framing_intent.is_none(),
                "{req_id}: completed FlyTo must clear framing_intent"
            );
        }

        let tr = *app.world().get::<Transform>(cam_entity).unwrap();
        let cam = app
            .world()
            .get::<ArcballCamera>(cam_entity)
            .unwrap()
            .clone();
        assert!(
            cam.focus.distance(Vec3::ZERO) > 100.0,
            "{req_id}: camera focus must move away from parked origin, got {:?}",
            cam.focus
        );
        assert!(
            cam.distance < max_expected_distance,
            "{req_id}: camera distance {} must be < {max_expected_distance}",
            cam.distance
        );

        let config = *app.world().resource::<CameraNavigationConfig>();
        let mut p = match app.world().get::<Projection>(cam_entity).unwrap() {
            Projection::Perspective(p) => p.clone(),
            _ => unreachable!(),
        };
        p.near = (f64::from(cam.distance) * config.near_focus_distance_ratio).max(1.0e-6) as f32;
        p.far = (f64::from(cam.distance) + f64::from((max - min).length()) * 2.0) as f32;
        p.update(viewport.x, viewport.y);
        let view_from_world = tr.compute_affine().inverse();
        let clip_from_view = p.get_clip_from_view();
        let (mut min_nx, mut max_nx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_ny, mut max_ny) = (f64::INFINITY, f64::NEG_INFINITY);
        for i in 0..8 {
            let c = Vec3::new(
                if i & 1 == 0 { min.x } else { max.x },
                if i & 2 == 0 { min.y } else { max.y },
                if i & 4 == 0 { min.z } else { max.z },
            );
            let view = view_from_world.transform_point3(c);
            assert!(view.z < 0.0, "{req_id}: corner behind camera view={view:?}");
            let clip = clip_from_view * view.extend(1.0);
            let ndc = clip.truncate() / clip.w;
            assert!(
                ndc.x.abs() <= 1.0 && ndc.y.abs() <= 1.0,
                "{req_id}: corner clipped ndc={ndc:?}"
            );
            min_nx = min_nx.min(f64::from(ndc.x));
            max_nx = max_nx.max(f64::from(ndc.x));
            min_ny = min_ny.min(f64::from(ndc.y));
            max_ny = max_ny.max(f64::from(ndc.y));
        }
        let cx_frac = 0.5 * (0.5 * (min_nx + max_nx) + 1.0);
        let sy_top = (1.0 - max_ny) * 0.5 * f64::from(viewport.y);
        let sy_bot = (1.0 - min_ny) * 0.5 * f64::from(viewport.y);
        let cy_frac = 0.5 * (sy_top + sy_bot) / f64::from(viewport.y);
        assert!(
            (cx_frac - 0.50).abs() <= 0.02,
            "{req_id}: horizontal center drifted: cx_frac={cx_frac:.4}"
        );
        assert!(
            (cy_frac - 0.495).abs() <= 0.02,
            "{req_id}: vertical center drifted: cy_frac={cy_frac:.4}"
        );
        assert!(
            sy_top - 56.0 > 20.0,
            "{req_id}: top clearance too small: {:.1}px",
            sy_top - 56.0
        );
        assert!(
            (f64::from(viewport.y) - 48.0) - sy_bot > 25.0,
            "{req_id}: footer clearance too small: {:.1}px",
            (f64::from(viewport.y) - 48.0) - sy_bot
        );
        (cam.focus, cam.distance)
    };

    let (tower_focus, tower_dist) = assert_selection_centered(
        &mut app,
        "frame-single-tower",
        vec![tower_anchor.clone()],
        tower_min,
        tower_max,
        fit_all_cam.distance * 0.85,
    );
    let (multi_focus, multi_dist) = assert_selection_centered(
        &mut app,
        "frame-multi-tower-slab",
        vec![tower_anchor, slab_anchor],
        tower_min.min(slab_min),
        tower_max.max(slab_max),
        150.0,
    );
    assert!(
        tower_dist < multi_dist * 0.85 && (tower_focus - multi_focus).length() > 5.0,
        "single-target tower ({tower_focus:?}, {tower_dist}) must frame distinctly closer than multi-target union ({multi_focus:?}, {multi_dist})"
    );
}

#[test]
fn initial_fit_excludes_backface_culled_planar_outlier_while_fit_view_and_frame_selection_preserve_it()
 {
    use crate::api::ViewportTreeCommandInbox;
    use crate::api::bridge::tree::apply_tree_commands;
    use crate::viewport::navigation::camera::{FlyTo, apply_fly_to, fit_camera_once};
    use crate::viewport::rendering::scene::extent::{SceneFramingGeometry, compute_extent};
    use bevy::asset::RenderAssetUsages;
    use bevy::camera::CameraProjection;
    use bevy::mesh::{Indices, PrimitiveTopology};
    use bevy::pbr::{MeshMaterial3d, StandardMaterial};
    use bevy::render::render_resource::Face;
    use usd_bevy::UsdPrimRef;

    let mut app = command_test_app();
    app.add_plugins(MinimalPlugins)
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<InteractionState>()
        .init_resource::<HoveredTarget>()
        .init_resource::<PointClick>()
        .init_resource::<HoverPickStats>()
        .init_resource::<SectionBoxState>()
        .init_resource::<ViewportCrop>()
        .init_resource::<SelectedRenderableProjection>()
        .init_resource::<SceneExtent>()
        .init_resource::<SceneFramingGeometry>()
        .init_resource::<CameraNavigationConfig>()
        .init_resource::<bevy_glacial::gizmo::GizmoOptions>()
        .init_resource::<bevy_glacial::gizmo::mouse_interact::ExternalGizmoInput>()
        .insert_resource(Spawned(true))
        .insert_resource(StageInfo {
            path: "fixtures/near_origin_with_backface_planar_outlier.usda".to_owned(),
            activation_generation: 1,
            ..default()
        });

    let house_min = Vec3::new(-6.68, -0.36, -3.41);
    let house_max = Vec3::new(1.72, 4.40, 2.79);
    let floor_min = Vec3::new(-9.0, -0.36, -5.0);
    let floor_max = Vec3::new(4.0, -0.36, 4.5);
    let outlier_min = Vec3::new(-15.49, -5.0, 12.61);
    let outlier_max = Vec3::new(-15.49, 4.40, 13.41);

    // Single-sided +Y floor quad in XZ plane.
    let floor_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [floor_min.x, floor_min.y, floor_min.z],
            [floor_min.x, floor_min.y, floor_max.z],
            [floor_max.x, floor_min.y, floor_max.z],
            [floor_max.x, floor_min.y, floor_min.z],
        ],
    )
    .with_inserted_indices(Indices::U32(vec![0, 1, 2, 0, 2, 3]));
    // Single-sided -X planar sheet in YZ plane (normal = (-1, 0, 0), facing away from default camera).
    let outlier_mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [outlier_min.x, outlier_min.y, outlier_min.z],
            [outlier_min.x, outlier_max.y, outlier_min.z],
            [outlier_min.x, outlier_max.y, outlier_max.z],
            [outlier_min.x, outlier_min.y, outlier_max.z],
        ],
    )
    .with_inserted_indices(Indices::U32(vec![0, 2, 1, 0, 3, 2]));

    let house_mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Cuboid::new(1.0, 1.0, 1.0));
    let floor_mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(floor_mesh);
    let outlier_mesh_handle = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(outlier_mesh);
    let single_sided_mat = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            double_sided: false,
            cull_mode: Some(Face::Back),
            ..default()
        });

    let house_anchor = SceneAnchor::active_session("/World/House");
    let floor_anchor = SceneAnchor::active_session("/World/Floor");
    let outlier_anchor = SceneAnchor::active_session("/World/BackfacePlanarSheet");
    let house_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/House"),
            Mesh3d(house_mesh_handle),
            MeshMaterial3d(single_sided_mat.clone()),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(house_min, house_max),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let floor_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/Floor"),
            Mesh3d(floor_mesh_handle),
            MeshMaterial3d(single_sided_mat.clone()),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(floor_min, floor_max),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let outlier_entity = app
        .world_mut()
        .spawn((
            UsdPrimRef::new("/World/BackfacePlanarSheet"),
            Mesh3d(outlier_mesh_handle),
            MeshMaterial3d(single_sided_mat),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            Aabb::from_min_max(outlier_min, outlier_max),
            Visibility::Visible,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (house_anchor, house_entity),
            (floor_anchor, floor_entity),
            (outlier_anchor.clone(), outlier_entity),
        ]);

    let viewport = Vec2::new(1120.0, 760.0);
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(1120, 760),
        scale_factor: 1.0,
    });
    let mut persp = PerspectiveProjection {
        fov: 45.0_f32.to_radians(),
        aspect_ratio: viewport.x / viewport.y,
        ..default()
    };
    persp.update(viewport.x, viewport.y);
    let cam_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            GizmoCamera,
            camera,
            Transform::default(),
            GlobalTransform::IDENTITY,
            Projection::Perspective(persp),
            ArcballCamera::default(),
            default_pan_orbit_camera(4.0),
        ))
        .id();

    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.begin_stream_generation(1);
        input.release_input();
    }

    app.add_systems(
        Update,
        (
            apply_tree_commands,
            apply_fly_to,
            compute_extent,
            fit_camera_once,
            prepare_interaction,
            sync_selected_renderable_projection,
            sync_section_box_state,
        )
            .chain()
            .after(crate::api::bridge::commands::apply_viewport_commands),
    )
    .add_systems(
        PostUpdate,
        (update_hover_target, publish_interaction).chain(),
    );

    for _ in 0..4 {
        app.update();
    }

    // SceneExtent must still report ALL 3 visible meshes including the planar outlier.
    let extent = *app.world().resource::<SceneExtent>();
    assert_eq!(extent.visible_geometry_count, 3);
    let (vmin, vmax) = extent.visible_geometry_bounds().expect("visible bounds");
    assert!(
        vmin.x <= -15.48 && vmax.z >= 13.40,
        "SceneExtent must retain all visible geometry including planar outlier: ({vmin:?}, {vmax:?})"
    );

    let project_box = |world: &World, min: Vec3, max: Vec3| -> (f64, f64, f64, f64) {
        let tr = *world.get::<Transform>(cam_entity).unwrap();
        let cam = world.get::<ArcballCamera>(cam_entity).unwrap();
        let config = *world.resource::<CameraNavigationConfig>();
        let mut p = match world.get::<Projection>(cam_entity).unwrap() {
            Projection::Perspective(p) => p.clone(),
            _ => unreachable!(),
        };
        p.near = (f64::from(cam.distance) * config.near_focus_distance_ratio).max(1.0e-6) as f32;
        p.far = (f64::from(cam.distance) + 500.0) as f32;
        p.update(viewport.x, viewport.y);
        let view_from_world = tr.compute_affine().inverse();
        let clip_from_view = p.get_clip_from_view();
        let (mut min_nx, mut max_nx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_ny, mut max_ny) = (f64::INFINITY, f64::NEG_INFINITY);
        for i in 0..8 {
            let c = Vec3::new(
                if i & 1 == 0 { min.x } else { max.x },
                if i & 2 == 0 { min.y } else { max.y },
                if i & 4 == 0 { min.z } else { max.z },
            );
            let view = view_from_world.transform_point3(c);
            assert!(view.z < 0.0, "corner {c:?} behind camera view={view:?}");
            let clip = clip_from_view * view.extend(1.0);
            let ndc = clip.truncate() / clip.w;
            assert!(
                ndc.x.abs() <= 1.0 && ndc.y.abs() <= 1.0,
                "corner {c:?} clipped ndc={ndc:?}"
            );
            min_nx = min_nx.min(f64::from(ndc.x));
            max_nx = max_nx.max(f64::from(ndc.x));
            min_ny = min_ny.min(f64::from(ndc.y));
            max_ny = max_ny.max(f64::from(ndc.y));
        }
        let cx_frac = 0.5 * (0.5 * (min_nx + max_nx) + 1.0);
        let sy_top = (1.0 - max_ny) * 0.5 * f64::from(viewport.y);
        let sy_bot = (1.0 - min_ny) * 0.5 * f64::from(viewport.y);
        let cy_frac = 0.5 * (sy_top + sy_bot) / f64::from(viewport.y);
        (
            cx_frac,
            cy_frac,
            sy_top - 56.0,
            (f64::from(viewport.y) - 48.0) - sy_bot,
        )
    };

    // Initial fit must center the house + front-facing +Y floor while excluding the
    // backface-culled -X planar outlier.
    let initial_cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .unwrap()
        .clone();
    let visible_min = house_min.min(floor_min);
    let visible_max = house_max.max(floor_max);
    let (init_cx, init_cy, init_top, init_footer) =
        project_box(app.world(), visible_min, visible_max);
    assert!(
        (init_cx - 0.50).abs() <= 0.025 && (init_cy - 0.495).abs() <= 0.025,
        "initial fit must center house + +Y floor (got cx={init_cx:.4}, cy={init_cy:.4}, focus={:?})",
        initial_cam.focus
    );
    assert!(
        init_top > 20.0 && init_footer > 25.0,
        "initial fit clearances too small: top={init_top:.1}px footer={init_footer:.1}px"
    );

    // Explicit FitView (Frame All) must still frame ALL visible geometry including the outlier.
    push_local(
        &mut app,
        "sub-planar",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "subscribe planar");
    let model = latest_interaction(&events).expect("interaction model");
    invoke_action(
        &mut app,
        "fit-all-with-outlier",
        &model,
        InteractionActionId::FitView,
    );
    app.update();
    assert_no_rejections(&drain_events(&mut app), "explicit FitView with outlier");

    let fit_all_cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .unwrap()
        .clone();
    assert!(
        fit_all_cam.focus.x < initial_cam.focus.x - 2.0
            && fit_all_cam.distance > initial_cam.distance * 1.25,
        "explicit FitView must include the planar outlier: fit_all=({:?}, {}) vs initial=({:?}, {})",
        fit_all_cam.focus,
        fit_all_cam.distance,
        initial_cam.focus,
        initial_cam.distance
    );
    let _ = project_box(app.world(), outlier_min, outlier_max);
    let _ = project_box(app.world(), visible_min, visible_max);

    // Explicit FrameSelection on the planar outlier must still frame it cleanly.
    push_local(
        &mut app,
        "select-outlier",
        ViewportCommand::ReplaceSelection {
            primary: Some(outlier_anchor.clone()),
            targets: vec![outlier_anchor],
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "select outlier");
    let model = latest_interaction(&events).expect("model after selecting outlier");
    invoke_action(
        &mut app,
        "frame-outlier",
        &model,
        InteractionActionId::FrameSelection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "frame outlier");
    assert_eq!(
        app.world()
            .resource::<ViewportTreeCommandInbox>()
            .pending_focus_count(),
        0
    );
    app.world_mut().resource_mut::<FlyTo>().duration = 0.0;
    app.update();
    let outlier_cam = app
        .world()
        .get::<ArcballCamera>(cam_entity)
        .unwrap()
        .clone();
    assert!(
        (outlier_cam.focus.x - (-15.49)).abs() < 0.25 && (outlier_cam.focus.z - 13.01).abs() < 1.0,
        "FrameSelection must frame the planar outlier near (-15.49, *, 13.01), got {:?}",
        outlier_cam.focus
    );
    let _ = project_box(app.world(), outlier_min, outlier_max);
}

fn native_ordered_gizmo_test_app() -> (App, SceneAnchor) {
    use bevy::camera::CameraProjection;

    let (mut app, anchor) = readiness_test_app();
    app.init_asset::<Shader>()
        .init_resource::<ButtonInput<KeyCode>>()
        .init_resource::<ButtonInput<MouseButton>>()
        .init_resource::<HoverMap>()
        .add_message::<PointerHits>()
        .add_plugins(TransformGizmoPlugin);
    // Match OverlaysPlugin::sync_gizmo_size so screen-space face handles sit cleanly
    // outside the center gizmo radius.
    app.world_mut().resource_mut::<GizmoOptions>().screen_size = Some(ScreenGizmoSize {
        target_css_pixels: 32.0,
        content_css_height: 720.0,
    });
    app.world_mut().spawn((Window::default(), PrimaryWindow));

    let mut cam_query = app
        .world_mut()
        .query_filtered::<(&mut Camera, &mut Projection), With<GizmoCamera>>();
    let (mut camera, mut projection) = cam_query
        .single_mut(app.world_mut())
        .expect("readiness_test_app spawns one GizmoCamera");
    let mut persp = PerspectiveProjection::default();
    persp.update(1280.0, 720.0);
    camera.computed.clip_from_view = persp.get_clip_from_view();
    *projection = Projection::Perspective(persp);

    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.enable_ordered_camera();
    }

    app.add_systems(
        Update,
        sync_section_box_gizmo_target.after(sync_section_box_state),
    );

    (app, anchor)
}

fn native_motion(sequence: u64, x: f32, y: f32, dx: f32, dy: f32) -> PointerMotion {
    PointerMotion {
        sequence,
        geometry_revision: 0,
        stream_generation: 1,
        x_css_pixels: x,
        y_css_pixels: y,
        dx_css_pixels: dx,
        dy_css_pixels: dy,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 1280.0,
        viewport_css_height: 720.0,
    }
}

fn project_world_to_viewport(world: &mut World, point: Vec3) -> Vec2 {
    let mut query = world.query_filtered::<(&Camera, &GlobalTransform), With<GizmoCamera>>();
    let (camera, global) = query.single(world).expect("active GizmoCamera");
    camera
        .world_to_viewport(global, point)
        .expect("world point projects into viewport")
}

#[test]
fn native_ordered_hover_preserves_crop_tool_and_split_frame_drag_rearms_cleanly() {
    let (mut app, _anchor) = native_ordered_gizmo_test_app();

    push_local(
        &mut app,
        "sub-crop-hover",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "subscribe");
    let model = latest_interaction(&events).expect("initial interaction state");

    // FitCrop and BeginCrop while post-release_input() leaves input unfocused/cancelled.
    invoke_action(&mut app, "fit-crop", &model, InteractionActionId::CropView);
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "CropView");
    let model = latest_interaction(&events).expect("post-CropView interaction state");

    invoke_action(
        &mut app,
        "begin-crop",
        &model,
        InteractionActionId::ManipulateCrop,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ManipulateCrop");
    let model = latest_interaction(&events).expect("post-ManipulateCrop interaction state");
    assert_eq!(
        model.active_tool.map(|tool| tool.kind),
        Some(InteractionToolKind::CropManipulation),
        "Edit crop tool must enter CropManipulation before any viewport click"
    );

    let initial_epoch = app
        .world()
        .resource::<ViewportNavigationInput>()
        .primary_epoch();
    let initial_gesture_revision = app
        .world()
        .resource::<ViewportNavigationInput>()
        .gesture_revision();
    let initial_crop_scale_y = app
        .world()
        .resource::<ViewportCrop>()
        .box_pose
        .transform
        .scale
        .y;

    // Deliver Native-ordered hover PointerMotion packets across multiple frames
    // while focus_admission is Cancelled. Active tool and input epoch must remain intact.
    for step in 1..=3_u64 {
        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .apply_remote_command(InputCommand::PointerMotion(native_motion(
                step,
                320.0 + step as f32 * 15.0,
                240.0 + step as f32 * 10.0,
                15.0,
                10.0,
            )));
        app.update();
        let events = drain_events(&mut app);
        assert_no_rejections(&events, "native hover over crop tool");
        let input = app.world().resource::<ViewportNavigationInput>();
        assert_eq!(
            input.primary_epoch(),
            initial_epoch,
            "native ordered hover frame {step} must not advance primary_epoch"
        );
        assert_eq!(
            input.gesture_revision(),
            initial_gesture_revision,
            "native ordered hover frame {step} must not churn gesture_revision"
        );
        assert!(
            !input.focused && !input.can_resolve_pick(),
            "hover alone must not focus or rearm cancelled input"
        );
        assert!(
            app.world()
                .resource::<InteractionState>()
                .crop_tool_active(),
            "native ordered hover frame {step} must not cancel CropManipulation"
        );
        if let Some(published) = latest_interaction(&events) {
            assert_eq!(
                published.active_tool.map(|tool| tool.kind),
                Some(InteractionToolKind::CropManipulation),
                "published active_tool must stay CropManipulation after hover frame {step}"
            );
        }
    }

    // One additional tick ensures reconcile_tool observes no delayed cancellation.
    app.update();
    assert!(
        app.world()
            .resource::<InteractionState>()
            .crop_tool_active(),
        "CropManipulation must stay active on the frame following native ordered hover"
    );

    // Compute exact screen coordinates for the +Y crop face handle and an inward drag target.
    let crop_transform = app.world().resource::<ViewportCrop>().box_pose.transform;
    let top_face_world = crop_transform.translation + Vec3::Y * (crop_transform.scale.y * 0.5);
    let handle_px = project_world_to_viewport(app.world_mut(), top_face_world);
    let drag_target_px =
        project_world_to_viewport(app.world_mut(), top_face_world - Vec3::Y * 0.45);

    // Split-frame Native IPC press: frame 1 delivers PointerMotion at the face handle...
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .apply_remote_command(InputCommand::PointerMotion(native_motion(
            4,
            handle_px.x,
            handle_px.y,
            0.0,
            0.0,
        )));
    app.update();
    let _ = drain_events(&mut app);
    assert!(
        app.world()
            .resource::<InteractionState>()
            .crop_tool_active(),
        "pre-press PointerMotion frame must keep CropManipulation active"
    );

    // ...frame 2 delivers ButtonState(primary=true), rearming focus_admission and starting drag.
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .apply_remote_command(InputCommand::ButtonState(ButtonState {
            sequence: 1,
            stream_generation: 1,
            buttons: PointerButtons {
                primary: true,
                secondary: false,
                auxiliary: false,
            },
            modifiers: InputModifiers::default(),
        }));
    app.update();
    let _ = drain_events(&mut app);
    {
        let input = app.world().resource::<ViewportNavigationInput>();
        assert!(
            input.focused && input.can_resolve_pick(),
            "split-frame ButtonState(primary=true) must rearm cancelled input"
        );
        let authority = app.world().resource::<InteractionState>();
        assert!(
            authority.crop_tool_active(),
            "Edit crop must remain active on first-click face handle press"
        );
        assert!(
            authority.dragging(),
            "first click on +Y crop face handle after hover must start gizmo drag"
        );
    }

    // Frame 3: drag the +Y face inward.
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .apply_remote_command(InputCommand::PointerMotion(native_motion(
            5,
            drag_target_px.x,
            drag_target_px.y,
            drag_target_px.x - handle_px.x,
            drag_target_px.y - handle_px.y,
        )));
    app.update();
    let _ = drain_events(&mut app);
    assert!(
        app.world().resource::<InteractionState>().dragging(),
        "crop face drag must remain active during drag motion"
    );
    let dragged_scale_y = app
        .world()
        .resource::<ViewportCrop>()
        .box_pose
        .transform
        .scale
        .y;
    assert!(
        dragged_scale_y < initial_crop_scale_y - 0.1,
        "dragging +Y crop handle inward must reduce crop height (before={initial_crop_scale_y}, after={dragged_scale_y})"
    );

    // Frame 4: release at the dragged coordinate; explicit Edit crop stays active.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.apply_remote_command(InputCommand::PointerMotion(native_motion(
            6,
            drag_target_px.x,
            drag_target_px.y,
            0.0,
            0.0,
        )));
        input.apply_remote_command(InputCommand::ButtonState(ButtonState {
            sequence: 2,
            stream_generation: 1,
            buttons: PointerButtons::default(),
            modifiers: InputModifiers::default(),
        }));
    }
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "release crop drag");
    let authority = app.world().resource::<InteractionState>();
    assert!(!authority.dragging(), "release must complete the face drag");
    assert!(
        authority.crop_tool_active(),
        "explicit Edit crop tool must remain active after completing a face drag"
    );
    assert!(
        app.world()
            .resource::<ViewportCrop>()
            .box_pose
            .transform
            .scale
            .y
            < initial_crop_scale_y - 0.1,
        "completed face drag must keep the updated crop height"
    );
}

#[test]
fn native_ordered_hover_preserves_explicit_section_tool() {
    let (mut app, anchor) = native_ordered_gizmo_test_app();

    push_local(
        &mut app,
        "sub-section-hover",
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let _ = drain_events(&mut app);

    push_local(
        &mut app,
        "select-box",
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor.clone()],
            primary: Some(anchor),
        },
    );
    app.update();
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ReplaceSelection");
    let model = latest_interaction(&events).expect("post-selection interaction state");

    invoke_action(
        &mut app,
        "enable-section",
        &model,
        InteractionActionId::EnableSection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "EnableSection");
    let model = latest_interaction(&events).expect("post-EnableSection interaction state");

    invoke_action(
        &mut app,
        "begin-section",
        &model,
        InteractionActionId::ManipulateSection,
    );
    app.update();
    let events = drain_events(&mut app);
    assert_no_rejections(&events, "ManipulateSection");
    let model = latest_interaction(&events).expect("post-ManipulateSection interaction state");
    assert_eq!(
        model.active_tool.map(|tool| tool.kind),
        Some(InteractionToolKind::SectionManipulation),
        "ManipulateSection must enter explicit SectionBox tool"
    );

    let initial_epoch = app
        .world()
        .resource::<ViewportNavigationInput>()
        .primary_epoch();
    let initial_gesture_revision = app
        .world()
        .resource::<ViewportNavigationInput>()
        .gesture_revision();

    for step in 1..=3_u64 {
        app.world_mut()
            .resource_mut::<ViewportNavigationInput>()
            .apply_remote_command(InputCommand::PointerMotion(native_motion(
                step,
                400.0 + step as f32 * 12.0,
                300.0 - step as f32 * 8.0,
                12.0,
                -8.0,
            )));
        app.update();
        let events = drain_events(&mut app);
        assert_no_rejections(&events, "native hover over section box");
        let input = app.world().resource::<ViewportNavigationInput>();
        assert_eq!(
            input.primary_epoch(),
            initial_epoch,
            "native ordered hover must not advance primary_epoch during SectionBox tool"
        );
        assert_eq!(
            input.gesture_revision(),
            initial_gesture_revision,
            "native ordered hover must not advance gesture_revision during SectionBox tool"
        );
        assert!(
            app.world().resource::<InteractionState>().active(),
            "explicit SectionBox tool must stay active during native ordered hover"
        );
        if let Some(published) = latest_interaction(&events) {
            assert_eq!(
                published.active_tool.map(|tool| tool.kind),
                Some(InteractionToolKind::SectionManipulation),
                "published active_tool must stay SectionBox after hover frame {step}"
            );
        }
    }

    app.update();
    assert!(
        app.world().resource::<InteractionState>().active(),
        "explicit SectionBox tool must remain active after native ordered hover"
    );
    assert!(app.world().resource::<SectionBoxState>().enabled);
}

#[test]
fn host_ui_pointer_capture_and_unauthorized_origin_clear_reliable_pointer_while_pending_input_retires()
 {
    let (mut app, _anchor) = readiness_test_app();
    app.insert_resource(HostUiInputCapture {
        wants_pointer: true,
        wants_keyboard: false,
    });

    // 1. HostUiInputCapture { wants_pointer: true } drops reliable_pointer so a later
    // bare ButtonState(primary=true) cannot rearm from a snapshot captured over host UI.
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .apply_remote_command(InputCommand::PointerMotion(native_motion(
            1, 200.0, 180.0, 5.0, 2.0,
        )));
    app.update();

    app.world_mut()
        .resource_mut::<HostUiInputCapture>()
        .wants_pointer = false;
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .apply_remote_command(InputCommand::ButtonState(ButtonState {
            sequence: 1,
            stream_generation: 1,
            buttons: PointerButtons {
                primary: true,
                secondary: false,
                auxiliary: false,
            },
            modifiers: InputModifiers::default(),
        }));
    app.update();
    {
        let input = app.world().resource::<ViewportNavigationInput>();
        assert!(
            !input.focused && !input.can_resolve_pick(),
            "stale snapshot captured while host UI owned the pointer must not rearm"
        );
        assert!(input.held_gesture_id().is_none());
    }

    // 2. Unauthorized controller origin rejection also clears reliable_pointer.
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.bind_command_origin(CommandOrigin::Controller(SessionId::new("foreign")));
        input.begin_stream_generation(2);
        input.release_input();
        input.apply_remote_command(InputCommand::PointerMotion(PointerMotion {
            sequence: 1,
            geometry_revision: 0,
            stream_generation: 2,
            x_css_pixels: 210.0,
            y_css_pixels: 190.0,
            dx_css_pixels: 2.0,
            dy_css_pixels: 0.0,
            wheel_x: 0.0,
            wheel_y: 0.0,
            viewport_css_width: 1280.0,
            viewport_css_height: 720.0,
        }));
    }
    app.update();
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.apply_remote_command(InputCommand::ButtonState(ButtonState {
            sequence: 1,
            stream_generation: 2,
            buttons: PointerButtons {
                primary: true,
                secondary: false,
                auxiliary: false,
            },
            modifiers: InputModifiers::default(),
        }));
        assert!(
            !input.focused && !input.can_resolve_pick(),
            "unauthorized controller rejection must clear reliable_pointer"
        );
    }

    // 3. Genuine pending ordered input while !can_resolve_pick() still retires
    // and increments primary_epoch (held button / queued edge and non-zero delta).
    let (mut app, _anchor) = readiness_test_app();
    let epoch_before_edge = app
        .world()
        .resource::<ViewportNavigationInput>()
        .primary_epoch();
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .record_button_state(PointerButtons {
            primary: true,
            secondary: false,
            auxiliary: false,
        });
    app.update();
    {
        let input = app.world().resource::<ViewportNavigationInput>();
        assert!(
            input.primary_epoch() > epoch_before_edge,
            "genuine queued button press while unfocused must still retire and advance primary_epoch"
        );
        assert!(!input.has_pending_ordered_input());
    }

    let epoch_before_delta = app
        .world()
        .resource::<ViewportNavigationInput>()
        .primary_epoch();
    app.world_mut()
        .resource_mut::<ViewportNavigationInput>()
        .pointer_delta = Vec2::new(6.0, 0.0);
    app.update();
    {
        let input = app.world().resource::<ViewportNavigationInput>();
        assert!(
            input.primary_epoch() > epoch_before_delta,
            "non-zero pointer_delta while unfocused must still retire and advance primary_epoch"
        );
        assert!(!input.has_pending_ordered_input());
    }
}
