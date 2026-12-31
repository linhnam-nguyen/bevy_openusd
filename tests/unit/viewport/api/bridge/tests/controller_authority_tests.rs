//! Exercise real command executors with an actual Native handshake and a
//! deterministic retirement boundary (no sleeps or live GPU required).
use super::support::command_test_app;
use crate::api::bridge::tree::apply_tree_commands;
use crate::api::{
    CommandOrigin, ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommand,
    ViewportTreeCommandInbox,
};
use crate::app::hosts::native::{NativeControl, NativePresentation, NativeRequest};
use crate::viewport::navigation::input::ViewportNavigationInput;
use crate::viewport::navigation::interaction::{
    InteractionState, NativeInteractionController, ToolScope,
};
use crate::viewport::navigation::section_box::SectionBoxState;
use crate::viewport::rendering::scene::{SceneAnchorIndex, SelectedPrim, SelectedTargets};
use crate::viewport::stage::StageInfo;
use bevy::ecs::schedule::Schedule;
use bevy::prelude::*;
use viewport_protocol::{
    ClientCommand, ClientCommandEnvelope, FocusMode, SceneAnchor, SessionId, ViewportCommand,
    ViewportEvent,
};

fn owner(
    app: &mut App,
) -> (
    NativeControl,
    viewport_streaming::RenderServerInterface,
    SessionId,
) {
    app.init_resource::<crate::api::RenderServerInterface>();
    let bus = app
        .world()
        .resource::<crate::api::RenderServerInterface>()
        .shared();
    let (control, bus, session) = NativeControl::open_for_authority_test_on(bus);
    app.insert_resource(NativePresentation);
    app.insert_resource(NativeInteractionController(control.clone()));
    (control, bus, session)
}

fn enqueue(
    app: &mut App,
    control: &NativeControl,
    bus: &viewport_streaming::RenderServerInterface,
    session: &SessionId,
    id: &str,
    seq: u64,
    command: ViewportCommand,
) {
    let envelope = ClientCommandEnvelope::for_session(
        id,
        session.clone(),
        seq,
        ClientCommand::Viewport(command),
    );
    control
        .dispatch(NativeRequest::Command(envelope))
        .expect("authenticated enqueue");
    let _ = bus;
    let mut schedule = Schedule::default();
    schedule.add_systems(crate::api::drain_remote_commands);
    schedule.run(app.world_mut());
}

fn retire(control: &NativeControl, session: &SessionId) {
    control
        .dispatch(NativeRequest::Retire {
            session: session.clone(),
        })
        .unwrap();
}

fn drain(app: &mut App) -> Vec<viewport_protocol::ViewportEventEnvelope> {
    let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
    std::iter::from_fn(|| outbox.pop()).collect()
}

fn assert_rejected(app: &mut App, request: &str) {
    let events = drain(app);
    assert!(
        events.iter().any(|event| matches!(&event.event,
        ViewportEvent::CommandRejected { request_id, .. } if request_id == request)),
        "original request must be rejected: {request}"
    );
}

fn target(app: &mut App) -> (SceneAnchor, Entity) {
    let anchor = SceneAnchor::active_session("/World/Target");
    let entity = app.world_mut().spawn(Visibility::Visible).id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![(anchor.clone(), entity)]);
    (anchor, entity)
}

fn run_tree(app: &mut App) {
    let mut schedule = Schedule::default();
    schedule.add_systems(apply_tree_commands);
    schedule.run(app.world_mut());
}

