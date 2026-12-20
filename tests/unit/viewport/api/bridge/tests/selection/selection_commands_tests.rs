use bevy::prelude::*;
use usd_bevy::UsdPrimRef;
use viewport_protocol::*;

use super::support::command_test_app;
use crate::api::ViewportReadModelState;
use crate::api::bridge::commands::apply_viewport_commands;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
use crate::viewport::rendering::scene::SceneAnchorIndex;
use crate::viewport::rendering::scene::index::refresh_scene_anchor_index;
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};
use crate::viewport::stage::Spawned;

const FIRST: &str = "/World/First";
const SECOND: &str = "/World/Second";
const THIRD: &str = "/World/Third";

fn selection_test_app() -> App {
    let mut app = command_test_app();
    app.add_systems(
        Update,
        refresh_scene_anchor_index.before(apply_viewport_commands),
    );
    for path in [FIRST, SECOND, THIRD] {
        app.world_mut().spawn(UsdPrimRef::new(path));
    }
    app.world_mut().resource_mut::<Spawned>().0 = true;
    app.update();
    app
}

fn anchor(path: &str) -> SceneAnchor {
    SceneAnchor::active_session(path)
}

fn next_event(app: &mut App) -> ViewportEventEnvelope {
    app.world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .pop()
        .expect("selection command must publish an event")
}

#[test]
fn rectangle_rejects_after_an_earlier_queued_selection_executes() {
    use crate::viewport::navigation::selection::rectangle_transaction::tests::proof_for_selection_revision;
    let mut app = selection_test_app();
    let revision = app.world().resource::<SelectedTargets>().revision();
    let id = {
        let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
        inbox.send(ViewportCommand::SelectTarget {
            target: Some(anchor(FIRST)),
        });
        inbox.send_rectangle(
            crate::viewport::presentation::queues::CommandOrigin::TrustedLocal,
            ViewportCommand::ReplaceSelection {
                targets: vec![anchor(SECOND)],
                primary: None,
            },
            proof_for_selection_revision(revision),
        )
    };
    app.update();
    assert!(matches!(
        next_event(&mut app).event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    assert!(
        matches!(next_event(&mut app).event, ViewportEvent::CommandRejected { request_id, reason }
        if request_id == id && reason.contains("intervening command"))
    );
    let selection = app.world().resource::<SelectedTargets>();
    assert_eq!(selection.0.targets, vec![anchor(FIRST)]);
    assert_eq!(selection.revision(), revision + 1);
}

#[test]
fn rectangle_revalidates_selection_revision_at_actual_dispatch() {
    use crate::viewport::navigation::selection::rectangle_transaction::tests::proof_for_selection_revision;
    let mut app = selection_test_app();
    let revision = app.world().resource::<SelectedTargets>().revision();
    let id = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send_rectangle(
            crate::viewport::presentation::queues::CommandOrigin::TrustedLocal,
            ViewportCommand::ReplaceSelection {
                targets: vec![anchor(SECOND)],
                primary: None,
            },
            proof_for_selection_revision(revision),
        );
    // A renderer-owned selection mutation outside the inbox is not detectable
    // by the command-consumption fence alone. The real dispatcher must reject it.
    app.world_mut()
        .resource_mut::<SelectedTargets>()
        .replace(SelectionReadModel::from_legacy_target(Some(anchor(FIRST))))
        .unwrap();
    let current = app.world().resource::<SelectedTargets>().revision();
    assert_ne!(current, revision);
    app.update();
    assert!(
        matches!(next_event(&mut app).event, ViewportEvent::CommandRejected { request_id, reason }
        if request_id == id && reason == "Rectangle selection revision changed before execution")
    );
    let selection = app.world().resource::<SelectedTargets>();
    assert_eq!(selection.0.targets, vec![anchor(FIRST)]);
    assert_eq!(selection.revision(), current);
}

fn reduce_next_selection_delta(
    app: &mut App,
    client_selection: &mut SelectionReadModel,
    client_revision: &mut u64,
) {
    let event = next_event(app);
    let ViewportEvent::SelectionDeltaApplied {
        revision,
        added,
        removed,
        primary,
        count,
    } = event.event
    else {
        panic!("selection command must publish a selection delta");
    };
    assert_eq!(revision, client_revision.saturating_add(1));
    client_selection
        .apply_delta(&added, &removed, primary, count)
        .expect("selection delta must reconstruct the authoritative selection");
    assert_eq!(
        client_selection,
        &app.world().resource::<SelectedTargets>().0,
        "client reduction must match the authoritative selection"
    );
    *client_revision = revision;
}

#[test]
fn replace_and_clear_publish_reconstructable_transaction_deltas() {
    let mut app = selection_test_app();
    let mut client_selection = SelectionReadModel::default();
    let mut client_revision = 0;

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor(FIRST)),
        });
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor(SECOND)),
        });
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor(SECOND), anchor(THIRD)],
            primary: Some(anchor(THIRD)),
        },
    );
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor(FIRST), anchor(SECOND)],
            primary: Some(anchor(SECOND)),
        },
    );
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor(FIRST), anchor(SECOND)],
            primary: Some(anchor(FIRST)),
        },
    );
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::ClearSelection);
    app.update();
    reduce_next_selection_delta(&mut app, &mut client_selection, &mut client_revision);
}

