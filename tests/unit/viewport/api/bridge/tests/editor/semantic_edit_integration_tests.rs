use anyhow::Result;
use bevy::prelude::*;
use openusd::usd::Stage;
use openusd::vt::Value;
use usd_model::{CanonicalValue, SnapshotSource};
use viewport_protocol::{BimPropertyEditStatus, EditorOperation, ViewportCommand, ViewportEvent};

use crate::api::ViewportCommandInbox;
use crate::api::bridge::state::EditorHistories;
use crate::semantic::viewport::SemanticDiffState;
use crate::viewport::stage::StageHandle;

use super::semantic_edit_integration_support::*;
use super::support::runtime_semantic_test_app;

#[test]
fn semantic_edit_diff_undo_redo_save_replace_and_batch_converge() -> Result<()> {
    let project_root = tempfile::tempdir()?;
    let save_path = project_root.path().join("m3-saved.usda");
    let mut app = runtime_semantic_test_app(project_root.path().to_path_buf());
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage_with_widths()));

    let initial = wait_for_initial_semantics(&mut app)?;
    let mut baseline = initial.clone();
    baseline.source = SnapshotSource::GitCommit {
        oid: "m3-integration-baseline".to_owned(),
    };
    assert!(
        app.world_mut()
            .resource_mut::<SemanticDiffState>()
            .set_git_baseline(baseline)
    );

    select_targets(&mut app, &["/World/A"]);
    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperty {
            mutation: mutation("/World/A", 1.0, 10.0),
        },
    );
    let (event, batch) = wait_for_change(&mut app, &request_id, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::BimPropertyEditCompleted {
            outcome,
            ..
        } if outcome.status == BimPropertyEditStatus::Applied
    ));
    assert!(
        batch
            .changes
            .iter()
            .flat_map(|change| &change.changed_info)
            .any(|path| path == "/World/A.Width")
    );
    assert_eq!(read_width(&app, "/World/A"), 10.0);
    assert_eq!(semantic_width(&app, "/World/A"), CanonicalValue::Real(10.0));
    assert_modified_diff(&app, "/World/A");

    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let undo_request = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::UndoEditor);
    let (event, _) = wait_for_change(&mut app, &undo_request, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::Undo,
            ..
        }
    ));
    assert_eq!(read_width(&app, "/World/A"), 1.0);
    assert_eq!(semantic_width(&app, "/World/A"), CanonicalValue::Real(1.0));
    let diff = app
        .world()
        .resource::<SemanticDiffState>()
        .bim_property_diff(&[anchor("/World/A")])
        .expect("Git-baseline BIM diff after undo");
    assert_eq!(
        diff.status,
        viewport_protocol::BimPropertyDiffStatus::Unchanged
    );

    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let redo_request = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RedoEditor);
    let (event, _) = wait_for_change(&mut app, &redo_request, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::Redo,
            ..
        }
    ));
    assert_eq!(read_width(&app, "/World/A"), 10.0);
    assert_eq!(semantic_width(&app, "/World/A"), CanonicalValue::Real(10.0));
    assert_modified_diff(&app, "/World/A");

    app.world_mut().insert_resource(StageHandle {
        path: save_path.clone(),
        error: None,
    });
    let save_request = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SaveStage);
    let save_event = wait_for_event(&mut app, &save_request)?;
    assert!(matches!(
        save_event.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::SaveStage,
            changed_paths,
            ..
        } if changed_paths.is_empty()
    ));
    let reopened = Stage::open(save_path.to_str().expect("save path is UTF-8"))?;
    assert!(matches!(
        reopened
            .prim(openusd::sdf::path("/World/A")?)?
            .attribute("Width")
            .get::<Value>()?,
        Some(Value::Double(value)) if value == 10.0
    ));
    assert!(app.world().resource::<SemanticDiffState>().has_baseline());
    assert_modified_diff(&app, "/World/A");

    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let replacement_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperty {
            mutation: mutation("/World/A", 10.0, 12.0),
        },
    );
    let (event, _) = wait_for_change(&mut app, &replacement_request, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::BimPropertyEditCompleted {
            outcome,
            ..
        } if outcome.status == BimPropertyEditStatus::Applied
    ));
    assert_eq!(read_width(&app, "/World/A"), 12.0);
    assert_modified_diff(&app, "/World/A");

    let selection_revision = select_targets(&mut app, &["/World/A", "/World/B"]);
    let stale_revision = selection_revision.saturating_sub(1);
    let before_rejected_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let before_rejected_history = app.world().resource::<EditorHistories>().undo_domains.len();
    let rejected_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperties {
            selection_revision: stale_revision,
            mutations: vec![
                mutation("/World/A", 12.0, 20.0),
                mutation("/World/B", 2.0, 30.0),
            ],
        },
    );
    let rejected_event = wait_for_event(&mut app, &rejected_request)?;
    assert!(matches!(
        rejected_event.event,
        ViewportEvent::BimPropertyBatchEditCompleted {
            applied: false,
            outcomes,
            ..
        } if outcomes.iter().all(|outcome| outcome.status == BimPropertyEditStatus::Rejected)
    ));
    assert_eq!(
        app.world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage")
            .current_revision()
            .0,
        before_rejected_revision
    );
    assert_eq!(read_width(&app, "/World/A"), 12.0);
    assert_eq!(read_width(&app, "/World/B"), 2.0);
    assert_eq!(
        app.world().resource::<EditorHistories>().undo_domains.len(),
        before_rejected_history
    );

    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let batch_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperties {
            selection_revision,
            mutations: vec![
                mutation("/World/A", 12.0, 20.0),
                mutation("/World/B", 2.0, 30.0),
            ],
        },
    );
    let (event, batch) = wait_for_change(&mut app, &batch_request, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::BimPropertyBatchEditCompleted {
            applied: true,
            outcomes,
            ..
        } if outcomes.len() == 2
            && outcomes.iter().all(|outcome| outcome.status == BimPropertyEditStatus::Applied)
    ));
    assert!(
        batch
            .changes
            .iter()
            .flat_map(|change| &change.changed_info)
            .any(|path| path == "/World/A.Width")
    );
    assert!(
        batch
            .changes
            .iter()
            .flat_map(|change| &change.changed_info)
            .any(|path| path == "/World/B.Width")
    );
    assert_eq!(read_width(&app, "/World/A"), 20.0);
    assert_eq!(read_width(&app, "/World/B"), 30.0);

    let previous_revision = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let batch_undo_request = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::UndoEditor);
    let (event, _) = wait_for_change(&mut app, &batch_undo_request, previous_revision)?;
    assert!(matches!(
        event.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::Undo,
            ..
        }
    ));
    assert_eq!(read_width(&app, "/World/A"), 12.0);
    assert_eq!(read_width(&app, "/World/B"), 2.0);
    assert_modified_diff(&app, "/World/A");

    Ok(())
}