#[test]
fn ordinary_focus_rejection_cannot_correlate_or_consume_sequence_for_replacement() {
    use crate::app::hosts::native::NativeReply;
    use viewport_protocol::ServerEvent;

    let mut app = command_test_app();
    let (a, a_bus, a_id) = owner(&mut app);
    enqueue(
        &mut app,
        &a,
        &a_bus,
        &a_id,
        "same-request",
        2,
        ViewportCommand::FocusTarget {
            target: SceneAnchor::active_session("/World/Missing"),
            mode: FocusMode::FrameTarget,
        },
    );
    app.update();
    run_tree(&mut app);
    let mut events = drain(&mut app);
    assert_eq!(events.len(), 1);
    let failure = events.pop().unwrap();
    assert!(matches!(&failure.event,
        ViewportEvent::CommandRejected { request_id, reason }
        if request_id == "same-request" && reason.contains("not present in the active scene")));
    assert!(failure.admits_delivery_to(&a_id));
    app.world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .push(failure.clone());

    retire(&a, &a_id);
    let (b, b_bus, b_id) = owner(&mut app);
    assert!(!failure.admits_delivery_to(&b_id));
    enqueue(
        &mut app,
        &b,
        &b_bus,
        &b_id,
        "same-request",
        2,
        ViewportCommand::ClearSelection,
    );
    app.update();
    let mut delivery = Schedule::default();
    delivery.add_systems(crate::api::publish_authoritative_events);
    delivery.run(app.world_mut());
    let NativeReply::Polled { events, .. } =
        b.dispatch(NativeRequest::Poll { session: b_id }).unwrap()
    else {
        panic!("expected replacement's polled viewport events");
    };
    assert_eq!(events.len(), 1);
    // The Native handshake consumes the first three server sequences.
    assert_eq!(events[0].sequence, 4);
    assert_eq!(events[0].request_id.as_deref(), Some("same-request"));
    assert!(matches!(
        events[0].event,
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied { .. })
    ));
}

#[test]
fn ordinary_selection_and_hierarchy_failures_keep_request_origin() {
    use crate::api::bridge::query::dispatch_scene_query_commands;
    use crate::api::bridge::state::SceneSearchRequests;
    use crate::api::query::SceneQueryService;
    use viewport_protocol::HierarchySource;

    let mut app = command_test_app();
    app.init_resource::<SceneSearchRequests>()
        .init_resource::<SceneQueryService>();
    let (a, bus, a_id) = owner(&mut app);
    let mut missing = SceneAnchor::active_session("/World/Missing");
    missing.instance_context = Some("point:unregistered".to_owned());
    enqueue(
        &mut app,
        &a,
        &bus,
        &a_id,
        "select",
        2,
        ViewportCommand::SelectTarget {
            target: Some(missing),
        },
    );
    enqueue(
        &mut app,
        &a,
        &bus,
        &a_id,
        "hierarchy",
        3,
        ViewportCommand::RequestHierarchyChildren {
            source: HierarchySource::BimClassification,
            parent_id: None,
            page: 0,
            page_size: 10,
        },
    );
    let mut queries = Schedule::default();
    queries.add_systems(dispatch_scene_query_commands);
    queries.run(app.world_mut());
    app.update();
    let events = drain(&mut app);
    assert_eq!(events.len(), 2);
    for (event, id) in events.iter().zip(["hierarchy", "select"]) {
        assert!(
            matches!(&event.event, ViewportEvent::CommandRejected { request_id, .. } if request_id == id)
        );
        assert!(event.admits_delivery_to(&a_id));
        assert!(!event.admits_delivery_to(&SessionId::new("other-session")));
    }
}

#[test]
fn retired_direct_command_cannot_clear_replacement_selection() {
    let mut app = command_test_app();
    let (anchor, _) = target(&mut app);
    let (a, a_bus, a_id) = owner(&mut app);
    enqueue(
        &mut app,
        &a,
        &a_bus,
        &a_id,
        "select-a",
        2,
        ViewportCommand::SelectTarget {
            target: Some(anchor.clone()),
        },
    );
    app.update();
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary.as_ref(),
        Some(&anchor)
    );
    drain(&mut app);
    let revision = app.world().resource::<SelectedTargets>().revision();
    enqueue(
        &mut app,
        &a,
        &a_bus,
        &a_id,
        "stale-clear",
        3,
        ViewportCommand::ClearSelection,
    );
    retire(&a, &a_id);
    let (b, b_bus, b_id) = owner(&mut app);
    app.update();
    assert_eq!(
        app.world().resource::<SelectedTargets>().revision(),
        revision
    );
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary.as_ref(),
        Some(&anchor)
    );
    assert_rejected(&mut app, "stale-clear");
    enqueue(
        &mut app,
        &b,
        &b_bus,
        &b_id,
        "current-clear",
        2,
        ViewportCommand::ClearSelection,
    );
    app.update();
    assert!(
        app.world()
            .resource::<SelectedTargets>()
            .0
            .targets
            .is_empty()
    );
    assert!(app.world().resource::<SelectedPrim>().0.is_none());
}