#[test]
fn select_target_supports_zero_one_and_many_authoritative_targets() {
    let mut app = selection_test_app();
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget { target: None });
    app.update();
    let event = next_event(&mut app);
    assert!(matches!(
        event.event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    assert!(
        app.world()
            .resource::<SelectedTargets>()
            .0
            .targets
            .is_empty()
    );
    assert!(app.world().resource::<SelectedPrim>().0.is_none());

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor(FIRST)),
        });
    app.update();
    let event = next_event(&mut app);
    assert!(matches!(
        event.event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    assert_eq!(
        app.world().resource::<SelectedTargets>().0,
        SelectionReadModel::from_legacy_target(Some(anchor(FIRST)))
    );
    assert!(app.world().resource::<SelectedPrim>().0.is_some());

    let targets = vec![anchor(THIRD), anchor(FIRST), anchor(SECOND)];
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets,
            primary: Some(anchor(SECOND)),
        },
    );
    app.update();
    let event = next_event(&mut app);
    assert!(matches!(
        event.event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    let selection = &app.world().resource::<SelectedTargets>().0;
    assert_eq!(
        selection.targets,
        vec![anchor(FIRST), anchor(SECOND), anchor(THIRD)]
    );
    assert_eq!(selection.primary, Some(anchor(SECOND)));
    assert_eq!(
        app.world().resource::<SelectedPrim>().0,
        app.world()
            .resource::<SceneAnchorIndex>()
            .resolve(&anchor(SECOND))
    );
}

#[test]
fn unprojected_replace_is_accepted_and_add_remove_preserve_primary_invariants() {
    let mut app = selection_test_app();
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SelectTarget {
            target: Some(anchor(FIRST)),
        });
    app.update();
    let _ = next_event(&mut app);

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor(FIRST), anchor("/World/Unprojected")],
            primary: Some(anchor(FIRST)),
        },
    );
    app.update();
    assert!(matches!(
        next_event(&mut app).event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor(FIRST), anchor("/World/Unprojected")]
    );
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary,
        Some(anchor(FIRST))
    );
    assert_eq!(
        app.world().resource::<SelectedPrim>().0,
        app.world()
            .resource::<SceneAnchorIndex>()
            .resolve(&anchor(FIRST))
    );

    for (target, make_primary) in [(SECOND, true), (SECOND, false)] {
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::AddSelectionTarget {
                target: anchor(target),
                make_primary,
            },
        );
        app.update();
        assert!(matches!(
            next_event(&mut app).event,
            ViewportEvent::SelectionDeltaApplied { .. }
        ));
    }
    assert_eq!(app.world().resource::<SelectedTargets>().0.targets.len(), 3);
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary,
        Some(anchor(SECOND))
    );

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::RemoveSelectionTarget {
            target: anchor(SECOND),
        },
    );
    app.update();
    assert!(matches!(
        next_event(&mut app).event,
        ViewportEvent::SelectionDeltaApplied { .. }
    ));
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor(FIRST), anchor("/World/Unprojected")]
    );
}

#[test]
fn batched_selection_deltas_apply_once_and_preserve_primary_invariants() {
    let mut app = selection_test_app();
    let initial = vec![anchor(FIRST), anchor(SECOND), anchor(THIRD)];
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: initial,
            primary: Some(anchor(FIRST)),
        },
    );
    app.update();
    let _ = next_event(&mut app);
    let before_add_revision = app.world().resource::<SelectedTargets>().revision();

    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::AddSelectionTargets {
            targets: vec![anchor("/World/Unprojected")],
            primary: None,
        },
    );
    app.update();
    let _ = next_event(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().revision(),
        before_add_revision + 1,
        "valid unprojected batched add mutates authority"
    );
    assert!(
        app.world()
            .resource::<SelectedTargets>()
            .0
            .targets
            .contains(&anchor("/World/Unprojected"))
    );

    let before_second_add_revision = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::AddSelectionTargets {
            targets: vec![anchor(SECOND), anchor(THIRD)],
            primary: Some(anchor(THIRD)),
        },
    );
    app.update();
    let _ = next_event(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().revision(),
        before_second_add_revision + 1
    );
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.primary,
        Some(anchor(THIRD))
    );

    let before_remove_revision = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::RemoveSelectionTargets {
            targets: vec![anchor(FIRST), anchor(THIRD), anchor("/World/Unprojected")],
        },
    );
    app.update();
    let _ = next_event(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().revision(),
        before_remove_revision + 1
    );
    assert_eq!(
        app.world().resource::<SelectedTargets>().0,
        SelectionReadModel::from_legacy_target(Some(anchor(SECOND)))
    );

    let before_clear_revision = app.world().resource::<SelectedTargets>().revision();
    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::ClearSelection);
    app.update();
    let _ = next_event(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().revision(),
        before_clear_revision + 1
    );
    assert!(
        app.world()
            .resource::<SelectedTargets>()
            .0
            .targets
            .is_empty()
    );
}

#[test]
fn snapshot_reduces_complete_selection_for_reconnect() {
    let mut app = selection_test_app();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::ReplaceSelection {
            targets: vec![anchor(THIRD), anchor(FIRST), anchor(SECOND)],
            primary: Some(anchor(THIRD)),
        },
    );
    app.update();
    let _ = next_event(&mut app);

    app.world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestSnapshot);
    app.update();
    let snapshot = next_event(&mut app);
    let ViewportEvent::Snapshot { state } = &snapshot.event else {
        panic!("reconnect must receive a snapshot");
    };
    assert_eq!(state.selection.targets.len(), 3);
    assert_eq!(state.selection.primary, Some(anchor(THIRD)));

    let mut reducer = ViewportReadModelState::default();
    reducer.apply(&snapshot);
    assert_eq!(
        reducer
            .snapshot()
            .expect("snapshot reducer state")
            .selection,
        state.selection
    );
}
