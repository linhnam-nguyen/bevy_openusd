use super::*;
use viewport_protocol::ViewportCommand;

// Exercise the real dispatcher and selection consumer in their production
// order. Only the asynchronous GPU readback is replaced by a deterministic
// qualified result; the Glacial core and scene-anchor observers are real.
#[derive(bevy::ecs::schedule::ScheduleLabel, Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct InteractionDispatchFixture;

#[derive(Resource, Default)]
struct AdmittedCameraSamples(Vec<crate::viewport::navigation::input::navigation::NavigationSample>);

fn fixture_readback(
    clicks: Res<PointClick>,
    index: Res<SceneAnchorIndex>,
    mut hovered: ResMut<HoveredTarget>,
) {
    let Some(next) = clicks.pending.front() else {
        return;
    };
    let id = if next.pointer.x < 400.0 { 1 } else { 2 };
    let anchor = index
        .point_anchor("/World/Instancer", id)
        .expect("registered occurrence");
    hovered.last_click_sequence = Some(next.sequence);
    hovered.last_pointer_position = Some(next.pointer);
    hovered.last_viewport_size = Some(next.viewport_size);
    hovered.pending_gpu_point_pick = None;
    hovered.pick_valid = true;
    hovered.raw_hit = Some(viewport_protocol::viewport::interaction::GeometricHit {
        anchor,
        world_point: [0.0, 0.0, 0.0],
    });
}

fn fixture_camera_boundary(
    mut input: ResMut<ViewportNavigationInput>,
    mut samples: ResMut<AdmittedCameraSamples>,
) {
    // Same consuming boundary as drive_pan_orbit_camera. The test asserts
    // admission, not numerical Bevy smoothing or GPU frame presentation.
    let sample = input.take_camera_sample();
    if sample.delta != Vec2::ZERO || sample.wheel != Vec2::ZERO {
        samples.0.push(sample);
    }
}

fn observe_fixture_view(world: &mut World) {
    use bevy_glacial::gizmo::GizmoCamera;
    let revision = world.resource::<SectionBoxState>().revision;
    let mut query = world.query_filtered::<(Entity, &Camera, &GlobalTransform, &Transform, &Projection), With<GizmoCamera>>();
    let (entity, camera, global, local, projection) = query.single(world).unwrap();
    let stamp = pick_view_stamp(
        entity,
        camera,
        global,
        local,
        Some(projection),
        None,
        Some(revision),
        None,
    )
    .unwrap();
    let mut hovered = world.resource_mut::<HoveredTarget>();
    if hovered.last_pick_view != Some(stamp) {
        hovered.pick_view_epoch += 1;
    }
    hovered.last_pick_view = Some(stamp);
    hovered.pick_view_changed = false;
}

