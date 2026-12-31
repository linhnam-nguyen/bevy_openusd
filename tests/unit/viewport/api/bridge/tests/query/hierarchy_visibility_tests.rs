use bevy::prelude::*;
use viewport_protocol::{
    HierarchyNodeId, HierarchyNodeKind, HierarchyNodeReadModel, HierarchyReadModel,
    HierarchySource, HierarchyVisibilityState, SceneAnchor, ViewportCommand, ViewportEvent,
};

use super::support::command_test_app;
use crate::api::bridge::commands::apply_viewport_commands;
use crate::api::bridge::tree::apply_tree_commands;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, HierarchyPageIndex, HierarchyVisibilityIndex,
    HierarchyVisibilityTarget, SceneAnchorIndex,
};

#[test]
fn bim_group_visibility_updates_all_scene_occurrences_and_publishes_authoritative_event() {
    let mut app = command_test_app();
    app.add_systems(Update, apply_tree_commands.after(apply_viewport_commands));

    let first = app.world_mut().spawn(Visibility::Visible).id();
    let second = app.world_mut().spawn(Visibility::Visible).id();
    let first_anchor = SceneAnchor::active_session("/World/Window_A");
    let second_anchor = SceneAnchor::active_session("/World/Window_B");
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_entities(vec![
            (first_anchor.clone(), first),
            (second_anchor.clone(), second),
        ]);

    let group_id = HierarchyNodeId::new("bim-group-windows");
    let first_id = HierarchyNodeId::new("bim-leaf-window-a");
    let second_id = HierarchyNodeId::new("bim-leaf-window-b");
    let read_model = HierarchyReadModel {
        source: HierarchySource::BimClassification,
        revision: 1,
        nodes: vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                group_id.clone(),
                None,
                "Fenêtres".to_owned(),
                "Fenêtres".to_owned(),
                HierarchyNodeKind::Group,
                false,
                true,
            ),
            HierarchyNodeReadModel::scene(
                first_id.clone(),
                Some(group_id.clone()),
                "Window A".to_owned(),
                "Fenêtres / Window A".to_owned(),
                first_anchor.clone(),
                None,
                true,
                false,
            ),
            HierarchyNodeReadModel::scene(
                second_id.clone(),
                Some(group_id.clone()),
                "Window B".to_owned(),
                "Fenêtres / Window B".to_owned(),
                second_anchor.clone(),
                None,
                true,
                false,
            ),
        ],
    };
    let visibility_index =
        HierarchyVisibilityIndex::from_targets(std::collections::HashMap::from([
            (
                group_id.clone(),
                vec![
                    HierarchyVisibilityTarget::PrimPath(first_anchor.prim_path.clone()),
                    HierarchyVisibilityTarget::PrimPath(second_anchor.prim_path.clone()),
                ],
            ),
            (
                first_id.clone(),
                vec![HierarchyVisibilityTarget::PrimPath(
                    first_anchor.prim_path.clone(),
                )],
            ),
            (
                second_id.clone(),
                vec![HierarchyVisibilityTarget::PrimPath(
                    second_anchor.prim_path.clone(),
                )],
            ),
        ]));
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() =
        CurrentHierarchyProjection::from_shared_parts_with_visibility(
            std::sync::Arc::new(read_model.clone()),
            HierarchyPageIndex::from_read_model(&read_model),
            visibility_index,
        );

    let hide_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetHierarchyNodeVisibility {
            source: HierarchySource::BimClassification,
            node_id: group_id.clone(),
            visible: false,
        },
    );
    app.update();

    assert_eq!(
        *app.world().get::<Visibility>(first).unwrap(),
        Visibility::Hidden
    );
    assert_eq!(
        *app.world().get::<Visibility>(second).unwrap(),
        Visibility::Hidden
    );
    let events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(events.iter().any(|event| {
        event.request_id.as_deref() == Some(hide_request.as_str())
            && matches!(
                event.event,
                ViewportEvent::HierarchyVisibilityChanged {
                    source: HierarchySource::BimClassification,
                    ref target,
                    visibility: HierarchyVisibilityState::Hidden,
                    ..
                } if target == &group_id
            )
    }));

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetHierarchyNodeVisibility {
            source: HierarchySource::BimClassification,
            node_id: group_id,
            visible: true,
        },
    );
    app.update();
    assert_eq!(
        *app.world().get::<Visibility>(first).unwrap(),
        Visibility::Visible
    );
    assert_eq!(
        *app.world().get::<Visibility>(second).unwrap(),
        Visibility::Visible
    );
}