#[test]
fn retired_direct_cancellation_does_not_cancel_replacement_tool() {
    let mut app = command_test_app();
    let (a, a_bus, a_id) = owner(&mut app);
    enqueue(
        &mut app,
        &a,
        &a_bus,
        &a_id,
        "stale-disable",
        2,
        ViewportCommand::SetSectionBox { enabled: false },
    );
    retire(&a, &a_id);
    let (_, _, b_id) = owner(&mut app);
    let input = ViewportNavigationInput::default();
    let mut section = SectionBoxState::default();
    section.enabled = true;
    section.visible = true;
    let mut interaction = InteractionState::default();
    assert!(interaction.subscribe(Some(b_id.clone())));
    assert!(interaction.begin_section(
        true,
        &input,
        &CommandOrigin::Controller(b_id),
        ToolScope::default(),
        &section
    ));
    section.transform.translation = Vec3::X;
    let pose = section.transform;
    app.insert_resource(input)
        .insert_resource(section)
        .insert_resource(interaction);
    app.update();
    assert!(app.world().resource::<InteractionState>().active());
    assert_eq!(app.world().resource::<SectionBoxState>().transform, pose);
    assert_rejected(&mut app, "stale-disable");
}

#[test]
fn trusted_local_still_works_and_foreign_remote_origin_fails_closed() {
    let mut app = command_test_app();
    let (anchor, _) = target(&mut app);
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor.clone()),
        });
    app.update();
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary.as_ref(),
        Some(&anchor)
    );
    drain(&mut app);
    let mut envelope = viewport_protocol::ViewportCommandEnvelope::new(
        "foreign-clear",
        ViewportCommand::ClearSelection,
    );
    envelope.source_session = Some(SessionId::new("foreign-remote-controller"));
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .push(envelope);
    app.update();
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary.as_ref(),
        Some(&anchor)
    );
    assert_rejected(&mut app, "foreign-clear");
}

use crate::viewport::navigation::camera::{ArcballCamera, CameraMount, FlyTo};
use crate::viewport::navigation::interaction::publish_interaction;
use crate::viewport::navigation::selection::HoveredTarget;
use viewport_protocol::viewport::interaction::{
    InteractionActionId, InteractionReadModel, InteractionRequest,
};

fn focus_fixture() -> (App, SceneAnchor, Entity, Entity) {
    use bevy::camera::RenderTargetInfo;
    let mut app = command_test_app();
    app.init_resource::<ViewportNavigationInput>()
        .init_resource::<HoveredTarget>()
        .init_resource::<SectionBoxState>()
        .init_resource::<InteractionState>();
    app.world_mut()
        .resource_mut::<crate::viewport::stage::Spawned>()
        .0 = true;
    let anchor = SceneAnchor::active_session("/World/Target");
    let entity = app
        .world_mut()
        .spawn((
            Mesh3d::default(),
            Transform::from_xyz(3., 1., 0.),
            Visibility::Visible,
        ))
        .id();
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![(anchor.clone(), entity)]);
    let mut camera = Camera::default();
    let projection = Projection::Perspective(PerspectiveProjection::default());
    camera.computed.clip_from_view = projection.get_clip_from_view();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.,
    });
    let transform = Transform::from_xyz(0., 0., 10.);
    let camera_entity = app
        .world_mut()
        .spawn((
            Camera3d::default(),
            camera,
            projection,
            transform,
            GlobalTransform::from(transform),
            ArcballCamera::default(),
        ))
        .id();
    HoveredTarget::observe_authority_test_view(app.world_mut());
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor.clone()),
        });
    app.update();
    drain(&mut app);
    (app, anchor, entity, camera_entity)
}