fn dispatch_fixture() -> App {
    use crate::viewport::navigation::interaction::{InteractionState, prepare_interaction};
    use crate::viewport::navigation::section_box::{
        SectionBoxGizmoTarget, sync_section_box_gizmo_target,
    };
    use crate::viewport::navigation::selection::SelectedTargets;
    use crate::viewport::rendering::scene::register_scene_index_observers;
    use bevy::asset::{AssetApp, AssetPlugin};
    use bevy::camera::RenderTargetInfo;
    use bevy::window::PrimaryWindow;
    use bevy_glacial::gizmo::{
        BoundsGizmoTarget, GizmoCamera, GizmoTarget, TransformGizmoPlugin,
        mouse_interact::ExternalGizmoInput,
    };
    use usd_bevy::route::instancer::UsdPointOccurrence;
    let mut app = App::new();
    // Build the real Glacial plugin resources without starting RenderApp.
    // Run only the focused schedule below, not unrelated window/render systems.
    app.add_plugins((MinimalPlugins, AssetPlugin::default()));
    app.init_asset::<bevy::shader::Shader>();
    app.add_plugins(TransformGizmoPlugin);
    app.init_resource::<ExternalGizmoInput>()
        .init_resource::<ViewportNavigationInput>()
        .init_resource::<InteractionState>()
        .init_resource::<SectionBoxState>()
        .init_resource::<PointClick>()
        .init_resource::<HoveredTarget>()
        .init_resource::<SelectedTargets>()
        .init_resource::<SceneAnchorIndex>()
        .init_resource::<ViewportCommandInbox>()
        .init_resource::<AdmittedCameraSamples>()
        .init_schedule(InteractionDispatchFixture)
        .add_systems(
            InteractionDispatchFixture,
            (
                prepare_interaction,
                fixture_camera_boundary,
                sync_section_box_gizmo_target,
                fixture_readback,
                select_point_click,
            )
                .chain(),
        );
    register_scene_index_observers(&mut app);
    let world = app.world_mut();
    world.spawn((Window::default(), PrimaryWindow));
    let mut camera = Camera::default();
    let projection = Projection::Perspective(PerspectiveProjection::default());
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let transform = Transform::from_xyz(0.0, 0.0, 10.0);
    world.spawn((
        Camera3d::default(),
        camera,
        projection,
        transform,
        GlobalTransform::from(transform),
        GizmoCamera,
    ));
    {
        let mut section = world.resource_mut::<SectionBoxState>();
        section.enabled = true;
        section.visible = true;
        section.transform = Transform::IDENTITY;
    }
    let generation = world
        .resource::<SectionBoxState>()
        .bounds_context_generation;
    world.spawn((
        SectionBoxGizmoTarget,
        Transform::IDENTITY,
        GizmoTarget::default(),
        BoundsGizmoTarget::new(generation),
    ));
    for id in [1, 2] {
        world.spawn(UsdPointOccurrence {
            instancer: std::sync::Arc::from("/World/Instancer"),
            logical_id: id,
            authored: true,
            incarnation: 0,
            masked: false,
        });
    }
    world.flush();
    {
        let mut input = world.resource_mut::<ViewportNavigationInput>();
        input.viewport_size = Vec2::new(800.0, 600.0);
        input.enable_ordered_camera();
    }
    observe_fixture_view(world);
    app
}

fn fixture_button(world: &mut World, position: Vec2, primary: bool, secondary: bool) {
    let mut input = world.resource_mut::<ViewportNavigationInput>();
    input.pointer_position = Some(position);
    input.record_button_state(viewport_protocol::PointerButtons {
        primary,
        secondary,
        auxiliary: false,
    });
}

fn fixture_tap(world: &mut World, position: Vec2) {
    fixture_button(world, position, true, false);
    fixture_button(world, position, false, false);
}

fn fixture_dispatch(world: &mut World) {
    world.run_schedule(InteractionDispatchFixture);
}

fn fixture_take_selection(world: &mut World) -> SceneAnchor {
    let envelope = world
        .resource_mut::<ViewportCommandInbox>()
        .pop()
        .expect("one selection command");
    let ViewportCommand::SelectTarget {
        target: Some(target),
    } = envelope.command
    else {
        panic!("expected a point selection");
    };
    world
        .resource_mut::<crate::viewport::navigation::selection::SelectedTargets>()
        .replace(viewport_protocol::SelectionReadModel {
            targets: vec![target.clone()],
            primary: Some(target.clone()),
        })
        .unwrap();
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
    target
}

fn fixture_gizmo_hit(world: &mut World) -> Vec2 {
    use crate::viewport::navigation::section_box::SectionBoxGizmoTarget;
    use bevy::ecs::system::RunSystemOnce;
    use bevy_glacial::gizmo::{BoundsGizmoTarget, ExternalGizmoDriver, GizmoCamera};
    fn hit(
        driver: ExternalGizmoDriver,
        camera: Query<(&Camera, &GlobalTransform), With<GizmoCamera>>,
        target: Query<(Entity, &Transform, &BoundsGizmoTarget), With<SectionBoxGizmoTarget>>,
    ) -> Vec2 {
        let (camera, global) = camera.single().unwrap();
        let (entity, transform, bounds) = target.single().unwrap();
        // Find an actual hit on the renderer's configured core, not a
        // hard-coded synthetic lease or test-only classification hook.
        for y in (240..=360).step_by(4) {
            for x in (320..=480).step_by(4) {
                let point = Vec2::new(x as f32, y as f32);
                if driver.probe_press(point, camera, global, 1.0, entity, transform, Some(bounds))
                    == Some(true)
                {
                    return point;
                }
            }
        }
        panic!("fixture must contain a pickable Glacial handle");
    }
    world.run_system_once(hit).unwrap()
}