#[test]
fn immediate_bim_properties_after_undo_redo_and_save_returns_fresh_values_and_dirty_point()
-> Result<()> {
    use crate::api::ViewportEventOutbox;
    use crate::api::bridge::bim::properties_lifecycle::{
        PendingBimProperties, replay_pending_bim_properties,
    };
    use crate::api::bridge::query::dispatch_scene_query_commands;
    use crate::api::bridge::state::SceneSearchRequests;
    use crate::api::query::SceneQueryService;
    use viewport_protocol::{CommonValue, EditorStateReadModel};

    let project_root = tempfile::tempdir()?;
    let save_path = project_root.path().join("undo-redo-fresh-bim.usda");
    let mut app = runtime_semantic_test_app(project_root.path().to_path_buf());
    app.init_resource::<SceneSearchRequests>()
        .init_resource::<SceneQueryService>()
        .init_resource::<PendingBimProperties>()
        .add_systems(
            Update,
            (replay_pending_bim_properties, dispatch_scene_query_commands)
                .chain()
                .before(crate::api::bridge::commands::apply_viewport_commands),
        );
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage_with_widths()));

    let _ = wait_for_initial_semantics(&mut app)?;
    select_targets(&mut app, &["/World/A"]);

    let extract_width =
        |event: &viewport_protocol::ViewportEventEnvelope| -> Option<CanonicalValue> {
            match &event.event {
                ViewportEvent::BimPropertiesRead { properties, .. } => properties
                    .groups
                    .iter()
                    .flat_map(|group| &group.properties)
                    .find(|prop| prop.key == "Width")
                    .and_then(|prop| match &prop.value {
                        CommonValue::Same(value) => Some(value.clone()),
                        CommonValue::Multiple => None,
                    }),
                _ => None,
            }
        };

    // 1. Edit Width from 1.0 -> 10.0 and wait for semantic sync.
    let prev_rev = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let edit_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperty {
            mutation: mutation("/World/A", 1.0, 10.0),
        },
    );
    let (edit_event, _) = wait_for_change(&mut app, &edit_req, prev_rev)?;
    assert!(matches!(
        edit_event.event,
        ViewportEvent::BimPropertyEditCompleted {
            outcome,
            state: EditorStateReadModel {
                can_undo: true,
                can_redo: false,
                is_dirty: true,
            },
            ..
        } if outcome.status == BimPropertyEditStatus::Applied
    ));

    // 2. Undo back to initial clean depth 0, then IMMEDIATELY request BIM properties
    //    on the very next update without waiting for semantic sync first.
    let undo_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::UndoEditor);
    app.update();
    let mut undo_event = None;
    while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
        if ev.request_id.as_deref() == Some(undo_req.as_str()) {
            undo_event = Some(ev);
        }
    }
    let undo_event = undo_event.expect("UndoEditor completes in the first frame");
    assert!(
        matches!(
            undo_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Undo,
                state: EditorStateReadModel {
                    can_undo: false,
                    can_redo: true,
                    is_dirty: false,
                },
                ..
            }
        ),
        "undoing back to the initial clean depth must clear is_dirty; got {:?}",
        undo_event.event
    );

    let props_after_undo_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestBimProperties);
    let props_after_undo = wait_for_event(&mut app, &props_after_undo_req)?;
    assert_eq!(
        extract_width(&props_after_undo),
        Some(CanonicalValue::Real(1.0)),
        "immediate RequestBimProperties after UndoEditor must return the fresh undone value"
    );

    // 3. Redo back to depth 1, then IMMEDIATELY request BIM properties.
    let redo_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RedoEditor);
    app.update();
    let mut redo_event = None;
    while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
        if ev.request_id.as_deref() == Some(redo_req.as_str()) {
            redo_event = Some(ev);
        }
    }
    let redo_event = redo_event.expect("RedoEditor completes in the first frame");
    assert!(
        matches!(
            redo_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Redo,
                state: EditorStateReadModel {
                    can_undo: true,
                    can_redo: false,
                    is_dirty: true,
                },
                ..
            }
        ),
        "redoing away from clean depth 0 must mark dirty; got {:?}",
        redo_event.event
    );

    let props_after_redo_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestBimProperties);
    let props_after_redo = wait_for_event(&mut app, &props_after_redo_req)?;
    assert_eq!(
        extract_width(&props_after_redo),
        Some(CanonicalValue::Real(10.0)),
        "immediate RequestBimProperties after RedoEditor must return the fresh redone value"
    );

    // 4. Save at depth 1 -> clean while preserving can_undo.
    app.world_mut().insert_resource(StageHandle {
        path: save_path.clone(),
        error: None,
    });
    let save_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SaveStage);
    let save_event = wait_for_event(&mut app, &save_req)?;
    assert!(matches!(
        save_event.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::SaveStage,
            state: EditorStateReadModel {
                can_undo: true,
                can_redo: false,
                is_dirty: false,
            },
            ..
        }
    ));

    // 5. Undo to depth 0 (dirty relative to saved depth 1), then redo back to depth 1 (clean again).
    let undo_from_saved = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::UndoEditor);
    let undo_from_saved_ev = wait_for_event(&mut app, &undo_from_saved)?;
    assert!(matches!(
        undo_from_saved_ev.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::Undo,
            state: EditorStateReadModel {
                can_undo: false,
                can_redo: true,
                is_dirty: true,
            },
            ..
        }
    ));

    let redo_to_saved = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RedoEditor);
    let redo_to_saved_ev = wait_for_event(&mut app, &redo_to_saved)?;
    assert!(matches!(
        redo_to_saved_ev.event,
        ViewportEvent::EditorCommandCompleted {
            operation: EditorOperation::Redo,
            state: EditorStateReadModel {
                can_undo: true,
                can_redo: false,
                is_dirty: false,
            },
            ..
        }
    ));

    let reopened = Stage::open(save_path.to_str().expect("save path is UTF-8"))?;
    assert!(matches!(
        reopened
            .prim(openusd::sdf::path("/World/A")?)?
            .attribute("Width")
            .get::<Value>()?,
        Some(Value::Double(value)) if value == 10.0
    ));

    Ok(())
}