fn subscribe(
    app: &mut App,
    control: &NativeControl,
    bus: &viewport_streaming::RenderServerInterface,
    session: &SessionId,
    seq: u64,
) -> InteractionReadModel {
    enqueue(
        app,
        control,
        bus,
        session,
        "subscribe",
        seq,
        ViewportCommand::Interaction {
            request: InteractionRequest::Subscribe,
        },
    );
    app.update();
    let mut schedule = Schedule::default();
    schedule.add_systems(publish_interaction);
    schedule.run(app.world_mut());
    let model = drain(app)
        .into_iter()
        .find_map(|event| match event.event {
            ViewportEvent::InteractionChanged { state } => Some(state),
            _ => None,
        })
        .expect("renderer published a current action token");
    assert_eq!(model.session.as_ref(), Some(session));
    assert!(
        model
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::FrameSelection.stable_id())
    );
    model
}

fn typed_focus(model: &InteractionReadModel) -> ViewportCommand {
    ViewportCommand::Interaction {
        request: InteractionRequest::Invoke {
            action_id: InteractionActionId::FrameSelection.stable_id().to_owned(),
            token: model.token,
            stamp: model.stamp,
            context_id: None,
            tool_token: None,
        },
    }
}

fn focus_state(app: &App, camera: Entity) -> String {
    let world = app.world();
    let arc = world.get::<ArcballCamera>(camera).unwrap();
    let selection = world.resource::<SelectedTargets>();
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{:?}|{:?}",
        world.resource::<FlyTo>(),
        world.resource::<CameraMount>(),
        world.get::<Transform>(camera),
        world.get::<GlobalTransform>(camera),
        arc.focus,
        arc.yaw,
        (arc.distance, arc.elevation, arc.zoom_target),
        selection.revision(),
        selection.0,
        world.resource::<SelectedPrim>().0
    )
}

fn assert_focus_origin(app: &App, request: &str, session: &SessionId, anchor: &SceneAnchor) -> u64 {
    let world = app.world();
    let work = world
        .resource::<ViewportTreeCommandInbox>()
        .pending_focus_for_authority_test()
        .expect("focus is pending");
    assert_eq!(work.origin, CommandOrigin::Controller(session.clone()));
    assert_eq!(
        work.stage_generation,
        Some(world.resource::<StageInfo>().activation_generation)
    );
    let ViewportTreeCommand::Focus {
        request_id,
        target,
        selection_revision,
        scene_revision,
        generation,
        ..
    } = &work.command
    else {
        panic!("expected focus");
    };
    assert_eq!(request_id, request);
    assert_eq!(target, anchor);
    assert_eq!(
        *selection_revision,
        world.resource::<SelectedTargets>().revision()
    );
    assert_eq!(
        *scene_revision,
        world.resource::<SceneAnchorIndex>().revision()
    );
    *generation
}

fn count_focus(events: &[viewport_protocol::ViewportEventEnvelope], request: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            event.request_id.as_deref() == Some(request)
                && matches!(&event.event, ViewportEvent::CameraTransitionStarted { .. })
        })
        .count()
}

fn assert_reason(events: &[viewport_protocol::ViewportEventEnvelope], id: &str, expected: &str) {
    assert!(events.iter().any(|event| matches!(&event.event,
        ViewportEvent::CommandRejected { request_id, reason } if request_id == id && reason.contains(expected))),
        "expected rejection {id}: {expected}, got {events:?}");
}