#[test]
fn dispatcher_two_normal_clicks_with_visible_section_execute_once_in_order() {
    let mut app = dispatch_fixture();
    let world = app.world_mut();
    let first = world
        .resource::<SceneAnchorIndex>()
        .point_anchor("/World/Instancer", 1)
        .unwrap();
    let second = world
        .resource::<SceneAnchorIndex>()
        .point_anchor("/World/Instancer", 2)
        .unwrap();
    fixture_tap(world, Vec2::new(20.0, 20.0));
    fixture_tap(world, Vec2::new(780.0, 580.0));
    fixture_dispatch(world); // classify first; both original misses certified
    fixture_dispatch(world); // resolve first qualified readback
    assert_eq!(fixture_take_selection(world), first);
    // Selection authority changes; camera, actual box/clip geometry and
    // scene remain fixed. The original definite miss stays eligible.
    assert_eq!(
        world
            .resource::<crate::viewport::navigation::selection::SelectedTargets>()
            .revision(),
        1
    );
    fixture_dispatch(world);
    fixture_dispatch(world);
    assert_eq!(fixture_take_selection(world), second);
    fixture_dispatch(world);
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
}

#[test]
fn dispatcher_stale_potential_gizmo_never_becomes_normal_selection() {
    let mut app = dispatch_fixture();
    let world = app.world_mut();
    let hit = fixture_gizmo_hit(world);
    fixture_tap(world, Vec2::new(20.0, 20.0));
    fixture_tap(world, hit);
    fixture_dispatch(world);
    fixture_dispatch(world);
    fixture_take_selection(world);
    for _ in 0..3 {
        fixture_dispatch(world);
    }
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
    assert!(
        !world
            .resource::<crate::viewport::navigation::interaction::InteractionState>()
            .active()
    );
}

#[test]
fn dispatcher_tool_completion_then_normal_click_executes_exactly_once() {
    use crate::viewport::navigation::interaction::InteractionState;
    let mut app = dispatch_fixture();
    let world = app.world_mut();
    let hit = fixture_gizmo_hit(world);
    fixture_button(world, hit, true, false);
    fixture_dispatch(world);
    assert!(world.resource::<InteractionState>().dragging());
    observe_fixture_view(world);
    fixture_button(world, hit, false, false);
    fixture_tap(world, Vec2::new(780.0, 580.0));
    fixture_dispatch(world);
    assert!(!world.resource::<InteractionState>().active());
    for _ in 0..2 {
        fixture_dispatch(world);
    }
    let expected = world
        .resource::<SceneAnchorIndex>()
        .point_anchor("/World/Instancer", 2)
        .unwrap();
    assert_eq!(fixture_take_selection(world), expected);
    fixture_dispatch(world);
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
}

#[test]
fn dispatcher_cancelled_tool_chord_cannot_leak_navigation_but_independent_orbit_can() {
    use crate::viewport::navigation::input::NavigationMotion;
    use crate::viewport::navigation::interaction::InteractionState;
    for packed in [false, true] {
        let mut app = dispatch_fixture();
        let world = app.world_mut();
        let hit = fixture_gizmo_hit(world);
        fixture_button(world, hit, true, false);
        if !packed {
            fixture_dispatch(world);
            assert!(world.resource::<InteractionState>().dragging());
            observe_fixture_view(world);
        }
        fixture_button(world, hit, true, true); // cancels the claimed tool sequence
        let end = hit + Vec2::new(8.0, 6.0);
        world
            .resource_mut::<ViewportNavigationInput>()
            .record_ordered_position(Some(end));
        if !packed {
            fixture_dispatch(world);
        }
        fixture_button(world, end, false, false);
        if !packed {
            fixture_dispatch(world);
        }
        assert!(world.resource::<AdmittedCameraSamples>().0.is_empty());
        let start = Vec2::new(100.0, 100.0);
        fixture_button(world, start, true, false);
        fixture_button(world, start, true, true);
        let end = start + Vec2::new(7.0, 4.0);
        world
            .resource_mut::<ViewportNavigationInput>()
            .record_ordered_position(Some(end));
        fixture_button(world, end, false, false);
        for _ in 0..5 {
            fixture_dispatch(world);
        }
        let samples = &world.resource::<AdmittedCameraSamples>().0;
        assert_eq!(samples.len(), 1, "only the independent orbit is admitted");
        assert_eq!(samples[0].motion, NavigationMotion::Orbit);
        assert_eq!(samples[0].delta, Vec2::new(7.0, 4.0));
        assert!(!world.resource::<InteractionState>().active());
        assert!(world.resource::<ViewportCommandInbox>().is_empty());
    }
}

