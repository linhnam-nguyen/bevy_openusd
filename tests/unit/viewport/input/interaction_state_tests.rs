use super::*;
use viewport_protocol::{SceneAnchor, SelectionReadModel, ViewportCommand};

trait InteractionStateTestExt {
    fn refresh(
        &mut self,
        stamp: InteractionStamp,
        raw_hit: Option<&GeometricHit>,
        resolved_hover: Option<&viewport_protocol::SceneAnchor>,
        actions: ActionContext<'_>,
    ) -> Option<InteractionReadModel>;
}

impl InteractionStateTestExt for InteractionState {
    fn refresh(
        &mut self,
        stamp: InteractionStamp,
        raw_hit: Option<&GeometricHit>,
        resolved_hover: Option<&viewport_protocol::SceneAnchor>,
        actions: ActionContext<'_>,
    ) -> Option<InteractionReadModel> {
        self.refresh_with_reposition(stamp, raw_hit, resolved_hover, None, None, None, actions)
    }
}

fn stamp() -> InteractionStamp {
    InteractionStamp {
        stage_generation: 1,
        scene_revision: 2,
        hierarchy_revision: 3,
        stream_generation: 4,
        camera_revision: 5,
        selection_revision: 6,
        gesture_revision: 7,
    }
}

fn actions(selection: &SelectionReadModel) -> ActionContext<'_> {
    ActionContext {
        ready: true,
        controller: true,
        camera_free: true,
        selection,
        section_enabled: true,
        section_visible: true,
        crop: Default::default(),
        crop_selection_ready: false,
        tool_active: false,
        tool_dragging: false,
        target: None,
        contextual: false,
        surface_ready: false,
        alignment_active: false,
        reposition_active: false,
        eligibility: super::super::actions::ScopeEligibility {
            context_target: true,
            context_visibility: true,
            ..Default::default()
        },
    }
}

fn anchor() -> SceneAnchor {
    SceneAnchor::active_session("/World/A")
}

#[test]
fn native_inspection_action_requires_current_owner_stamp_and_single_use_token() {
    use super::super::inspection::InspectionInvocation;
    use crate::viewport::navigation::section_box::clipping::InspectionTransparency;
    use viewport_protocol::RenderMode;

    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    let foreign = SessionId::new("foreign");
    state.subscribe(Some(owner.clone()));
    let mut selection = SelectionReadModel::default();
    selection.targets.push(anchor());
    let mut inspection = InspectionTransparency::default();
    let model = state
        .refresh(stamp(), None, None, actions(&selection))
        .unwrap();
    let request = |session, expected, opacity| InspectionInvocation {
        session,
        token: model.token,
        stamp: expected,
        opacity,
    };
    assert!(
        state
            .invoke_inspection(
                request(&foreign, stamp(), Some(0.35)),
                stamp(),
                actions(&selection),
                RenderMode::Shaded,
                &mut inspection,
            )
            .is_err()
    );
    assert!(
        state
            .invoke_inspection(
                request(
                    &owner,
                    InteractionStamp {
                        selection_revision: 99,
                        ..stamp()
                    },
                    Some(0.35)
                ),
                stamp(),
                actions(&selection),
                RenderMode::Shaded,
                &mut inspection,
            )
            .is_err()
    );
    assert!(
        state
            .invoke_inspection(
                request(&owner, stamp(), Some(f32::NAN)),
                stamp(),
                actions(&selection),
                RenderMode::Shaded,
                &mut inspection,
            )
            .is_err()
    );
    assert_eq!(inspection.opacity(1, RenderMode::Shaded), None);
    state
        .invoke_inspection(
            request(&owner, stamp(), Some(0.35)),
            stamp(),
            actions(&selection),
            RenderMode::Shaded,
            &mut inspection,
        )
        .unwrap();
    assert_eq!(inspection.opacity(1, RenderMode::Shaded), Some(0.35));
    assert!(
        state
            .invoke_inspection(
                request(&owner, stamp(), None),
                stamp(),
                actions(&selection),
                RenderMode::Shaded,
                &mut inspection,
            )
            .is_err()
    );
    let model = state
        .refresh(stamp(), None, None, actions(&selection))
        .unwrap();
    state
        .invoke_inspection(
            InspectionInvocation {
                session: &owner,
                token: model.token,
                stamp: stamp(),
                opacity: None,
            },
            stamp(),
            actions(&selection),
            RenderMode::Shaded,
            &mut inspection,
        )
        .unwrap();
    assert_eq!(inspection.opacity(1, RenderMode::Shaded), None);
}

#[test]
fn context_preserves_hit_and_requires_current_single_use_token() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    let other = SessionId::new("other");
    let selection = SelectionReadModel::default();
    assert!(state.subscribe(Some(owner.clone())));
    let hit = GeometricHit {
        anchor: anchor(),
        world_point: [1.0, 2.0, 3.0],
    };
    state.accept_context(
        Vec2::new(4.0, 5.0),
        Vec2::splat(100.0),
        Some(hit.clone()),
        Some(hit.anchor.clone()),
        stamp(),
    );
    let model = state
        .refresh(stamp(), Some(&hit), Some(&hit.anchor), actions(&selection))
        .unwrap();
    let context = model.context.as_ref().unwrap();
    assert_eq!(context.raw_hit.as_ref(), Some(&hit));
    assert_eq!(context.resolved_target.as_ref(), Some(&hit.anchor));
    assert!(selection.targets.is_empty());
    let request = InteractionRequest::Invoke {
        action_id: InteractionActionId::SelectContext.stable_id().into(),
        token: model.token,
        stamp: stamp(),
        context_id: Some(context.id),
        tool_token: None,
    };
    assert!(
        state
            .invoke(Some(&other), &request, stamp(), actions(&selection))
            .is_err()
    );
    let stale = InteractionStamp {
        camera_revision: 99,
        ..stamp()
    };
    assert!(
        state
            .invoke(Some(&owner), &request, stale, actions(&selection))
            .is_err()
    );
    assert!(
        matches!(state.invoke(Some(&owner), &request, stamp(), actions(&selection)),
        Ok(ActionResolution::Command(ViewportCommand::SelectTarget { target: Some(target) })) if target == hit.anchor)
    );
    assert!(
        state
            .invoke(Some(&owner), &request, stamp(), actions(&selection))
            .is_err()
    );
}

