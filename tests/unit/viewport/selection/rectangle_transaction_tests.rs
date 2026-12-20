use super::super::rectangle_frame::tests::fixture_stamp;
use super::*;
use viewport_protocol::ViewportCommand;

pub(crate) fn proof_for_selection_revision(selection_revision: u64) -> RectangleCommandProof {
    RectangleCommandProof {
        source_revision: FrameRevision {
            route: FrameRoute::Resident,
            revision: 1,
        },
        frame: Arc::new(fixture_stamp()),
        stamp: InteractionStamp {
            stage_generation: 4,
            scene_revision: 1,
            hierarchy_revision: 3,
            stream_generation: 1,
            camera_revision: 1,
            selection_revision,
            gesture_revision: 1,
        },
        input_epoch: 1,
        viewport_size: Vec2::splat(100.0),
        visibility: None,
    }
}

#[test]
fn guarded_entry_cannot_be_consumed_by_unqualified_queue_routes() {
    let mut inbox = ViewportCommandInbox::default();
    let id = inbox.send_rectangle(
        crate::viewport::presentation::queues::CommandOrigin::TrustedLocal,
        ViewportCommand::ClearSelection,
        proof_for_selection_revision(0),
    );
    assert!(inbox.pop_qualified().is_none());
    assert!(inbox.drain_matching_qualified(|_| true).is_empty());
    inbox.retain(|_| true);
    let (work, qualification) = inbox.pop_for_execution().unwrap();
    assert_eq!(work.envelope.request_id, id);
    assert!(matches!(qualification, Ok(Some(_))));
    assert!(inbox.is_empty());
}

#[test]
fn query_drain_invalidates_a_rectangle_without_stripping_its_guard() {
    let mut inbox = ViewportCommandInbox::default();
    let id = inbox.send_rectangle(
        crate::viewport::presentation::queues::CommandOrigin::TrustedLocal,
        ViewportCommand::ClearSelection,
        proof_for_selection_revision(0),
    );
    inbox.send(ViewportCommand::RequestSnapshot);
    let drained = inbox.drain_matching_qualified(|envelope| {
        matches!(envelope.command, ViewportCommand::RequestSnapshot)
    });
    assert_eq!(drained.len(), 1);
    let (work, qualification) = inbox.pop_for_execution().unwrap();
    assert_eq!(work.envelope.request_id, id);
    assert!(qualification.is_err());
}

fn test_rectangle_intent(visible_only: bool) -> RectangleSelectionIntent {
    RectangleSelectionIntent {
        start: [10.0, 10.0],
        end: [90.0, 90.0],
        viewport_size: [100.0, 100.0],
        operation: viewport_protocol::viewport::interaction::SelectionOperation::Replace,
        visible_only,
    }
}

fn qualified_press(fence: &mut FrameFence, stamp: FrameStamp, route: FrameRoute) -> FrameRevision {
    // Complete two prior presentation boundaries before admitting a press.
    fence.finish_frame(Tick::new(10), None);
    fence.finish_frame(Tick::new(20), None);
    fence.observe(Some(stamp));
    let revision = fence
        .press_revision(Tick::new(30))
        .expect("stable test frame must admit press");
    assert!(fence.matches(Some(revision)));
    FrameRevision { route, revision }
}

#[test]
fn visible_only_unavailable_rejects_with_truthful_reason_without_mutating_selection() {
    use bevy::ecs::system::SystemState;

    let mut world = World::new();
    let camera = world
        .spawn((Camera::default(), GlobalTransform::IDENTITY))
        .id();
    let existing = SceneAnchor::active_session("/Existing");
    let mut selection = SelectedTargets::default();
    selection.0.targets.push(existing.clone());
    let index = SceneAnchorIndex::default();

    let mut work = RectangleWork::default();
    let proof = qualified_press(&mut work.resident, fixture_stamp(), FrameRoute::Resident);
    assert!(work.matches(proof));

    let mut state = SystemState::<(RectangleSources, VisibilitySources)>::new(&mut world);
    let (sources, visibility) = state.get(&world).expect("sources initialized");
    let result = work.execute(
        1,
        Some(proof),
        test_rectangle_intent(true),
        (camera, &Camera::default(), &GlobalTransform::IDENTITY),
        &sources,
        &visibility,
        &index,
        &selection,
        None,
        None,
    );
    match result {
        Execution::Complete(Err(reason)) => {
            assert_eq!(reason, UNAVAILABLE_REASON);
            assert!(!reason.contains("local GPU qualification"));
        }
        _ => panic!("expected explicit unavailable rejection"),
    }
    assert!(work.prepared.is_none());
    assert_eq!(selection.0.targets, vec![existing]);
}

#[test]
fn visible_only_still_requires_resident_proof_before_capability_check() {
    use bevy::ecs::system::SystemState;

    let mut world = World::new();
    let camera = world
        .spawn((Camera::default(), GlobalTransform::IDENTITY))
        .id();
    let selection = SelectedTargets::default();
    let index = SceneAnchorIndex::default();

    let mut work = RectangleWork::default();
    // Synthetic fixture exercises the early canonical route-tag gate before
    // snapshot inspection, not full canonical geometry qualification.
    let proof = qualified_press(&mut work.canonical, fixture_stamp(), FrameRoute::Canonical);
    assert!(work.matches(proof));

    let mut state = SystemState::<(RectangleSources, VisibilitySources)>::new(&mut world);
    let (sources, visibility) = state.get(&world).expect("sources initialized");
    let result = work.execute(
        2,
        Some(proof),
        test_rectangle_intent(true),
        (camera, &Camera::default(), &GlobalTransform::IDENTITY),
        &sources,
        &visibility,
        &index,
        &selection,
        None,
        None,
    );
    assert!(matches!(
        result,
        Execution::Complete(Err(reason))
            if reason == "Visible-only rectangle requires a resident presentation proof"
    ));
    assert!(work.prepared.is_none());
}

#[test]
fn visible_only_without_completed_frame_boundary_rejects_presentation_change() {
    use bevy::ecs::system::SystemState;

    let mut world = World::new();
    let camera = world
        .spawn((Camera::default(), GlobalTransform::IDENTITY))
        .id();
    let existing = SceneAnchor::active_session("/Existing");
    let mut selection = SelectedTargets::default();
    selection.0.targets.push(existing.clone());
    let index = SceneAnchorIndex::default();

    let mut work = RectangleWork::default();
    work.resident.observe(Some(fixture_stamp()));
    let revision = work.resident.press_revision(Tick::new(30));
    assert!(
        revision.is_none(),
        "fence without completed frame boundaries must not admit press"
    );

    let mut state = SystemState::<(RectangleSources, VisibilitySources)>::new(&mut world);
    let (sources, visibility) = state.get(&world).expect("sources initialized");
    let result = work.execute(
        3,
        revision.map(|revision| FrameRevision {
            route: FrameRoute::Resident,
            revision,
        }),
        test_rectangle_intent(true),
        (camera, &Camera::default(), &GlobalTransform::IDENTITY),
        &sources,
        &visibility,
        &index,
        &selection,
        None,
        None,
    );
    assert!(matches!(
        result,
        Execution::Complete(Err(reason))
            if reason == "Presentation geometry changed during rectangle gesture"
    ));
    assert!(work.prepared.is_none());
    assert_eq!(selection.0.targets, vec![existing]);
}