#[test]
fn dispatcher_glacial_release_captures_final_pose_before_reacquisition() {
    use crate::viewport::navigation::interaction::InteractionState;
    let mut app = dispatch_fixture();
    let world = app.world_mut();
    let hit = fixture_gizmo_hit(world);
    fixture_button(world, hit, true, false);
    fixture_dispatch(world);
    assert!(world.resource::<InteractionState>().dragging());
    let before_release = world.resource::<SectionBoxState>().transform;
    let end = hit + Vec2::new(29.0, 17.0);

    fixture_button(world, end, false, false);
    fixture_dispatch(world);

    let committed = world.resource::<SectionBoxState>().transform;
    assert_ne!(
        committed, before_release,
        "the final coordinate moves the live gizmo"
    );
    assert!(!world.resource::<InteractionState>().active());
    assert!(world.resource::<ViewportCommandInbox>().is_empty());
    observe_fixture_view(world);
    let next_hit = fixture_gizmo_hit(world);
    fixture_button(world, next_hit, true, false);
    fixture_dispatch(world);
    assert!(world.resource::<InteractionState>().dragging());
}

#[test]
fn dispatcher_retired_unsubscribed_input_cannot_commit_glacial_release() {
    use bevy::ecs::schedule::Schedule;
    use viewport_protocol::{FocusState, InputCommand};

    use crate::app::hosts::native::{NativeControl, NativePresentation, NativeRequest};
    use crate::viewport::navigation::interaction::{InteractionState, NativeInteractionController};

    let mut app = dispatch_fixture();
    let world = app.world_mut();
    world.init_resource::<crate::api::RenderServerInterface>();
    world.insert_resource(NativePresentation);
    let bus = world
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    let mut drain = Schedule::default();
    drain.add_systems(crate::api::apply_remote_navigation_input);
    let focus = || {
        InputCommand::FocusChanged(FocusState {
            focused: true,
            sequence: 1,
        })
    };
    let (a, _, a_id) = NativeControl::open_for_authority_test_on(bus.clone());
    world.insert_resource(NativeInteractionController(a.clone()));
    bus.submit_reliable_input(focus()).unwrap();
    drain.run(world);
    assert!(!world.resource::<InteractionState>().has_subscriber());
    let original = world.resource::<SectionBoxState>().transform;
    let hit = fixture_gizmo_hit(world);
    fixture_button(world, hit, true, false);
    fixture_dispatch(world);
    assert!(world.resource::<InteractionState>().dragging());

    let preview = hit + Vec2::new(29.0, 17.0);
    fixture_button(world, preview, true, false);
    fixture_dispatch(world);
    assert_ne!(world.resource::<SectionBoxState>().transform, original);
    fixture_button(world, preview + Vec2::new(30.0, 10.0), false, false);
    a.dispatch(NativeRequest::Retire { session: a_id }).unwrap();
    // The queued release still has A's input origin, even after B subscribes.
    let (b, _, b_id) = NativeControl::open_for_authority_test_on(bus.clone());
    world.insert_resource(NativeInteractionController(b));
    world
        .resource_mut::<InteractionState>()
        .subscribe(Some(b_id));
    fixture_dispatch(world);
    assert_eq!(world.resource::<SectionBoxState>().transform, original);
    assert!(!world.resource::<InteractionState>().active());
    assert!(world.resource::<InteractionState>().has_subscriber());
    assert!(world.resource::<ViewportCommandInbox>().is_empty());

    bus.submit_reliable_input(focus()).unwrap();
    drain.run(world);
    // The rollback's scheduled reset removed the retired physical target.
    fixture_dispatch(world);
    observe_fixture_view(world);
    let next_hit = fixture_gizmo_hit(world);
    fixture_button(world, next_hit, true, false);
    fixture_dispatch(world);
    fixture_button(world, next_hit + Vec2::new(29.0, 17.0), false, false);
    fixture_dispatch(world);
    assert_ne!(world.resource::<SectionBoxState>().transform, original);
    assert!(!world.resource::<InteractionState>().active());
}