#[test]
fn section_cancel_rolls_back_pose_and_retires_held_button() {
    let mut state = InteractionState::default();
    let mut section = SectionBoxState::default();
    section.enabled = true;
    section.visible = true;
    let original = section.transform;
    let mut input = ViewportNavigationInput::default();
    assert!(state.begin_section(
        true,
        &input,
        &CommandOrigin::TrustedLocal,
        crate::viewport::navigation::interaction::ToolScope::default(),
        &section
    ));
    assert!(!state.begin_section(
        true,
        &input,
        &CommandOrigin::TrustedLocal,
        crate::viewport::navigation::interaction::ToolScope::default(),
        &section
    ));
    section.transform.translation = Vec3::X;
    input.record_button_state(PointerButtons {
        primary: true,
        ..Default::default()
    });
    state.end_tool(true, &mut section, &input);
    assert_eq!(section.transform, original);
    assert!(state.blocked());
    assert!(state.take_gizmo_reset());
    input.record_button_state(PointerButtons::default());
    state.reconcile_tool(
        &input,
        &mut section,
        false,
        crate::viewport::navigation::interaction::ToolScope::default(),
    );
    assert!(!state.owns_pointer());
    assert!(state.begin_section(
        true,
        &input,
        &CommandOrigin::TrustedLocal,
        crate::viewport::navigation::interaction::ToolScope::default(),
        &section
    ));
    section.transform.translation = Vec3::Y;
    state.end_tool(false, &mut section, &input);
    assert_eq!(section.transform.translation, Vec3::Y);
}

#[test]
fn right_drag_returning_to_origin_remains_a_drag() {
    let mut input = ViewportNavigationInput::default();
    input.pointer_position = Some(Vec2::ZERO);
    input.record_button_state(PointerButtons {
        secondary: true,
        ..Default::default()
    });
    input.observe_gesture_position(Some(Vec2::splat(20.0)));
    input.record_button_state(PointerButtons::default());
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert!(
        edges[1].kind == crate::viewport::navigation::input::navigation::PickGestureKind::Context
            && edges[1].dragged
    );
}

#[test]
fn unoffered_action_is_not_admitted_when_live_context_changes() {
    let mut authority = InteractionState::default();
    let owner = SessionId::new("controller");
    authority.subscribe(Some(owner.clone()));
    let selection = SelectionReadModel::default();
    let model = authority
        .refresh(stamp(), None, None, actions(&selection))
        .unwrap();
    let selection = SelectionReadModel::from_legacy_target(Some(anchor()));
    let request = InteractionRequest::Invoke {
        action_id: InteractionActionId::ClearSelection.stable_id().into(),
        token: model.token,
        stamp: stamp(),
        context_id: None,
        tool_token: None,
    };
    assert!(
        authority
            .invoke(Some(&owner), &request, stamp(), actions(&selection))
            .is_err()
    );
}

#[test]
fn direct_selection_cannot_bypass_tool() {
    use crate::viewport::navigation::interaction::{CommandAdmission, command_admission};
    assert_eq!(
        command_admission(&ViewportCommand::ClearSelection, true),
        CommandAdmission::Reject
    );
    assert_eq!(
        command_admission(&ViewportCommand::RequestBimProperties, true),
        CommandAdmission::Allow
    );
    assert_eq!(
        command_admission(&ViewportCommand::ReloadSession, true),
        CommandAdmission::CancelTool
    );
    assert_eq!(
        command_admission(&ViewportCommand::ClearSelection, false),
        CommandAdmission::Allow
    );
}

#[test]
fn crop_selection_readiness_updates_offered_actions_and_live_admission() {
    let mut state = InteractionState::default();
    assert!(state.subscribe(None));
    let selection = SelectionReadModel {
        targets: vec![anchor()],
        primary: Some(anchor()),
    };
    let unavailable = actions(&selection);
    let first = state.refresh(stamp(), None, None, unavailable).unwrap();
    let id = InteractionActionId::CropSelection.stable_id();
    assert!(!first.available_actions.iter().any(|a| a == id));
    let ready = ActionContext {
        crop_selection_ready: true,
        ..unavailable
    };
    let second = state.refresh(stamp(), None, None, ready).unwrap();
    assert!(second.available_actions.iter().any(|a| a == id));
    assert_ne!(first.token, second.token);
    let request = InteractionRequest::Invoke {
        action_id: id.into(),
        token: second.token,
        stamp: stamp(),
        context_id: None,
        tool_token: None,
    };
    assert!(state.invoke(None, &request, stamp(), unavailable).is_err());
}