#[test]
fn actual_typed_focus_and_direct_focus_retry_across_retirement() {
    for typed in [false, true] {
        for (retry, retire_before_effect) in [(false, true), (true, true), (true, false)] {
            let (mut app, anchor, entity, camera) = focus_fixture();
            let (a, bus, a_id) = owner(&mut app);
            let command = if typed {
                typed_focus(&subscribe(&mut app, &a, &bus, &a_id, 2))
            } else {
                ViewportCommand::FocusTarget {
                    target: anchor.clone(),
                    mode: FocusMode::FrameTarget,
                }
            };
            enqueue(&mut app, &a, &bus, &a_id, "focus-a", 3, command.clone());
            app.update();
            let generation = assert_focus_origin(&app, "focus-a", &a_id, &anchor);
            let before = focus_state(&app, camera);
            if typed {
                enqueue(&mut app, &a, &bus, &a_id, "replayed-token", 4, command);
                app.update();
                assert_reason(
                    &drain(&mut app),
                    "replayed-token",
                    "Interaction state is not current",
                );
            }
            if retry {
                // No mesh AABB yet: run the production tree executor, which must defer.
                run_tree(&mut app);
                assert_eq!(
                    assert_focus_origin(&app, "focus-a", &a_id, &anchor),
                    generation
                );
                assert_eq!(focus_state(&app, camera), before);
                assert_eq!(count_focus(&drain(&mut app), "focus-a"), 0);
            }
            let replacement = if retire_before_effect {
                retire(&a, &a_id);
                Some(owner(&mut app))
            } else {
                None
            };
            app.world_mut().entity_mut(entity).insert(
                bevy::camera::primitives::Aabb::from_min_max(Vec3::splat(-1.), Vec3::splat(1.)),
            );
            run_tree(&mut app);
            let events = drain(&mut app);
            if let Some((b, bus, b_id)) = replacement {
                assert_reason(&events, "focus-a", "no longer the current controller");
                assert_eq!(count_focus(&events, "focus-a"), 0);
                assert_eq!(focus_state(&app, camera), before);
                let command = if typed {
                    typed_focus(&subscribe(&mut app, &b, &bus, &b_id, 2))
                } else {
                    ViewportCommand::FocusTarget {
                        target: anchor.clone(),
                        mode: FocusMode::FrameTarget,
                    }
                };
                enqueue(&mut app, &b, &bus, &b_id, "focus-b", 3, command);
                app.update();
                assert_focus_origin(&app, "focus-b", &b_id, &anchor);
                run_tree(&mut app);
                assert_eq!(count_focus(&drain(&mut app), "focus-b"), 1);
            } else {
                assert_eq!(count_focus(&events, "focus-a"), 1);
            }
            assert_ne!(focus_state(&app, camera), before);
            assert!(app.world().resource::<FlyTo>().remaining > 0.);
            assert_eq!(
                app.world().resource::<SelectedTargets>().0.primary.as_ref(),
                Some(&anchor)
            );
            assert_eq!(app.world().resource::<SelectedPrim>().0, Some(entity));
            run_tree(&mut app);
            assert!(drain(&mut app).is_empty());
        }
    }
}

#[test]
fn replacement_focus_supersedes_old_origin_with_correlated_rejection() {
    let (mut app, anchor, _, _) = focus_fixture();
    let (a, bus, a_id) = owner(&mut app);
    let command = ViewportCommand::FocusTarget {
        target: anchor.clone(),
        mode: FocusMode::FrameTarget,
    };
    enqueue(&mut app, &a, &bus, &a_id, "old-focus", 2, command.clone());
    app.update();
    assert_focus_origin(&app, "old-focus", &a_id, &anchor);
    retire(&a, &a_id);
    let (b, bus, b_id) = owner(&mut app);
    enqueue(&mut app, &b, &bus, &b_id, "new-focus", 2, command);
    app.update();
    assert_reason(
        &drain(&mut app),
        "old-focus",
        "superseded by another command origin",
    );
    assert_focus_origin(&app, "new-focus", &b_id, &anchor);
}

#[test]
fn explicit_authenticated_ingress_rejects_missing_session_and_wrong_stage() {
    let (mut app, anchor, _, camera) = focus_fixture();
    let (a, bus, a_id) = owner(&mut app);
    let before = focus_state(&app, camera);
    let missing =
        viewport_protocol::ViewportCommandEnvelope::new("missing", ViewportCommand::ClearSelection);
    assert!(
        bus.submit_authenticated_viewport_command(missing.clone())
            .is_err()
    );
    assert!(
        app.world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .push_authenticated(missing)
            .is_err()
    );
    let mut wrong = viewport_protocol::ViewportCommandEnvelope::new(
        "wrong-stage",
        ViewportCommand::ClearSelection,
    );
    wrong.source_session = Some(a_id.clone());
    wrong.stage_generation = Some(
        app.world()
            .resource::<StageInfo>()
            .activation_generation
            .wrapping_add(1),
    );
    bus.submit_authenticated_viewport_command(wrong).unwrap();
    let mut schedule = Schedule::default();
    schedule.add_systems(crate::api::drain_remote_commands);
    schedule.run(app.world_mut());
    app.update();
    assert_reason(&drain(&mut app), "wrong-stage", "stage was superseded");
    enqueue(
        &mut app,
        &a,
        &bus,
        &a_id,
        "missing-target",
        2,
        ViewportCommand::SetSubtreeVisibility {
            target: SceneAnchor::active_session("/Missing"),
            visible: false,
        },
    );
    app.update();
    run_tree(&mut app);
    assert_reason(
        &drain(&mut app),
        "missing-target",
        "not present in the active scene",
    );
    assert_eq!(focus_state(&app, camera), before);
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary.as_ref(),
        Some(&anchor)
    );
}