#[test]
fn dispatcher_pick_keeps_original_controller_across_retirement() {
    use crate::app::hosts::native::{NativeControl, NativePresentation, NativeRequest};
    use crate::viewport::navigation::interaction::NativeInteractionController;
    use bevy::ecs::schedule::Schedule;
    use viewport_protocol::{FocusState, InputCommand, ViewportEvent};

    let mut app = dispatch_fixture();
    let mut commands = crate::api::test_harness::cached_playback_command_schedule(&mut app);
    let world = app.world_mut();
    world.init_resource::<crate::api::RenderServerInterface>();
    world.insert_resource(NativePresentation);
    let bus = world
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    let mut input = Schedule::default();
    input.add_systems(crate::api::apply_remote_navigation_input);
    let focus = || {
        InputCommand::FocusChanged(FocusState {
            focused: true,
            sequence: 1,
        })
    };
    let (a, _, a_id) = NativeControl::open_for_authority_test_on(bus.clone());
    world.insert_resource(NativeInteractionController(a.clone()));
    bus.submit_reliable_input(focus()).unwrap();
    input.run(world);
    fixture_tap(world, Vec2::new(20.0, 20.0));
    fixture_dispatch(world);
    fixture_dispatch(world);
    assert!(!world.resource::<ViewportCommandInbox>().is_empty());
    assert!(
        world
            .resource::<super::super::SelectedTargets>()
            .0
            .targets
            .is_empty()
    );

    a.dispatch(NativeRequest::Retire {
        session: a_id.clone(),
    })
    .unwrap();
    let (b, _, b_id) = NativeControl::open_for_authority_test_on(bus.clone());
    world.insert_resource(NativeInteractionController(b));
    bus.submit_reliable_input(focus()).unwrap();
    input.run(world);
    commands.run(world);

    assert!(
        world
            .resource::<super::super::SelectedTargets>()
            .0
            .targets
            .is_empty()
    );
    let event = world
        .resource_mut::<crate::api::ViewportEventOutbox>()
        .pop()
        .unwrap();
    assert!(
        matches!(event.event, ViewportEvent::CommandRejected { ref reason, .. }
        if reason == "Viewport action origin is no longer the current controller")
    );
    assert!(event.admits_delivery_to(&a_id));
    assert!(!event.admits_delivery_to(&b_id));

    fixture_tap(world, Vec2::new(780.0, 580.0));
    fixture_dispatch(world);
    fixture_dispatch(world);
    commands.run(world);
    let expected = world
        .resource::<SceneAnchorIndex>()
        .point_anchor("/World/Instancer", 2)
        .unwrap();
    assert_eq!(
        world
            .resource::<super::super::SelectedTargets>()
            .0
            .primary
            .as_ref(),
        Some(&expected)
    );
}

#[test]
fn idle_pick_state_requires_no_new_input_or_camera_revision() {
    let input = ViewportNavigationInput::default();
    let mut state = HoveredTarget {
        last_pointer_position: input.pointer_position,
        last_viewport_size: Some(input.viewport_size),
        last_camera_local: Some(Transform::IDENTITY),
        last_camera_global: Some(Transform::IDENTITY),
        last_clip_from_view: Some(Mat4::IDENTITY),
        last_focused: Some(input.focused),
        last_scene_revision: Some(4),
        ..default()
    };

    assert_eq!(state.last_pointer_position, input.pointer_position);
    assert_eq!(state.last_viewport_size, Some(input.viewport_size));
    assert_eq!(state.last_scene_revision, Some(4));

    state.last_pointer_position = Some(Vec2::new(4.0, 2.0));
    assert_ne!(state.last_pointer_position, input.pointer_position);
}

#[test]
fn hover_pick_stats_start_without_raycasts() {
    assert_eq!(HoverPickStats::default().raycasts, 0);
    assert_eq!(HoverPickStats::default().skipped_idle_frames, 0);
}

#[test]
fn remote_css_pointer_maps_to_actual_camera_viewport() {
    let mapped = map_pointer_to_camera_viewport(
        Vec2::new(480.0, 270.0),
        Vec2::new(960.0, 540.0),
        Vec2::new(1920.0, 1080.0),
    );
    assert!(mapped.abs_diff_eq(Vec2::new(960.0, 540.0), 1e-5));
}