#[test]
fn request_bim_properties_defers_while_live_stage_has_unsynced_undo_changes() -> Result<()> {
    use crate::api::ViewportEventOutbox;
    use crate::api::bridge::bim::properties_lifecycle::{
        PendingBimProperties, replay_pending_bim_properties,
    };
    use crate::api::bridge::query::dispatch_scene_query_commands;
    use crate::api::bridge::state::SceneSearchRequests;
    use crate::api::query::SceneQueryService;
    use viewport_protocol::CommonValue;

    let project_root = tempfile::tempdir()?;
    let mut app = runtime_semantic_test_app(project_root.path().to_path_buf());
    app.init_resource::<SceneSearchRequests>()
        .init_resource::<SceneQueryService>()
        .init_resource::<PendingBimProperties>()
        .configure_sets(
            Update,
            usd_bevy::LiveStageSet::Drain
                .before(crate::api::bridge::commands::apply_viewport_commands),
        )
        .add_systems(
            Update,
            (replay_pending_bim_properties, dispatch_scene_query_commands)
                .chain()
                .before(crate::api::bridge::commands::apply_viewport_commands),
        )
        .add_systems(
            PostUpdate,
            replay_pending_bim_properties.after(crate::semantic::viewport::synchronize_live_stage),
        );
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage_with_widths()));

    let _ = wait_for_initial_semantics(&mut app)?;
    select_targets(&mut app, &["/World/A"]);

    // 1. Apply edit 1.0 -> 10.0 and let semantic sync converge.
    let prev_rev = app
        .world()
        .get_non_send::<usd_bevy::LiveStage>()
        .expect("live stage")
        .current_revision()
        .0;
    let edit_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperty {
            mutation: mutation("/World/A", 1.0, 10.0),
        },
    );
    let _ = wait_for_change(&mut app, &edit_req, prev_rev)?;

    // 2. Undo in frame N (runs after LiveStageSet::Drain, so LiveStage.has_changes() is true
    //    at the end of frame N while SemanticSyncState still holds 10.0).
    let undo_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::UndoEditor);
    app.update();
    let mut saw_undo = false;
    while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
        if ev.request_id.as_deref() == Some(undo_req.as_str()) {
            saw_undo = true;
        }
    }
    assert!(saw_undo, "UndoEditor completed on frame N");

    // 3. Immediately queue RequestBimProperties on frame N+1 before semantic sync has caught up.
    let props_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::RequestBimProperties);
    let props_event = wait_for_event(&mut app, &props_req)?;
    let width = match &props_event.event {
        ViewportEvent::BimPropertiesRead { properties, .. } => properties
            .groups
            .iter()
            .flat_map(|group| &group.properties)
            .find(|prop| prop.key == "Width")
            .and_then(|prop| match &prop.value {
                CommonValue::Same(value) => Some(value.clone()),
                CommonValue::Multiple => None,
            }),
        other => panic!("expected BimPropertiesRead, got {other:?}"),
    };
    assert_eq!(
        width,
        Some(CanonicalValue::Real(1.0)),
        "RequestBimProperties must defer until semantic sync absorbs the undone revision"
    );

    Ok(())
}