#[test]
fn automatic_lease_finishes_only_after_captured_release() {
    use crate::viewport::navigation::selection::hover::pick_view_stamp;
    use bevy::camera::RenderTargetInfo;
    let mut authority = InteractionState::default();
    let mut section = SectionBoxState::default();
    section.enabled = true;
    section.visible = true;
    let input = ViewportNavigationInput::default();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    assert!(authority.begin_section(false, &input, &CommandOrigin::TrustedLocal, scope, &section));
    authority.capture_release(&mut section);
    assert!(authority.active()); // a bare button-up is not an acknowledgement
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let camera_view = pick_view_stamp(
        Entity::PLACEHOLDER,
        &camera,
        &GlobalTransform::IDENTITY,
        &Transform::IDENTITY,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    authority.start_drag(AdmittedDrag {
        gesture_revision: 1,
        press_view_revision: 1,
        camera_view,
        target: Entity::PLACEHOLDER,
        viewport_size: Vec2::new(800.0, 600.0),
        stream_generation: 0,
        scale_factor: 1.0,
        last_position: Vec2::ZERO,
    });
    assert!(authority.dragging());
    // Host captures the final resulting pose before the acknowledgement.
    section.transform.translation = Vec3::new(4.0, 5.0, 6.0);
    authority.capture_release(&mut section);
    assert!(!authority.active());
    assert_eq!(section.transform.translation, Vec3::new(4.0, 5.0, 6.0));
}

#[test]
fn independent_environment_changes_are_allowed_while_tool_is_owned() {
    use crate::viewport::navigation::interaction::{CommandAdmission, command_admission};
    assert_eq!(
        command_admission(&ViewportCommand::SetLightIntensity { scale: 0.5 }, true),
        CommandAdmission::Allow
    );
    assert_eq!(
        command_admission(
            &ViewportCommand::SetSelectionPresentationSettings {
                settings: Default::default()
            },
            true
        ),
        CommandAdmission::Reject
    );
    let selection = SelectionReadModel::default();
    let active = ActionContext {
        tool_active: true,
        tool_dragging: true,
        contextual: true,
        ..actions(&selection)
    };
    assert!(active.resolve(InteractionActionId::CancelTool).is_some());
    assert!(active.resolve(InteractionActionId::FinishTool).is_none());
}

// The renderer's geometric sample is qualified before this boundary. Use the
// same automatic lease acquisition and edge matching as prepare_interaction,
// with deterministic pose samples in place of a GPU/Glacial render schedule.
fn qualified_drag(input: &ViewportNavigationInput) -> AdmittedDrag {
    use crate::viewport::navigation::selection::hover::pick_view_stamp;
    use bevy::camera::RenderTargetInfo;
    let press = input
        .fresh_section_presses()
        .next()
        .expect("fresh ordinary press");
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::new(800, 600),
        scale_factor: 1.0,
    });
    let camera_view = pick_view_stamp(
        Entity::PLACEHOLDER,
        &camera,
        &GlobalTransform::IDENTITY,
        &Transform::IDENTITY,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    AdmittedDrag {
        gesture_revision: press.gesture_revision,
        press_view_revision: 1,
        camera_view,
        target: Entity::PLACEHOLDER,
        viewport_size: press.viewport_size,
        stream_generation: press.generation,
        scale_factor: 1.0,
        last_position: press.position.unwrap(),
    }
}

fn visible_section() -> SectionBoxState {
    let mut section = SectionBoxState::default();
    section.enabled = true;
    section.visible = true;
    section
}

fn primary_button() -> PointerButtons {
    PointerButtons {
        primary: true,
        ..Default::default()
    }
}

#[test]
fn automatic_acquisition_preserves_identity_through_multiframe_drag_and_release() {
    use crate::viewport::navigation::input::navigation::GesturePhase;
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    let drag = qualified_drag(&input);
    let original_id = drag.gesture_revision;
    let epoch = input.primary_epoch();
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
    // Invocation tokens from before the transfer are stale, but the admitted
    // press identity and the input epoch bound to the lease are still valid.
    let authority_revision = input.gesture_revision();
    assert_ne!(authority_revision, original_id);
    assert_eq!(input.primary_epoch(), epoch);
    assert!(input.take_primary_edges().0.is_empty());
    assert!(authority.drag_for_gesture(authority_revision).is_none());
    for (position, translation) in [
        (Vec2::new(30.0, 40.0), Vec3::X),
        (Vec2::new(50.0, 60.0), Vec3::Y),
    ] {
        input.pointer_position = Some(position);
        input.observe_gesture_position(Some(position));
        authority.reconcile_tool(&input, &mut section, false, scope);
        input.set_tool_ownership(authority.owns_pointer());
        assert!(authority.active());
        assert!(input.tool_drag_admitted(original_id));
        assert_eq!(input.gesture_revision(), authority_revision);
        assert!(input.take_primary_edges().0.is_empty());
        let mut sample = authority.drag_for_gesture(original_id).unwrap();
        sample.last_position = position;
        section.transform.translation = translation;
        authority.start_drag(sample);
    }
    let end = Vec2::new(70.0, 80.0);
    input.pointer_position = Some(end);
    input.record_button_state(PointerButtons::default());
    authority.reconcile_tool(&input, &mut section, false, scope);
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].phase, GesturePhase::Release);
    assert_eq!(edges[0].position, Some(end));
    let admitted = authority
        .drag_for_gesture(edges[0].gesture_revision)
        .expect("later release matches original press");
    assert_eq!(admitted.gesture_revision, original_id);
    // The final sample is captured before acknowledging release, exactly as
    // in the renderer path. Neither completion nor subsequent reconciliation
    // may restore the baseline.
    let final_pose = Transform::from_translation(Vec3::new(4.0, 5.0, 6.0));
    section.transform = final_pose;
    authority.capture_release(&mut section);
    input.set_tool_ownership(authority.owns_pointer());
    authority.reconcile_tool(&input, &mut section, false, scope);
    assert!(!authority.active());
    assert!(!authority.owns_pointer());
    assert!(input.pick_admitted());
    assert_eq!(section.transform, final_pose);
}

