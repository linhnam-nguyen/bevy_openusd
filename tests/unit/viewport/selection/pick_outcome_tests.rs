use super::*;

#[test]
fn unavailable_and_pending_candidates_cannot_be_authoritative() {
    let mut hovered = HoveredTarget::default();
    hovered.raw_hit = Some(viewport_protocol::viewport::interaction::GeometricHit {
        anchor: SceneAnchor::active_session("/World/A"),
        world_point: [1.0, 0.0, 0.0],
    });
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Unavailable));
    hovered.pick_valid = true;
    hovered.pending_gpu_point_pick = Some((1, 2.0));
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Pending));
    hovered.pending_gpu_point_pick = None;
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Hit(_)));
    hovered.raw_hit = None;
    assert!(matches!(hovered.pick_outcome(), PickOutcome::Miss));
}

#[test]
fn rectangle_waits_behind_unresolved_point_and_retains_its_view() {
    let view = PickViewStamp {
        camera: Entity::PLACEHOLDER,
        world_from_view: Mat4::IDENTITY,
        camera_local: Transform::IDENTITY,
        clip_from_view: Mat4::IDENTITY,
        pending_clip_from_view: None,
        logical_viewport: Vec2::new(800.0, 600.0),
        physical_viewport: None,
        gpu_representation: None,
        section_box_revision: None,
        section_clip_revision: None,
    };
    let stamp = InteractionStamp {
        stage_generation: 1,
        scene_revision: 2,
        hierarchy_revision: 3,
        stream_generation: 4,
        camera_revision: 5,
        selection_revision: 6,
        gesture_revision: 7,
    };
    let point = QueuedPickIntent {
        sequence: 1,
        origin: CommandOrigin::TrustedLocal,
        pointer: Vec2::new(10.0, 10.0),
        viewport_size: Vec2::new(800.0, 600.0),
        generation: 4,
        scene_revision: 2,
        view_stamp: view,
        view_epoch: 5,
        operation: SelectionOperation::Replace,
        rectangle: None,
        kind: PickGestureKind::Selection,
        stamp,
        source_revision: Some(FrameRevision {
            route: FrameRoute::Resident,
            revision: 1,
        }),
    };
    let rectangle = QueuedPickIntent {
        sequence: 2,
        operation: SelectionOperation::Add,
        rectangle: Some(RectangleSelectionIntent {
            start: [20.0, 20.0],
            end: [50.0, 50.0],
            viewport_size: [800.0, 600.0],
            operation: SelectionOperation::Add,
            visible_only: false,
        }),
        ..point.clone()
    };
    let mut queue = PointClick::default();
    queue.pending.extend([point, rectangle]);
    assert!(queue.take_front_rectangle().is_none());
    assert_eq!(queue.pending.pop_front().unwrap().sequence, 1);
    let next = queue.take_front_rectangle().unwrap();
    assert_eq!(next.sequence, 2);
    assert!(current_click_view(&next, Some(view), 5, 4, 2));
    assert!(!current_click_view(&next, Some(view), 6, 4, 2));
    assert!(queue.pending.is_empty());
}