fn setup_scoped_visibility_app() -> App {
    use crate::viewport::navigation::input::ViewportNavigationInput;
    use crate::viewport::navigation::interaction::InteractionState;
    use crate::viewport::stage::StageInfo;

    let mut app = command_test_app();
    app.init_resource::<InteractionState>()
        .init_resource::<ViewportNavigationInput>()
        .insert_resource(StageInfo {
            path: "fixtures/visibility.usda".to_owned(),
            activation_generation: 1,
            ..default()
        })
        .add_systems(Update, apply_tree_commands.after(apply_viewport_commands));

    {
        let mut interaction = app.world_mut().resource_mut::<InteractionState>();
        interaction.subscribe(Some(viewport_protocol::SessionId::new("session-1")));
    }
    {
        let mut input = app.world_mut().resource_mut::<ViewportNavigationInput>();
        input.begin_stream_generation(1);
    }
    app
}

fn queue_scoped_visibility(
    app: &mut App,
    request_id: &str,
    mode: crate::viewport::navigation::interaction::VisibilityAction,
    targets: Vec<SceneAnchor>,
) {
    let scene_revision = app.world().resource::<SceneAnchorIndex>().revision();
    let selection_revision = app
        .world()
        .resource::<crate::viewport::rendering::scene::SelectedTargets>()
        .revision();
    let gesture_revision = app
        .world()
        .resource::<crate::viewport::navigation::input::ViewportNavigationInput>()
        .gesture_revision();
    app.world_mut()
        .resource_mut::<crate::api::ViewportTreeCommandInbox>()
        .push_qualified(crate::api::ViewportTreeWork {
            command: crate::api::ViewportTreeCommand::ScopedVisibility {
                request_id: request_id.to_owned(),
                mode,
                targets,
                selection_revision,
                scene_revision,
                stage_generation: 1,
                source_session: Some(viewport_protocol::SessionId::new("session-1")),
                stream_generation: 1,
                gesture_revision,
            },
            origin: crate::viewport::presentation::queues::CommandOrigin::TrustedLocal,
            stage_generation: Some(1),
        });
}