#[test]
fn automatic_acquisition_preserves_identity_for_chord_cancellation() {
    use crate::viewport::navigation::input::navigation::GesturePhase;
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let original = section.transform;
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    let drag = qualified_drag(&input);
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
    section.transform.translation = Vec3::X;
    input.record_button_state(PointerButtons {
        primary: true,
        secondary: true,
        ..Default::default()
    });
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].phase, GesturePhase::Cancel);
    assert!(
        authority
            .drag_for_gesture(edges[0].gesture_revision)
            .is_some()
    );
    authority.end_tool_at(true, &mut section, &input, edges[0]);
    assert_eq!(section.transform, original);
    assert!(authority.blocked());
    input.record_button_state(primary_button());
    assert!(!input.tool_drag_admitted(drag.gesture_revision));
    input.record_button_state(PointerButtons::default());
    assert!(input.take_primary_edges().0.is_empty());
    authority.reconcile_tool(&input, &mut section, false, scope);
    input.set_tool_ownership(authority.owns_pointer());
    assert!(!authority.owns_pointer());
    assert!(input.pick_admitted());
}

#[test]
fn automatic_acquisition_can_complete_an_already_queued_same_batch_release() {
    use crate::viewport::navigation::input::navigation::GesturePhase;
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    let end = Vec2::new(70.0, 80.0);
    input.pointer_position = Some(end);
    input.record_button_state(PointerButtons::default());
    let drag = qualified_drag(&input);
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
    let release = input.pop_ordered_edge().unwrap();
    assert_ne!(input.gesture_revision(), release.gesture_revision);
    assert_eq!(release.phase, GesturePhase::Release);
    assert_eq!(release.position, Some(end));
    assert!(
        authority
            .drag_for_gesture(release.gesture_revision)
            .is_some()
    );
    assert!(!input.tool_drag_admitted(drag.gesture_revision));
    assert!(input.take_primary_edges().0.is_empty());
    section.transform.translation = Vec3::Z;
    authority.capture_release(&mut section);
    input.set_tool_ownership(authority.owns_pointer());
    assert!(!authority.active());
    assert_eq!(section.transform.translation, Vec3::Z);
    assert!(input.pick_admitted());
}

#[test]
fn automatic_release_preserves_independent_held_or_completed_gesture() {
    use crate::viewport::navigation::input::navigation::{GesturePhase, PickGestureKind};
    for (next_buttons, kind) in [
        (primary_button(), PickGestureKind::Selection),
        (
            PointerButtons {
                secondary: true,
                ..Default::default()
            },
            PickGestureKind::Context,
        ),
    ] {
        for complete in [false, true] {
            let mut authority = InteractionState::default();
            let mut input = ViewportNavigationInput::default();
            let mut section = visible_section();
            let scope = crate::viewport::navigation::interaction::ToolScope::default();
            input.pointer_position = Some(Vec2::new(10.0, 20.0));
            input.record_button_state(primary_button());
            let drag = qualified_drag(&input);
            let epoch = input.primary_epoch();
            input.record_button_state(PointerButtons::default());
            input.pointer_position = Some(Vec2::new(70.0, 80.0));
            input.record_button_state(next_buttons);
            let next_id = input.held_gesture_id().unwrap();
            if complete {
                input.record_button_state(PointerButtons::default());
            }
            assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
            let release = input.pop_ordered_edge().unwrap();
            assert_eq!(release.phase, GesturePhase::Release);
            assert_eq!(release.gesture_revision, drag.gesture_revision);
            assert_eq!(release.buttons, PointerButtons::default());
            authority.capture_release(&mut section);
            input.set_tool_ownership(authority.owns_pointer());
            assert!(input.pick_admitted());
            assert!(!authority.blocked());
            assert_eq!(input.primary_epoch(), epoch);
            if !complete {
                assert_eq!(input.held_gesture_id(), Some(next_id));
                input.record_button_state(PointerButtons::default());
            }
            let (edges, overflow) = input.take_primary_edges();
            assert!(!overflow);
            assert_eq!(edges.len(), 2);
            assert_eq!(edges[0].phase, GesturePhase::Press);
            assert_eq!(edges[1].phase, GesturePhase::Release);
            assert!(
                edges
                    .iter()
                    .all(|edge| edge.gesture_revision == next_id && edge.kind == kind)
            );
        }
    }
}

#[test]
fn ordered_escape_rolls_back_old_lease_but_preserves_new_held_press() {
    use crate::viewport::navigation::input::navigation::GesturePhase;
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let original = section.transform;
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    let drag = qualified_drag(&input);
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
    section.transform.translation = Vec3::X;
    input.cancel_gesture();
    input.record_button_state(PointerButtons::default());
    input.pointer_position = Some(Vec2::new(70.0, 80.0));
    input.record_button_state(primary_button());
    let next_id = input.held_gesture_id().unwrap();
    let escape = input.pop_ordered_edge().unwrap();
    assert_eq!(escape.phase, GesturePhase::Escape);
    assert_eq!(escape.gesture_revision, drag.gesture_revision);
    authority.end_tool_at(true, &mut section, &input, escape);
    input.set_tool_ownership(authority.owns_pointer());
    assert_eq!(section.transform, original);
    assert!(!authority.blocked());
    assert!(input.pick_admitted());
    assert_eq!(input.held_gesture_id(), Some(next_id));
    assert_eq!(input.pop_ordered_edge().unwrap().gesture_revision, next_id);
    // Renderer qualification separately rejects a suffix captured before
    // a clipping revision change; this unit test isolates lease ownership.
}