#[test]
fn request_snapshot_carries_authoritative_editor_state_across_dirty_saved_and_reset() -> Result<()>
{
    use crate::api::ViewportEventOutbox;
    use viewport_protocol::EditorStateReadModel;

    let project_root = tempfile::tempdir()?;
    let save_path = project_root.path().join("snapshot-editor-state.usda");
    let mut app = runtime_semantic_test_app(project_root.path().to_path_buf());
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage_with_widths()));
    app.world_mut().insert_resource(StageHandle {
        path: save_path,
        error: None,
    });
    let _ = wait_for_initial_semantics(&mut app)?;

    let request_snapshot_editor_state = |app: &mut App| -> Result<EditorStateReadModel> {
        let req = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::RequestSnapshot);
        app.update();
        while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
            if ev.request_id.as_deref() == Some(req.as_str())
                && let ViewportEvent::Snapshot { state } = ev.event
            {
                return Ok(state.editor_state);
            }
        }
        anyhow::bail!("snapshot event missing for {req}")
    };

    assert_eq!(
        request_snapshot_editor_state(&mut app)?,
        EditorStateReadModel::default()
    );

    let edit_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
        ViewportCommand::EditBimProperty {
            mutation: mutation("/World/A", 1.0, 10.0),
        },
    );
    let _ = wait_for_event(&mut app, &edit_req)?;
    assert_eq!(
        request_snapshot_editor_state(&mut app)?,
        EditorStateReadModel {
            can_undo: true,
            can_redo: false,
            is_dirty: true,
        }
    );

    let save_req = app
        .world_mut()
        .resource_mut::<ViewportCommandInbox>()
        .send(ViewportCommand::SaveStage);
    let _ = wait_for_event(&mut app, &save_req)?;
    assert_eq!(
        request_snapshot_editor_state(&mut app)?,
        EditorStateReadModel {
            can_undo: true,
            can_redo: false,
            is_dirty: false,
        }
    );

    crate::api::reset_document_edit_state(app.world_mut());
    assert_eq!(
        request_snapshot_editor_state(&mut app)?,
        EditorStateReadModel::default()
    );

    Ok(())
}
