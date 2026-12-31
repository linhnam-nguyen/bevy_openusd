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

#[test]
fn classified_hierarchy_group_selection_round_trip_uses_monotonic_authoritative_revision() {
    use crate::api::bridge::query::{
        dispatch_scene_query_commands, publish_stage_load_state,
        refresh_active_hierarchy_projection,
    };
    use crate::api::bridge::state::SceneSearchRequests;
    use crate::api::query::SceneQueryService;
    use crate::cache::contract::HierarchyChildCount;
    use crate::cache::scene::hierarchy::{
        LogicalHierarchyCandidate, LogicalOccurrence, LogicalOccurrenceForest, LogicalPrimRecord,
    };
    use crate::semantic::viewport::SemanticSyncState;
    use crate::viewport::rendering::scene::{ActiveHierarchyProvider, CurrentHierarchyProjection};
    use crate::viewport::stage::StageInfo;

    let mut app = command_test_app();
    app.init_resource::<ActiveHierarchyProvider>()
        .init_resource::<SceneQueryService>()
        .init_resource::<SceneSearchRequests>()
        .insert_resource(crate::viewport::stage::StageHandle {
            path: std::path::PathBuf::from("classified.usda"),
            error: None,
        })
        .insert_resource(SemanticSyncState::from_test_snapshot(
            crate::bim::test_fixtures::snapshot(),
        ))
        .add_systems(
            Update,
            (refresh_scene_anchor_index, dispatch_scene_query_commands)
                .chain()
                .before(apply_viewport_commands),
        )
        .add_systems(
            PostUpdate,
            (
                refresh_active_hierarchy_projection,
                publish_stage_load_state,
            )
                .chain(),
        );

    let root = anchor("/World");
    let prim_rows = [
        ("/World", true, 3u32),
        ("/World/WallA", true, 0),
        ("/World/WallB", false, 0),
        ("/World/EquipmentA", true, 0),
    ];
    let records = prim_rows
        .iter()
        .map(|(path, visible, child_count)| {
            let row_anchor = anchor(path);
            LogicalPrimRecord {
                parent: (row_anchor != root).then(|| root.clone()),
                anchor: row_anchor,
                prim_path: (*path).to_owned(),
                label: path.rsplit('/').next().unwrap_or(path).to_owned(),
                display_name: None,
                type_name: None,
                child_count: HierarchyChildCount::Known(*child_count),
                authored_visible: *visible,
                geometry_ref: None,
                movable_import_root: false,
            }
        })
        .collect();
    let forest = LogicalOccurrenceForest {
        canonical: true,
        occurrences: prim_rows
            .iter()
            .map(|(path, visible, _)| {
                let row_anchor = anchor(path);
                (
                    row_anchor.clone(),
                    LogicalOccurrence {
                        parent: (row_anchor != root).then(|| root.clone()),
                        children_unknown: false,
                        authored_visible: *visible,
                    },
                )
            })
            .collect(),
    };
    let generation = app.world().resource::<StageInfo>().activation_generation;
    let initial_projection = {
        let mut index = app.world_mut().resource_mut::<SceneAnchorIndex>();
        index.install_logical_hierarchy(LogicalHierarchyCandidate { records, forest }, generation)
    };
    app.insert_resource(initial_projection);
    app.world_mut().resource_mut::<Spawned>().0 = true;
    app.update();
    while app
        .world_mut()
        .resource_mut::<ViewportEventOutbox>()
        .pop()
        .is_some()
    {}

    let drain_events = |app: &mut App| {
        let mut out = Vec::new();
        while let Some(event) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
            out.push(event);
        }
        out
    };

    // 1. Activate BIM classification [Category, Level] and request root page in the same frame.
    let recipe = ClassificationRecipe::new(vec![
        ClassificationLevel::new("category", BimFieldKey::Category),
        ClassificationLevel::new("level", BimFieldKey::property("Level")),
    ]);
    {
        let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
        inbox.send(ViewportCommand::SetHierarchySource {
            source: HierarchySource::BimClassification,
            classification_recipe: Some(recipe.clone()),
        });
        inbox.send(ViewportCommand::RequestHierarchyChildren {
            source: HierarchySource::BimClassification,
            parent_id: None,
            page: 0,
            page_size: 64,
        });
    }
    app.update();

    let events = drain_events(&mut app);
    let root_page = events
        .iter()
        .find_map(|envelope| match &envelope.event {
            ViewportEvent::HierarchyChildren {
                source: HierarchySource::BimClassification,
                page,
            } => Some(page.clone()),
            _ => None,
        })
        .expect("root classification page must arrive");
    let current_rev = app
        .world()
        .resource::<CurrentHierarchyProjection>()
        .revision();
    assert!(current_rev >= 1);
    assert_eq!(
        root_page.revision, current_rev,
        "HierarchyChildrenPage revision must match CurrentHierarchyProjection after PostUpdate"
    );
    let snapshot_rev = events
        .iter()
        .rev()
        .find_map(|envelope| match &envelope.event {
            ViewportEvent::Snapshot { state }
                if state.hierarchy_source == HierarchySource::BimClassification =>
            {
                Some(state.hierarchy_revision)
            }
            _ => None,
        })
        .expect("snapshot must advertise BimClassification hierarchy revision");
    assert_eq!(snapshot_rev, current_rev);

    let walls_group = root_page
        .nodes
        .iter()
        .find(|node| node.name == "Walls")
        .expect("Walls category group");
    let equipment_group = root_page
        .nodes
        .iter()
        .find(|node| node.name == "Equipment")
        .expect("Equipment category group");

    // 2. Request nested Level children under Walls and verify revision remains unchanged.
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::RequestHierarchyChildren {
            source: HierarchySource::BimClassification,
            parent_id: Some(walls_group.id.clone()),
            page: 0,
            page_size: 64,
        },
    );
    app.update();
    let nested_events = drain_events(&mut app);
    let nested_page = nested_events
        .iter()
        .find_map(|envelope| match &envelope.event {
            ViewportEvent::HierarchyChildren { page, .. } => Some(page.clone()),
            _ => None,
        })
        .expect("nested Level page");
    assert_eq!(nested_page.revision, current_rev);
    let level_group = nested_page
        .nodes
        .iter()
        .find(|node| node.name == "02")
        .expect("nested Level 02 group");

    // 3. Select Walls (All) -> both WallA and WallB selected, plus BIM properties readable.
    let sel_rev = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SelectHierarchyGroup {
            intent: HierarchyGroupSelectionIntent {
                source: HierarchySource::BimClassification,
                node_id: walls_group.id.clone(),
                hierarchy_revision: root_page.revision,
                selection_revision: sel_rev,
                mode: HierarchyGroupSelectionMode::All,
                additive: false,
                frame: false,
            },
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    let selected_all = app.world().resource::<SelectedTargets>().0.targets.clone();
    assert_eq!(
        selected_all,
        vec![anchor("/World/WallA"), anchor("/World/WallB")]
    );
    {
        let semantic = app.world().resource::<SemanticSyncState>();
        let snapshot = semantic.snapshot().expect("semantic snapshot present");
        let index = semantic.shared_bim_index().expect("shared BIM index");
        let selection = app.world().resource::<SelectedTargets>();
        let properties = crate::bim::BimReadService::with_index(snapshot, index)
            .read_properties(
                &selection.0,
                selection.revision(),
                crate::bim::BimReadPolicy::default(),
            )
            .expect("BIM properties readable for selected classified group");
        assert_eq!(properties.targets, selected_all);
        let flat = properties
            .groups
            .iter()
            .flat_map(|group| group.properties.iter())
            .map(|prop| (prop.key.as_str(), &prop.value))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            flat.get("Width"),
            Some(&&CommonValue::Same(CanonicalValue::Real(0.2)))
        );
        assert_eq!(flat.get("Mark"), Some(&&CommonValue::Multiple));
        assert_eq!(flat.get("Level"), Some(&&CommonValue::Multiple));
    }

    // 4. Select Walls (Visible) -> excludes hidden WallB and selects only WallA.
    let sel_rev = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SelectHierarchyGroup {
            intent: HierarchyGroupSelectionIntent {
                source: HierarchySource::BimClassification,
                node_id: walls_group.id.clone(),
                hierarchy_revision: root_page.revision,
                selection_revision: sel_rev,
                mode: HierarchyGroupSelectionMode::Visible,
                additive: false,
                frame: false,
            },
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor("/World/WallA")]
    );

    // 5. Select nested Level 02 group, then switch to unrelated Equipment group.
    let sel_rev = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SelectHierarchyGroup {
            intent: HierarchyGroupSelectionIntent {
                source: HierarchySource::BimClassification,
                node_id: level_group.id.clone(),
                hierarchy_revision: nested_page.revision,
                selection_revision: sel_rev,
                mode: HierarchyGroupSelectionMode::All,
                additive: false,
                frame: false,
            },
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor("/World/WallA")]
    );

    let sel_rev = app.world().resource::<SelectedTargets>().revision();
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SelectHierarchyGroup {
            intent: HierarchyGroupSelectionIntent {
                source: HierarchySource::BimClassification,
                node_id: equipment_group.id.clone(),
                hierarchy_revision: root_page.revision,
                selection_revision: sel_rev,
                mode: HierarchyGroupSelectionMode::All,
                additive: false,
                frame: false,
            },
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    assert_eq!(
        app.world().resource::<SelectedTargets>().0.targets,
        vec![anchor("/World/EquipmentA")]
    );

    // 6. Changing classification recipe advances revision monotonically and rejects stale revision.
    let updated_recipe = ClassificationRecipe::new(vec![ClassificationLevel::new(
        "category",
        BimFieldKey::Category,
    )]);
    app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SetHierarchySource {
            source: HierarchySource::BimClassification,
            classification_recipe: Some(updated_recipe),
        },
    );
    app.update();
    let _ = drain_events(&mut app);
    let next_rev = app
        .world()
        .resource::<CurrentHierarchyProjection>()
        .revision();
    assert!(
        next_rev > current_rev,
        "classification revision must advance strictly monotonically: before={current_rev}, after={next_rev}"
    );

    let sel_rev = app.world().resource::<SelectedTargets>().revision();
    let stale_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::SelectHierarchyGroup {
            intent: HierarchyGroupSelectionIntent {
                source: HierarchySource::BimClassification,
                node_id: walls_group.id.clone(),
                hierarchy_revision: current_rev,
                selection_revision: sel_rev,
                mode: HierarchyGroupSelectionMode::All,
                additive: false,
                frame: false,
            },
        },
    );
    app.update();
    let stale_events = drain_events(&mut app);
    assert!(stale_events.iter().any(|envelope| matches!(
        &envelope.event,
        ViewportEvent::CommandRejected { request_id, reason }
            if request_id == &stale_id && reason.contains("superseded")
    )));
}