#[test]
fn idle_explicit_tool_escape_hands_off_fresh_click_without_epoch_change() {
    use crate::viewport::navigation::input::navigation::GesturePhase;
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    let epoch = input.primary_epoch();
    let revision = section.revision;
    assert!(authority.begin_section(true, &input, &CommandOrigin::TrustedLocal, scope, &section));
    input.set_tool_ownership(true);
    input.cancel_gesture();
    input.record_button_state(primary_button());
    input.record_button_state(PointerButtons::default());
    let escape = input.pop_ordered_edge().unwrap();
    assert_eq!(escape.phase, GesturePhase::Escape);
    authority.end_tool_at(true, &mut section, &input, escape);
    input.set_tool_ownership(authority.owns_pointer());
    assert!(input.pick_admitted());
    assert_eq!(input.primary_epoch(), epoch);
    assert_eq!(section.revision, revision);
    let (edges, overflow) = input.take_primary_edges();
    assert!(!overflow);
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[0].phase, GesturePhase::Press);
    assert_eq!(edges[1].phase, GesturePhase::Release);
}

#[test]
fn synchronous_release_allows_fresh_automatic_acquisition() {
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    input.record_button_state(PointerButtons::default());
    let first = qualified_drag(&input);
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, first));
    let _release = input.pop_ordered_edge().unwrap();
    authority.capture_release(&mut section);
    input.set_tool_ownership(authority.owns_pointer());
    input.record_button_state(primary_button());
    let second = qualified_drag(&input);
    assert_ne!(first.gesture_revision, second.gesture_revision);
    assert!(!authority.take_gizmo_reset());
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, second));
}

#[test]
fn retired_subscription_invalidates_authority_and_rolls_back_tool() {
    let mut state = InteractionState::default();
    let input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let original = section.transform;
    let session = SessionId::new("retired-controller");
    let origin = CommandOrigin::Controller(session.clone());
    state.subscribe(Some(session));
    assert!(state.begin_section(
        true,
        &input,
        &origin,
        crate::viewport::navigation::interaction::ToolScope::default(),
        &section
    ));
    section.transform.translation = Vec3::X;
    state.retire_subscription();
    assert!(!state.has_subscriber());
    assert!(state.active());
    state.retire_tool_from(&CommandOrigin::TrustedLocal, &mut section, &input);
    assert!(state.active());
    state.retire_tool_from(&origin, &mut section, &input);
    assert_eq!(section.transform, original);
    assert!(!state.active());
    assert!(state.take_gizmo_reset());
}

#[test]
fn automatic_tool_completion_preserves_independent_navigation_across_batches() {
    use crate::viewport::navigation::input::NavigationMotion;
    use crate::viewport::navigation::input::navigation::GesturePhase;
    for cancel in [false, true] {
        for orbit in [false, true] {
            for packed in [false, true] {
                let mut authority = InteractionState::default();
                let mut input = ViewportNavigationInput::default();
                let mut section = visible_section();
                let scope = crate::viewport::navigation::interaction::ToolScope::default();
                input.enable_ordered_camera();
                input.pointer_position = Some(Vec2::new(10.0, 20.0));
                input.record_button_state(primary_button());
                let drag = qualified_drag(&input);
                assert!(authority.begin_automatic_drag(&mut input, scope, &section, drag));
                let original = section.transform;
                section.transform.translation = Vec3::X;
                input.record_ordered_position(Some(Vec2::new(15.0, 25.0)));
                input.pointer_position = Some(Vec2::new(15.0, 25.0));
                if cancel {
                    input.cancel_gesture();
                }
                input.record_button_state(PointerButtons::default());
                let finish = |authority: &mut InteractionState,
                              input: &mut ViewportNavigationInput,
                              section: &mut SectionBoxState| {
                    let terminal = input.pop_ordered_edge().unwrap();
                    if cancel {
                        assert_eq!(terminal.phase, GesturePhase::Escape);
                        authority.end_tool_at(true, section, input, terminal);
                        assert_eq!(section.transform, original);
                        assert!(authority.take_gizmo_reset());
                    } else {
                        assert_eq!(terminal.phase, GesturePhase::Release);
                        authority.capture_release(section);
                        assert!(!authority.take_gizmo_reset());
                    }
                    input.set_tool_ownership(authority.owns_pointer());
                };
                if !packed {
                    finish(&mut authority, &mut input, &mut section);
                }
                input.pointer_position = Some(Vec2::new(100.0, 100.0));
                if orbit {
                    input.record_button_state(primary_button());
                    input.record_button_state(PointerButtons {
                        primary: true,
                        secondary: true,
                        auxiliary: false,
                    });
                } else {
                    input.record_button_state(PointerButtons {
                        auxiliary: true,
                        ..Default::default()
                    });
                }
                input.record_ordered_position(Some(Vec2::new(107.0, 104.0)));
                input.pointer_position = Some(Vec2::new(107.0, 104.0));
                input.record_button_state(PointerButtons::default());
                if packed {
                    finish(&mut authority, &mut input, &mut section);
                }
                input.prune_unowned_prefix();
                if orbit {
                    assert!(input.classify_normal_head());
                    assert_eq!(input.take_selection_edges().0.len(), 2);
                }
                assert!(input.take_selection_edges().0.is_empty());
                assert!(input.authorize_navigation_head(true));
                let sample = input.take_camera_sample();
                assert_eq!(
                    sample.motion,
                    if orbit {
                        NavigationMotion::Orbit
                    } else {
                        NavigationMotion::Pan
                    }
                );
                assert_eq!(sample.delta, Vec2::new(7.0, 4.0));
                assert_ne!(sample.gesture_id, drag.gesture_revision);
                assert!(!input.authorize_navigation_head(true));
                assert!(input.take_primary_edges().0.is_empty());
            }
        }
    }
}