#[test]
fn remote_css_pointer_maps_non_two_x_camera_viewport() {
    let mapped = map_pointer_to_camera_viewport(
        Vec2::new(375.0, 225.0),
        Vec2::new(1000.0, 600.0),
        Vec2::new(1500.0, 900.0),
    );
    assert!(mapped.abs_diff_eq(Vec2::new(562.5, 337.5), 1e-5));
    let letterboxed = map_pointer_to_camera_viewport(
        Vec2::new(400.0, 50.0),
        Vec2::new(800.0, 600.0),
        Vec2::new(1600.0, 900.0),
    );
    assert!(letterboxed.abs_diff_eq(Vec2::new(800.0, -50.0), 1e-5));
}

#[test]
fn same_update_remote_taps_retain_reliable_positions() {
    use viewport_protocol::{ButtonState, InputCommand, PointerButtons, PointerMotion};
    let mut nav = crate::viewport::navigation::input::ViewportNavigationInput::default();
    let position = |sequence, x, y| PointerMotion {
        sequence,
        geometry_revision: 0,
        x_css_pixels: x,
        y_css_pixels: y,
        dx_css_pixels: 0.0,
        dy_css_pixels: 0.0,
        wheel_x: 0.0,
        wheel_y: 0.0,
        viewport_css_width: 320.0,
        viewport_css_height: 240.0,
        stream_generation: 1,
    };
    nav.apply_pointer_motion(position(50, 200.0, 120.0));
    for (index, (pressed, x, y)) in [
        (true, 3., 4.),
        (false, 3., 4.),
        (true, 7., 8.),
        (false, 7., 8.),
    ]
    .into_iter()
    .enumerate()
    {
        let sequence = index as u64 + 1;
        nav.apply_remote_command(InputCommand::PointerMotion(position(sequence, x, y)));
        nav.apply_remote_command(InputCommand::ButtonState(ButtonState {
            sequence,
            buttons: PointerButtons {
                primary: pressed,
                ..default()
            },
            modifiers: default(),
            stream_generation: 1,
        }));
    }
    nav.reset_frame_motion();
    let (edges, overflow) = nav.take_primary_edges();
    assert!(!overflow);
    assert_eq!(
        edges.iter().map(|edge| edge.phase).collect::<Vec<_>>(),
        [
            GesturePhase::Press,
            GesturePhase::Release,
            GesturePhase::Press,
            GesturePhase::Release,
        ]
    );
    assert_eq!(edges[0].position, Some(Vec2::new(3.0, 4.0)));
    assert_eq!(edges[3].position, Some(Vec2::new(7.0, 8.0)));
    assert_eq!(nav.pointer_position, Some(Vec2::new(200.0, 120.0)));
    assert!(nav.take_primary_edges().0.is_empty());
    nav.record_button_state(PointerButtons {
        primary: true,
        ..Default::default()
    });
    nav.begin_stream_generation(17);
    assert!(nav.take_primary_edges().0.is_empty());
}
#[test]
fn queued_click_rejects_changed_view_and_returned_camera_pose() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let base = PickViewStamp {
        camera,
        world_from_view: Mat4::IDENTITY,
        camera_local: Transform::IDENTITY,
        clip_from_view: Mat4::IDENTITY,
        pending_clip_from_view: None,
        logical_viewport: Vec2::new(800.0, 600.0),
        physical_viewport: Some((UVec2::ZERO, UVec2::new(800, 600))),
        gpu_representation: Some(4),
        section_box_revision: Some(7),
        section_clip_revision: Some(7),
    };
    let click = QueuedPickIntent {
        source_revision: None,
        sequence: 1,
        origin: CommandOrigin::TrustedLocal,
        pointer: Vec2::new(200.0, 100.0),
        viewport_size: Vec2::new(800.0, 600.0),
        generation: 10,
        scene_revision: 20,
        view_stamp: base,
        view_epoch: 9,
        operation: SelectionOperation::Replace,
        rectangle: None,
        kind: PickGestureKind::Selection,
        stamp: InteractionStamp {
            stage_generation: 0,
            scene_revision: 20,
            hierarchy_revision: 0,
            stream_generation: 10,
            camera_revision: 9,
            selection_revision: 0,
            gesture_revision: 0,
        },
    };
    assert!(current_click_view(&click, Some(base), 9, 10, 20));
    assert!(!current_click_view(&click, Some(base), 10, 10, 20));
    // Epoch change rejects V0→V1→V0, not just unequal last matrices.
    assert!(!current_click_view(&click, None, 9, 10, 20));
    assert!(!current_click_view(&click, Some(base), 9, 11, 20));
    assert!(!current_click_view(&click, Some(base), 9, 10, 21));
    for changed in [
        PickViewStamp {
            world_from_view: Mat4::from_translation(Vec3::X),
            ..base
        },
        PickViewStamp {
            camera_local: Transform::from_translation(Vec3::X),
            ..base
        },
        PickViewStamp {
            pending_clip_from_view: Some(Mat4::from_scale(Vec3::splat(2.0))),
            ..base
        },
        PickViewStamp {
            clip_from_view: Mat4::from_scale(Vec3::new(1.2, 1.0, 1.0)),
            ..base
        },
        PickViewStamp {
            logical_viewport: Vec2::new(1024.0, 600.0),
            ..base
        },
        PickViewStamp {
            physical_viewport: Some((UVec2::new(20, 0), UVec2::new(800, 600))),
            ..base
        },
        PickViewStamp {
            gpu_representation: Some(5),
            ..base
        },
        PickViewStamp {
            section_box_revision: Some(8),
            ..base
        },
        PickViewStamp {
            section_clip_revision: Some(8),
            ..base
        },
    ] {
        assert!(!current_click_view(&click, Some(changed), 9, 10, 20));
    }
    let other_camera = world.spawn_empty().id();
    assert!(!current_click_view(
        &click,
        Some(PickViewStamp {
            camera: other_camera,
            ..base
        }),
        9,
        10,
        20,
    ));

    // Three consecutive renderer observations: press at V0; a frame with no
    // button edges and V1; then release. The actual PointClick state must not
    // retain the V0 press after the no-edge frame.
    let primary_down = GestureEdge {
        phase: GesturePhase::Press,
        buttons: viewport_protocol::PointerButtons {
            primary: true,
            ..Default::default()
        },
        kind: PickGestureKind::Selection,
        dragged: false,
        gesture_revision: 0,
        position: Some(Vec2::new(200.0, 100.0)),
        modifiers: default(),
        viewport_size: Vec2::new(800.0, 600.0),
        generation: 10,
    };
    let stamped = StampedPress {
        source_revision: None,
        edge: primary_down,
        origin: CommandOrigin::TrustedLocal,
        view_stamp: base,
        view_epoch: 9,
        scene_revision: 20,
        stamp: InteractionStamp {
            stage_generation: 0,
            scene_revision: 20,
            hierarchy_revision: 0,
            stream_generation: 10,
            camera_revision: 9,
            selection_revision: 0,
            gesture_revision: 0,
        },
    };
    let mut point_click = PointClick::default();
    point_click.press = Some(stamped.clone());
    // Unchanged view (no edges) must keep the press for ordinary and box use.
    point_click.discard_stale_press(base, 9, 10, 20, primary_down.viewport_size);
    assert!(point_click.press.is_some());
    // Intervening observed camera change, with zero edges: cancel immediately.
    point_click.discard_stale_press(base, 10, 10, 20, primary_down.viewport_size);
    assert!(point_click.press.is_none());
    // Once lost, the previous press cannot be resurrected by V1 -> V0.
    point_click.discard_stale_press(base, 11, 10, 20, primary_down.viewport_size);
    assert!(point_click.press.is_none());

    // Independently invalidate scene, stream, viewport and camera transitions.
    for (view, epoch, generation, revision, viewport) in [
        (base, 9, 11, 20, primary_down.viewport_size),
        (base, 9, 10, 21, primary_down.viewport_size),
        (base, 9, 10, 20, Vec2::new(1024.0, 600.0)),
        (
            PickViewStamp {
                camera: other_camera,
                ..base
            },
            9,
            10,
            20,
            primary_down.viewport_size,
        ),
    ] {
        let mut state = PointClick::default();
        state.press = Some(stamped.clone());
        state.discard_stale_press(view, epoch, generation, revision, viewport);
        assert!(state.press.is_none());
    }
    // New, correctly stamped presses can still be accepted on a stable view.
    let mut stable = PointClick::default();
    stable.press = Some(stamped);
    for _ in 0..3 {
        stable.discard_stale_press(base, 9, 10, 20, primary_down.viewport_size);
        assert!(stable.press.is_some());
    }
}