#[test]
fn retired_visibility_cannot_change_logical_resident_or_hierarchy_state() {
    use crate::cache::contract::HierarchyChildCount;
    use crate::cache::scene::hierarchy::{
        LogicalHierarchyCandidate, LogicalOccurrence, LogicalOccurrenceForest, LogicalPrimRecord,
    };
    use crate::viewport::rendering::scene::CurrentHierarchyProjection;
    use viewport_protocol::{HierarchyNodeId, HierarchySource, HierarchyVisibilityState};
    for hierarchy in [false, true] {
        let mut app = command_test_app();
        let root = SceneAnchor::active_session("/World");
        let resident = SceneAnchor::active_session("/World/Resident");
        let absent = SceneAnchor::active_session("/World/Nonresident");
        let entity = app.world_mut().spawn(Visibility::Visible).id();
        let records = [&root, &resident, &absent]
            .into_iter()
            .map(|anchor| LogicalPrimRecord {
                anchor: anchor.clone(),
                parent: (anchor != &root).then(|| root.clone()),
                prim_path: anchor.prim_path.clone(),
                label: anchor.prim_path.clone(),
                display_name: None,
                type_name: None,
                child_count: HierarchyChildCount::Known(if anchor == &root { 2 } else { 0 }),
                authored_visible: true,
                geometry_ref: None,
                movable_import_root: false,
            })
            .collect();
        let forest = LogicalOccurrenceForest {
            canonical: true,
            occurrences: [&root, &resident, &absent]
                .into_iter()
                .map(|anchor| {
                    (
                        anchor.clone(),
                        LogicalOccurrence {
                            parent: (anchor != &root).then(|| root.clone()),
                            children_unknown: false,
                            authored_visible: true,
                        },
                    )
                })
                .collect(),
        };
        let generation = app.world().resource::<StageInfo>().activation_generation;
        let projection = {
            let mut index = app.world_mut().resource_mut::<SceneAnchorIndex>();
            let projection = index.install_logical_hierarchy(
                LogicalHierarchyCandidate { records, forest },
                generation,
            );
            index.bind_authority_test_resident(entity, &resident.prim_path);
            assert!(index.resolve(&absent).is_none());
            projection
        };
        app.insert_resource(projection);
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SelectTarget {
                target: Some(resident.clone()),
            },
        );
        app.update();
        drain(&mut app);
        let (a, bus, a_id) = owner(&mut app);
        let command = if hierarchy {
            ViewportCommand::SetHierarchyNodeVisibility {
                source: HierarchySource::Prim,
                node_id: HierarchyNodeId::for_scene_anchor(&root),
                visible: false,
            }
        } else {
            ViewportCommand::SetSubtreeVisibility {
                target: root.clone(),
                visible: false,
            }
        };
        enqueue(&mut app, &a, &bus, &a_id, "hide-a", 2, command.clone());
        app.update();
        let snapshot = |app: &App| {
            let world = app.world();
            let index = world.resource::<SceneAnchorIndex>();
            let selection = world.resource::<SelectedTargets>();
            (
                index.revision(),
                [&root, &resident, &absent].map(|anchor| {
                    (
                        index.logical_visibility(anchor),
                        index.visibility_override(anchor),
                    )
                }),
                *world.get::<Visibility>(entity).unwrap(),
                format!(
                    "{:?}",
                    world.resource::<CurrentHierarchyProjection>().snapshot()
                ),
                selection.revision(),
                selection.0.clone(),
            )
        };
        let before = snapshot(&app);
        assert_eq!(before.1, [(Some(true), None); 3]);
        retire(&a, &a_id);
        let (b, bus, b_id) = owner(&mut app);
        run_tree(&mut app);
        let events = drain(&mut app);
        assert_reason(&events, "hide-a", "no longer the current controller");
        assert_eq!(snapshot(&app), before);
        enqueue(&mut app, &b, &bus, &b_id, "hide-b", 2, command);
        app.update();
        run_tree(&mut app);
        let after = snapshot(&app);
        assert_eq!(after.1, [(Some(false), Some(false)); 3]);
        assert_eq!(after.2, Visibility::Hidden);
        assert_ne!(after.3, before.3);
        assert_eq!((after.4, after.5), (before.4, before.5));
        let events = drain(&mut app);
        let hide_b_events: Vec<_> = events
            .iter()
            .filter(|event| event.request_id.as_deref() == Some("hide-b"))
            .collect();
        let root_node_id = HierarchyNodeId::for_scene_anchor(&root);
        if hierarchy {
            assert_eq!(hide_b_events.len(), 1);
            assert!(matches!(
                &hide_b_events[0].event,
                ViewportEvent::HierarchyVisibilityChanged {
                    source: HierarchySource::Prim,
                    target,
                    visibility: HierarchyVisibilityState::Hidden,
                    ..
                } if target == &root_node_id
            ));
        } else {
            assert_eq!(hide_b_events.len(), 2);
            assert_eq!(
                hide_b_events
                    .iter()
                    .filter(|event| matches!(
                        &event.event,
                        ViewportEvent::PrimVisibilityChanged {
                            target,
                            visible: false,
                        } if target == &root
                    ))
                    .count(),
                1
            );
            assert_eq!(
                hide_b_events
                    .iter()
                    .filter(|event| matches!(
                        &event.event,
                        ViewportEvent::HierarchyVisibilityChanged {
                            source: HierarchySource::Prim,
                            target,
                            visibility: HierarchyVisibilityState::Hidden,
                            ..
                        } if target == &root_node_id
                    ))
                    .count(),
                1
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(&event.event, ViewportEvent::CommandRejected { .. }))
        );
        run_tree(&mut app);
        assert!(drain(&mut app).is_empty());
    }
}