#[test]
fn cancelled_tool_requires_cleanup_before_reacquisition() {
    let mut authority = InteractionState::default();
    let mut input = ViewportNavigationInput::default();
    let mut section = visible_section();
    let scope = crate::viewport::navigation::interaction::ToolScope::default();
    input.pointer_position = Some(Vec2::new(10.0, 20.0));
    input.record_button_state(primary_button());
    let first = qualified_drag(&input);
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, first));
    let original = section.transform;
    section.transform.translation = Vec3::Y;
    input.cancel_gesture();
    input.record_button_state(PointerButtons::default());
    input.record_button_state(primary_button());
    let escape = input.pop_ordered_edge().unwrap();
    authority.end_tool_at(true, &mut section, &input, escape);
    input.set_tool_ownership(authority.owns_pointer());
    assert_eq!(section.transform, original);
    let second = qualified_drag(&input);
    assert_ne!(first.gesture_revision, second.gesture_revision);
    assert!(!authority.begin_automatic_drag(&mut input, scope, &section, second));
    assert!(authority.take_gizmo_reset());
    assert!(authority.begin_automatic_drag(&mut input, scope, &section, second));
}

#[test]
fn context_scope_preserves_confirmed_selection() {
    use super::super::actions::{VisibilityAction, scoped_targets};
    let a = anchor();
    let b = SceneAnchor::active_session("/World/Other");
    let c = SceneAnchor::active_session("/World/Unselected");
    let selection = SelectionReadModel {
        targets: vec![a.clone(), b.clone()],
        primary: Some(a.clone()),
    };
    assert_eq!(
        scoped_targets(&selection, Some(&a), true),
        vec![a.clone(), b.clone()]
    );
    assert_eq!(scoped_targets(&selection, Some(&c), true), vec![c.clone()]);
    assert!(scoped_targets(&selection, None, true).is_empty());
    let ctx = ActionContext {
        contextual: true,
        target: Some(&c),
        ..actions(&selection)
    };
    assert!(matches!(
        ctx.resolve(InteractionActionId::HideContext),
        Some(ActionResolution::Visibility {
            mode: VisibilityAction::Hide,
            targets
        }) if targets == vec![c]
    ));
    assert_eq!(selection.targets, vec![a, b]);
}

#[test]
fn active_box_context_is_bound_to_idle_current_lease() {
    use viewport_protocol::viewport::interaction::InteractionToolKind;
    for kind in [
        InteractionToolKind::SectionManipulation,
        InteractionToolKind::CropManipulation,
    ] {
        let mut state = InteractionState::default();
        let owner = SessionId::new("controller");
        state.subscribe(Some(owner.clone()));
        let selection = SelectionReadModel::default();
        let section = visible_section();
        let input = ViewportNavigationInput::default();
        let origin = CommandOrigin::Controller(owner.clone());
        let scope = super::super::ToolScope {
            stage: stamp().stage_generation,
            scene: stamp().scene_revision,
            selection: stamp().selection_revision,
            stream: stamp().stream_generation,
        };
        assert!(state.begin_section(true, &input, &origin, scope, &section));
        state.tool.as_mut().unwrap().identity.kind = kind;
        state.accept_context(Vec2::ONE, Vec2::splat(100.0), None, Some(anchor()), stamp());
        assert!(state.context_for(stamp()).is_none());
        assert!(!state.accept_tool_context(
            Vec2::ONE,
            Vec2::splat(100.0),
            InteractionStamp {
                scene_revision: 99,
                ..stamp()
            }
        ));
        assert!(state.accept_tool_context(Vec2::ONE, Vec2::splat(100.0), stamp()));
        let active = ActionContext {
            tool_active: true,
            ..actions(&selection)
        };
        let model = state.refresh(stamp(), None, None, active).unwrap();
        let context = model.context.unwrap();
        assert!(context.raw_hit.is_none() && context.resolved_target.is_none());
        assert!(
            context
                .available_actions
                .iter()
                .any(|id| id == InteractionActionId::CancelTool.stable_id())
        );
        assert!(
            context
                .available_actions
                .iter()
                .any(|id| id == InteractionActionId::FinishTool.stable_id())
        );
        assert!(
            !context
                .available_actions
                .iter()
                .any(|id| id == InteractionActionId::SelectContext.stable_id())
        );
        let token = model.active_tool.unwrap().token;
        let request = |tool_token| InteractionRequest::Invoke {
            action_id: InteractionActionId::FinishTool.stable_id().into(),
            token: model.token,
            stamp: stamp(),
            context_id: Some(context.id),
            tool_token,
        };
        assert!(
            state
                .invoke(Some(&owner), &request(Some(token + 1)), stamp(), active)
                .is_err()
        );
        assert!(matches!(
            state.invoke(Some(&owner), &request(Some(token)), stamp(), active),
            Ok(ActionResolution::FinishTool)
        ));
        assert!(
            state
                .invoke(Some(&owner), &request(Some(token)), stamp(), active)
                .is_err()
        );
    }
}