#[test]
fn queued_click_remains_valid_only_in_unchanged_view() {
    let camera = World::new().spawn_empty().id();
    let view = PickViewStamp {
        camera,
        world_from_view: Mat4::IDENTITY,
        camera_local: Transform::IDENTITY,
        clip_from_view: Mat4::IDENTITY,
        pending_clip_from_view: None,
        logical_viewport: Vec2::new(640.0, 480.0),
        physical_viewport: None,
        gpu_representation: None,
        section_box_revision: None,
        section_clip_revision: None,
    };
    let click = QueuedPickIntent {
        source_revision: None,
        sequence: 42,
        origin: CommandOrigin::TrustedLocal,
        pointer: Vec2::new(20.0, 30.0),
        viewport_size: Vec2::new(640.0, 480.0),
        generation: 3,
        scene_revision: 5,
        view_stamp: view,
        view_epoch: 2,
        operation: SelectionOperation::Add,
        rectangle: None,
        kind: PickGestureKind::Selection,
        stamp: InteractionStamp {
            stage_generation: 0,
            scene_revision: 5,
            hierarchy_revision: 0,
            stream_generation: 3,
            camera_revision: 2,
            selection_revision: 0,
            gesture_revision: 0,
        },
    };
    assert!(current_click_view(&click, Some(view), 2, 3, 5));
}