#[test]
fn scoped_visibility_publishes_hierarchy_visibility_events_for_bim_classification() {
    use crate::viewport::navigation::interaction::VisibilityAction;

    let mut app = setup_scoped_visibility_app();
    let root_anchor = SceneAnchor::active_session("/World");
    let first_anchor = SceneAnchor::active_session("/World/Window_A");
    let second_anchor = SceneAnchor::active_session("/World/Window_B");
    let prim_nodes = vec![
        viewport_protocol::PrimNodeReadModel {
            anchor: root_anchor.clone(),
            parent: None,
            label: "World".to_owned(),
            display_name: None,
            visible: true,
            has_children: true,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: first_anchor.clone(),
            parent: Some(root_anchor.clone()),
            label: "Window_A".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: second_anchor.clone(),
            parent: Some(root_anchor),
            label: "Window_B".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
            movable_import_root: false,
        },
    ];
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_nodes(prim_nodes);

    let group_id = HierarchyNodeId::new("bim-group-windows");
    let first_id = HierarchyNodeId::new("bim-leaf-window-a");
    let second_id = HierarchyNodeId::new("bim-leaf-window-b");
    let read_model = HierarchyReadModel {
        source: HierarchySource::BimClassification,
        revision: 1,
        nodes: vec![
            HierarchyNodeReadModel::virtual_node_with_kind(
                group_id.clone(),
                None,
                "Fenêtres".to_owned(),
                "Fenêtres".to_owned(),
                HierarchyNodeKind::Group,
                false,
                true,
            ),
            HierarchyNodeReadModel::scene(
                first_id.clone(),
                Some(group_id.clone()),
                "Window A".to_owned(),
                "Fenêtres / Window A".to_owned(),
                first_anchor.clone(),
                None,
                true,
                false,
            ),
            HierarchyNodeReadModel::scene(
                second_id.clone(),
                Some(group_id.clone()),
                "Window B".to_owned(),
                "Fenêtres / Window B".to_owned(),
                second_anchor.clone(),
                None,
                true,
                false,
            ),
        ],
    };
    let visibility_index =
        HierarchyVisibilityIndex::from_targets(std::collections::HashMap::from([
            (
                group_id.clone(),
                vec![
                    HierarchyVisibilityTarget::PrimPath(first_anchor.prim_path.clone()),
                    HierarchyVisibilityTarget::PrimPath(second_anchor.prim_path.clone()),
                ],
            ),
            (
                first_id.clone(),
                vec![HierarchyVisibilityTarget::PrimPath(
                    first_anchor.prim_path.clone(),
                )],
            ),
            (
                second_id.clone(),
                vec![HierarchyVisibilityTarget::PrimPath(
                    second_anchor.prim_path.clone(),
                )],
            ),
        ]));
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() =
        CurrentHierarchyProjection::from_shared_parts_with_visibility(
            std::sync::Arc::new(read_model.clone()),
            HierarchyPageIndex::from_read_model(&read_model),
            visibility_index,
        );

    // 1. Hide Window_A -> expects HierarchyVisibilityChanged for BimClassification
    // marking Window_A Hidden and group Mixed, while keeping PrimVisibilityChanged.
    queue_scoped_visibility(
        &mut app,
        "scoped-hide-1",
        VisibilityAction::Hide,
        vec![first_anchor.clone()],
    );
    app.update();
    let hide_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(hide_events.iter().any(|env| matches!(
        &env.event,
        ViewportEvent::PrimVisibilityChanged { target, visible: false } if target == &first_anchor
    )));
    assert!(
        hide_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::BimClassification,
                target,
                visibility: HierarchyVisibilityState::Hidden,
                ancestors,
            } if target == &first_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "Hide in BimClassification must emit HierarchyVisibilityChanged with Mixed group, got: {hide_events:?}"
    );

    // 2. Isolate Window_A -> Window_A Visible, Window_B Hidden, group Mixed.
    queue_scoped_visibility(
        &mut app,
        "scoped-isolate-1",
        VisibilityAction::Isolate,
        vec![first_anchor.clone()],
    );
    app.update();
    let isolate_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        isolate_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::BimClassification,
                target,
                visibility: HierarchyVisibilityState::Hidden,
                ancestors,
            } if target == &second_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "Isolate in BimClassification must emit HierarchyVisibilityChanged for Window_B Hidden + group Mixed, got: {isolate_events:?}"
    );
    assert!(
        isolate_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::BimClassification,
                target,
                visibility: HierarchyVisibilityState::Visible,
                ..
            } if target == &first_id
        )),
        "Isolate in BimClassification must emit HierarchyVisibilityChanged for Window_A Visible, got: {isolate_events:?}"
    );

    // 3. ShowAll -> group (and its descendants) restored to Visible.
    queue_scoped_visibility(
        &mut app,
        "scoped-show-all-1",
        VisibilityAction::ShowAll,
        vec![],
    );
    app.update();
    let show_all_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        show_all_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::BimClassification,
                target,
                visibility: HierarchyVisibilityState::Visible,
                ..
            } if target == &group_id
        )),
        "ShowAll in BimClassification must emit uniform group Visible event, got: {show_all_events:?}"
    );

    // 4. SetSubtreeVisibility(Window_A, false) while BimClassification is active
    // must ALSO emit HierarchyVisibilityChanged for BimClassification.
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetSubtreeVisibility {
            target: first_anchor,
            visible: false,
        },
    );
    app.update();
    let subtree_bim_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        subtree_bim_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::BimClassification,
                target,
                visibility: HierarchyVisibilityState::Hidden,
                ancestors,
            } if target == &first_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "SetSubtreeVisibility in BimClassification must emit HierarchyVisibilityChanged with Mixed group, got: {subtree_bim_events:?}"
    );
}