#[test]
fn action_availability_fails_closed_for_unqualified_scopes() {
    use super::super::actions::ScopeEligibility;
    let target = anchor();
    let selection = SelectionReadModel::from_legacy_target(Some(target.clone()));
    let unavailable = ActionContext {
        section_enabled: false,
        crop_selection_ready: false,
        eligibility: ScopeEligibility {
            context_target: true,
            ..Default::default()
        },
        ..actions(&selection)
    };
    for action in [
        InteractionActionId::HideSelection,
        InteractionActionId::Isolate,
        InteractionActionId::ShowAll,
        InteractionActionId::FitView,
        InteractionActionId::EnableSection,
    ] {
        assert!(unavailable.resolve(action).is_none());
    }
    let context = ActionContext {
        contextual: true,
        target: Some(&target),
        ..unavailable
    };
    for action in [
        InteractionActionId::HideContext,
        InteractionActionId::FrameContext,
        InteractionActionId::Isolate,
        InteractionActionId::EnableSection,
    ] {
        assert!(context.resolve(action).is_none());
    }
    let qualified = ActionContext {
        eligibility: ScopeEligibility {
            context_target: true,
            context_visibility: true,
            context_bounds: true,
            visibility_roots: true,
            ..Default::default()
        },
        ..context
    };
    for action in [
        InteractionActionId::HideContext,
        InteractionActionId::FrameContext,
        InteractionActionId::Isolate,
        InteractionActionId::EnableSection,
    ] {
        assert!(qualified.resolve(action).is_some());
    }
}

#[test]
fn failed_surface_pick_keeps_lease_and_retires_stale_context() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    state.subscribe(Some(owner.clone()));
    let selection = SelectionReadModel::default();
    let mut input = ViewportNavigationInput::default();
    let origin = CommandOrigin::Controller(owner.clone());
    let scope = super::super::ToolScope {
        stage: stamp().stage_generation,
        scene: stamp().scene_revision,
        selection: stamp().selection_revision,
        stream: stamp().stream_generation,
    };
    assert!(state.begin_alignment(&input, &origin, scope));
    assert!(state.accept_alignment_context(Vec2::ONE, Vec2::splat(100.0), None, None, stamp()));
    state.report_alignment_failure(1, "No surface", None);
    assert!(state.alignment_active() && state.context_for(stamp()).is_none());
    let active = ActionContext {
        tool_active: true,
        alignment_active: true,
        ..actions(&selection)
    };
    let model = state.refresh(stamp(), None, None, active).unwrap();
    assert!(
        model
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::CancelTool.stable_id())
    );
    assert!(state.accept_alignment_context(Vec2::ONE, Vec2::splat(100.0), None, None, stamp()));
    input.record_button_state(primary_button());
    state.end_alignment(&input);
    assert!(state.blocked() && state.context_for(stamp()).is_none());
}

#[test]
fn contextual_frame_and_section_omitted_and_rejected_when_bounds_unavailable() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    state.subscribe(Some(owner.clone()));
    let target = anchor();
    let selection = SelectionReadModel::default();
    let current_stamp = stamp();
    state.accept_context(
        Vec2::new(10.0, 20.0),
        Vec2::splat(100.0),
        None,
        Some(target.clone()),
        current_stamp,
    );
    let unavailable = ActionContext {
        eligibility: super::super::actions::ScopeEligibility {
            context_target: true,
            context_visibility: true,
            context_bounds: false,
            visibility_roots: true,
            ..Default::default()
        },
        ..actions(&selection)
    };
    let model = state
        .refresh(current_stamp, None, Some(&target), unavailable)
        .unwrap();
    let context = model.context.as_ref().unwrap();
    assert!(
        !context
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::FrameContext.stable_id())
    );
    assert!(
        !context
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::EnableSection.stable_id())
    );
    for action in [
        InteractionActionId::FrameContext,
        InteractionActionId::EnableSection,
    ] {
        let request = InteractionRequest::Invoke {
            action_id: action.stable_id().into(),
            token: model.token,
            stamp: current_stamp,
            context_id: Some(context.id),
            tool_token: None,
        };
        assert!(
            state
                .invoke(Some(&owner), &request, current_stamp, unavailable)
                .is_err()
        );
    }
    assert!(selection.targets.is_empty());
}

#[test]
fn contextual_bounds_offer_rejected_when_revision_or_bounds_change_before_invoke() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    state.subscribe(Some(owner.clone()));
    let target = anchor();
    let selection = SelectionReadModel::default();
    let current_stamp = stamp();
    state.accept_context(
        Vec2::new(10.0, 20.0),
        Vec2::splat(100.0),
        None,
        Some(target.clone()),
        current_stamp,
    );
    let qualified = ActionContext {
        section_enabled: false,
        eligibility: super::super::actions::ScopeEligibility {
            context_target: true,
            context_visibility: true,
            context_bounds: true,
            visibility_roots: true,
            ..Default::default()
        },
        ..actions(&selection)
    };
    let model = state
        .refresh(current_stamp, None, Some(&target), qualified)
        .unwrap();
    let context = model.context.as_ref().unwrap();
    assert!(
        context
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::FrameContext.stable_id())
    );
    assert!(
        context
            .available_actions
            .iter()
            .any(|id| id == InteractionActionId::EnableSection.stable_id())
    );

    let unavailable = ActionContext {
        eligibility: super::super::actions::ScopeEligibility {
            context_bounds: false,
            ..qualified.eligibility
        },
        ..qualified
    };
    for action in [
        InteractionActionId::FrameContext,
        InteractionActionId::EnableSection,
    ] {
        let request = InteractionRequest::Invoke {
            action_id: action.stable_id().into(),
            token: model.token,
            stamp: current_stamp,
            context_id: Some(context.id),
            tool_token: None,
        };
        // Revalidated bounds disappearing before invoke must fail closed.
        assert!(
            state
                .invoke(Some(&owner), &request, current_stamp, unavailable)
                .is_err()
        );
        // Any scene, hierarchy, or binding-adjacent stamp revision change must reject.
        for stale in [
            InteractionStamp {
                scene_revision: current_stamp.scene_revision + 1,
                ..current_stamp
            },
            InteractionStamp {
                hierarchy_revision: current_stamp.hierarchy_revision + 1,
                ..current_stamp
            },
            InteractionStamp {
                camera_revision: current_stamp.camera_revision + 1,
                ..current_stamp
            },
            InteractionStamp {
                stage_generation: current_stamp.stage_generation + 1,
                ..current_stamp
            },
        ] {
            assert!(
                state
                    .invoke(Some(&owner), &request, stale, qualified)
                    .is_err()
            );
        }
    }
    assert!(selection.targets.is_empty());
}