#[test]
fn front_clipped_rear_surface_is_reached_on_same_mesh_ray() {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        bevy::asset::RenderAssetUsages::MAIN_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [-1., -1., 1.],
            [1., -1., 1.],
            [0., 1., 1.],
            [-1., -1., 0.],
            [1., -1., 0.],
            [0., 1., 0.],
        ],
    );
    let ray = Ray3d::new(Vec3::new(0., 0., 2.), Dir3::NEG_Z);
    for indexed in [false, true] {
        if indexed {
            mesh.insert_indices(Indices::U16((0..6).collect()));
        }
        let nearest = |keeps: fn(Vec3) -> bool| {
            nearest_section_clip_triangle(
                ray,
                &mesh,
                &GlobalTransform::IDENTITY,
                Some(Face::Back),
                keeps,
            )
            .unwrap()
        };
        assert_eq!(nearest(|_| true), Some(1.));
        assert_eq!(nearest(|point| (-0.5..=0.5).contains(&point.z)), Some(2.));
        assert_eq!(nearest(|_| false), None);
        let mirrored = GlobalTransform::from(Transform::from_scale(Vec3::new(-1., 1., 1.)));
        assert_eq!(
            nearest_section_clip_triangle(ray, &mesh, &mirrored, Some(Face::Front), |p| p.z <= 0.5),
            Ok(Some(2.))
        );
    }
}

#[test]
fn ray_parallel_to_box_outside_has_no_intersection() {
    assert!(!ray_overlaps_aabb(
        Vec3::new(2.0, 0.0, 0.0),
        Vec3::Y,
        Vec3::splat(-0.5),
        Vec3::splat(0.5),
    ));
}

impl HoveredTarget {
    pub(crate) fn observe_authority_test_view(world: &mut World) {
        let revision = world
            .get_resource::<SectionBoxState>()
            .filter(|section| section.enabled)
            .map(|section| section.revision);
        let mut query = world.query_filtered::<(Entity, &Camera, &GlobalTransform, &Transform, &Projection), With<Camera3d>>();
        let (entity, camera, global, local, projection) = query.single(world).unwrap();
        let stamp = pick_view_stamp(
            entity,
            camera,
            global,
            local,
            Some(projection),
            None,
            revision,
            None,
        )
        .unwrap();
        let mut hovered = world.resource_mut::<Self>();
        if hovered.last_pick_view != Some(stamp) {
            hovered.pick_view_epoch += 1;
        }
        hovered.last_pick_view = Some(stamp);
        hovered.pick_view_changed = false;
    }
}