#[test]
fn projection_failure_is_private_before_native_mailbox_sequence_assignment() {
    use crate::app::hosts::native::NativeReply;
    use viewport_protocol::{CameraProjectionMode, ServerEvent};

    let mut app = command_test_app();
    app.world_mut()
        .resource_mut::<crate::viewport::stage::Spawned>()
        .0 = true;
    let (a, a_bus, a_id) = owner(&mut app);
    // No navigation input resource: exercise the ordinary idle gate, not
    // the already-qualified inactive-stage or retired-owner rejection.
    enqueue(
        &mut app,
        &a,
        &a_bus,
        &a_id,
        "same-projection-request",
        2,
        ViewportCommand::SetCameraProjection {
            expected: CameraProjectionMode::Perspective,
            projection: CameraProjectionMode::Orthographic,
        },
    );
    app.update();
    let failures: Vec<_> = drain(&mut app)
        .into_iter()
        .filter(|event| event.request_id.as_deref() == Some("same-projection-request"))
        .collect();
    assert_eq!(failures.len(), 1);
    let failure = failures.into_iter().next().unwrap();
    assert!(matches!(&failure.event,
        ViewportEvent::CommandRejected { reason, .. }
        if reason.contains("Finish the current viewport gesture")));
    assert!(failure.admits_delivery_to(&a_id));
    app.world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .push(failure.clone());
    retire(&a, &a_id);
    let (b, b_bus, b_id) = owner(&mut app);
    assert!(!failure.admits_delivery_to(&b_id));
    enqueue(
        &mut app,
        &b,
        &b_bus,
        &b_id,
        "same-projection-request",
        2,
        ViewportCommand::ClearSelection,
    );
    app.update();
    let mut delivery = Schedule::default();
    delivery.add_systems(crate::api::publish_authoritative_events);
    delivery.run(app.world_mut());
    let NativeReply::Polled { events, .. } =
        b.dispatch(NativeRequest::Poll { session: b_id }).unwrap()
    else {
        panic!("expected replacement's polled viewport events");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, 4);
    assert_eq!(
        events[0].request_id.as_deref(),
        Some("same-projection-request")
    );
    assert!(matches!(
        events[0].event,
        ServerEvent::Viewport(ViewportEvent::SelectionDeltaApplied { .. })
    ));
}