#[test]
fn contextual_frame_and_section_for_unselected_neighbor_preserve_selection() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    state.subscribe(Some(owner.clone()));
    let a = SceneAnchor::active_session("/World/A");
    let b = SceneAnchor::active_session("/World/B");
    let c = SceneAnchor::active_session("/World/C");
    let selection = SelectionReadModel {
        targets: vec![b.clone(), c.clone()],
        primary: Some(b.clone()),
    };
    let current_stamp = stamp();
    let qualified = ActionContext {
        section_enabled: false,
        eligibility: super::super::actions::ScopeEligibility {
            context_target: true,
            context_visibility: true,
            context_bounds: true,
            visibility_roots: true,
            ..Default::default()
        },
        ..actions(&selection)
    };
    for (action, expect_section) in [
        (InteractionActionId::FrameContext, false),
        (InteractionActionId::EnableSection, true),
    ] {
        state.accept_context(
            Vec2::new(10.0, 20.0),
            Vec2::splat(100.0),
            None,
            Some(a.clone()),
            current_stamp,
        );
        let model = state
            .refresh(current_stamp, None, Some(&a), qualified)
            .unwrap();
        let context = model.context.as_ref().unwrap();
        let request = InteractionRequest::Invoke {
            action_id: action.stable_id().into(),
            token: model.token,
            stamp: current_stamp,
            context_id: Some(context.id),
            tool_token: None,
        };
        let resolution = state
            .invoke(Some(&owner), &request, current_stamp, qualified)
            .unwrap();
        if expect_section {
            assert!(matches!(
                resolution,
                ActionResolution::SectionScope(targets) if targets == vec![a.clone()]
            ));
        } else {
            assert!(matches!(
                resolution,
                ActionResolution::Frame { targets: Some(targets) } if targets == vec![a.clone()]
            ));
        }
        assert_eq!(selection.targets, vec![b.clone(), c.clone()]);
        assert_eq!(selection.primary.as_ref(), Some(&b));
    }
}

#[test]
fn import_reposition_advertises_only_cancel_tool_and_rejects_finish_and_uncrop() {
    let mut state = InteractionState::default();
    let owner = SessionId::new("controller");
    state.subscribe(Some(owner.clone()));
    let selection = SelectionReadModel::default();
    let input = ViewportNavigationInput::default();
    let origin = CommandOrigin::Controller(owner.clone());
    let current_stamp = stamp();

    assert!(
        state
            .begin_import_reposition(
                Some(&input),
                &origin,
                current_stamp.stage_generation,
                current_stamp.stream_generation,
            )
            .is_some()
    );
    let active_ctx = ActionContext {
        tool_active: true,
        reposition_active: true,
        crop: viewport_protocol::viewport::interaction::CropViewState {
            pose: Some(viewport_protocol::viewport::interaction::CropBoxPose {
                center: [0.0; 3],
                half_extents: [1.0; 3],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            }),
            ..Default::default()
        },
        ..actions(&selection)
    };
    let model = state
        .refresh(current_stamp, None, None, active_ctx)
        .expect("reposition interaction model");
    let tool_token = model
        .active_tool
        .as_ref()
        .expect("active reposition tool")
        .token;

    assert_eq!(
        model.available_actions,
        vec![InteractionActionId::CancelTool.stable_id().to_owned()],
        "ImportReposition must advertise CancelTool only (never FinishTool or Uncrop)"
    );

    for forbidden in [InteractionActionId::FinishTool, InteractionActionId::Uncrop] {
        let request = InteractionRequest::Invoke {
            action_id: forbidden.stable_id().into(),
            token: model.token,
            stamp: current_stamp,
            context_id: None,
            tool_token: Some(tool_token),
        };
        assert!(
            state
                .invoke(Some(&owner), &request, current_stamp, active_ctx)
                .is_err(),
            "{forbidden:?} must be rejected while ImportReposition is active"
        );
    }

    let cancel_request = InteractionRequest::Invoke {
        action_id: InteractionActionId::CancelTool.stable_id().into(),
        token: model.token,
        stamp: current_stamp,
        context_id: None,
        tool_token: Some(tool_token),
    };
    assert!(matches!(
        state
            .invoke(Some(&owner), &cancel_request, current_stamp, active_ctx)
            .expect("CancelTool resolves cleanly"),
        ActionResolution::CancelTool
    ));
}

#[test]
fn import_reposition_aborted_drag_requests_gizmo_reset() {
    let mut state = InteractionState::default();
    let input = ViewportNavigationInput::default();
    let origin = CommandOrigin::TrustedLocal;
    assert!(
        state
            .begin_import_reposition(Some(&input), &origin, 1, 1)
            .is_some()
    );
    assert!(!state.take_gizmo_reset());

    state.request_gizmo_reset();
    assert!(state.take_gizmo_reset());
    assert!(!state.take_gizmo_reset());
}