#[test]
fn scoped_and_subtree_visibility_publish_mixed_ancestors_in_prim_mode() {
    use crate::viewport::navigation::interaction::VisibilityAction;

    let mut app = setup_scoped_visibility_app();
    let root_anchor = SceneAnchor::active_session("/World");
    let group_anchor = SceneAnchor::active_session("/World/Group");
    let child_a_anchor = SceneAnchor::active_session("/World/Group/A");
    let child_b_anchor = SceneAnchor::active_session("/World/Group/B");
    let root_id = HierarchyNodeId::for_scene_anchor(&root_anchor);
    let group_id = HierarchyNodeId::for_scene_anchor(&group_anchor);
    let child_a_id = HierarchyNodeId::for_scene_anchor(&child_a_anchor);
    let child_b_id = HierarchyNodeId::for_scene_anchor(&child_b_anchor);

    let prim_nodes = vec![
        viewport_protocol::PrimNodeReadModel {
            anchor: root_anchor.clone(),
            parent: None,
            label: "World".to_owned(),
            display_name: None,
            visible: true,
            has_children: true,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: group_anchor.clone(),
            parent: Some(root_anchor.clone()),
            label: "Group".to_owned(),
            display_name: None,
            visible: true,
            has_children: true,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: child_a_anchor.clone(),
            parent: Some(group_anchor.clone()),
            label: "A".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: child_b_anchor.clone(),
            parent: Some(group_anchor),
            label: "B".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
            movable_import_root: false,
        },
    ];
    let projection = CurrentHierarchyProjection::from_prim_nodes(&prim_nodes, 1);
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() = projection;
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_nodes(prim_nodes);

    // 1. SetSubtreeVisibility(child_a, false) -> must emit HierarchyVisibilityChanged
    // marking BOTH /World/Group and /World as Mixed (verifying multi-level Prim depth ordering).
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetSubtreeVisibility {
            target: child_a_anchor.clone(),
            visible: false,
        },
    );
    app.update();
    let subtree_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        subtree_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::Prim,
                target,
                visibility: HierarchyVisibilityState::Hidden,
                ancestors,
            } if target == &child_a_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
                && ancestors.iter().any(|a| a.node_id == root_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "SetSubtreeVisibility in Prim mode must emit Mixed for all ancestors, got: {subtree_events:?}"
    );

    // 2. ScopedVisibility::ShowAll -> restores /World uniformly to Visible.
    queue_scoped_visibility(
        &mut app,
        "prim-show-all-1",
        VisibilityAction::ShowAll,
        vec![],
    );
    app.update();
    let show_all_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        show_all_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::Prim,
                target,
                visibility: HierarchyVisibilityState::Visible,
                ..
            } if target == &root_id
        )),
        "ShowAll in Prim mode must restore root to Visible, got: {show_all_events:?}"
    );

    // 3. ScopedVisibility::Isolate(child_a) -> child_b Hidden, child_a Visible,
    // both /World/Group and /World Mixed.
    queue_scoped_visibility(
        &mut app,
        "prim-isolate-1",
        VisibilityAction::Isolate,
        vec![child_a_anchor.clone()],
    );
    app.update();
    let isolate_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        isolate_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::Prim,
                target,
                visibility: HierarchyVisibilityState::Hidden,
                ancestors,
            } if target == &child_b_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
                && ancestors.iter().any(|a| a.node_id == root_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "Isolate in Prim mode must emit HierarchyVisibilityChanged with Mixed ancestors, got: {isolate_events:?}"
    );

    // 4. Re-isolating already-isolated child_a must still reconcile Mixed ancestors
    // after PrimVisibilityChanged(/World, false) + PrimVisibilityChanged(child_a, true).
    queue_scoped_visibility(
        &mut app,
        "prim-isolate-repeat",
        VisibilityAction::Isolate,
        vec![child_a_anchor],
    );
    app.update();
    let repeat_events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        repeat_events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::Prim,
                target,
                visibility: HierarchyVisibilityState::Visible,
                ancestors,
            } if target == &child_a_id
                && ancestors.iter().any(|a| a.node_id == group_id && a.visibility == HierarchyVisibilityState::Mixed)
                && ancestors.iter().any(|a| a.node_id == root_id && a.visibility == HierarchyVisibilityState::Mixed)
        )),
        "Repeated Isolate in Prim mode must still reconcile Mixed ancestors, got: {repeat_events:?}"
    );
}

#[test]
fn single_child_isolate_in_prim_mode_reconciles_parent_back_to_visible() {
    use crate::viewport::navigation::interaction::VisibilityAction;

    let mut app = setup_scoped_visibility_app();
    let root_anchor = SceneAnchor::active_session("/World");
    let only_anchor = SceneAnchor::active_session("/World/Only");
    let root_id = HierarchyNodeId::for_scene_anchor(&root_anchor);
    let only_id = HierarchyNodeId::for_scene_anchor(&only_anchor);
    let prim_nodes = vec![
        viewport_protocol::PrimNodeReadModel {
            anchor: root_anchor.clone(),
            parent: None,
            label: "World".to_owned(),
            display_name: None,
            visible: true,
            has_children: true,
            movable_import_root: false,
        },
        viewport_protocol::PrimNodeReadModel {
            anchor: only_anchor.clone(),
            parent: Some(root_anchor),
            label: "Only".to_owned(),
            display_name: None,
            visible: true,
            has_children: false,
            movable_import_root: false,
        },
    ];
    *app.world_mut().resource_mut::<CurrentHierarchyProjection>() =
        CurrentHierarchyProjection::from_prim_nodes(&prim_nodes, 1);
    *app.world_mut().resource_mut::<SceneAnchorIndex>() =
        SceneAnchorIndex::from_test_nodes(prim_nodes);

    queue_scoped_visibility(
        &mut app,
        "prim-single-isolate",
        VisibilityAction::Isolate,
        vec![only_anchor],
    );
    app.update();
    let events: Vec<_> =
        std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
            .collect();
    assert!(
        events.iter().any(|env| matches!(
            &env.event,
            ViewportEvent::HierarchyVisibilityChanged {
                source: HierarchySource::Prim,
                target,
                visibility: HierarchyVisibilityState::Visible,
                ancestors,
            } if target == &only_id
                && ancestors.iter().any(|a| a.node_id == root_id && a.visibility == HierarchyVisibilityState::Visible)
        )),
        "Single-child Isolate must reconcile parent back to Visible after PrimVisibilityChanged(root, false), got: {events:?}"
    );
}
