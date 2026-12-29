#[cfg(test)]
mod tests {
    use bevy::prelude::*;
    use viewport_protocol::*;

    use crate::animation::UsdStageTime;
    use crate::api::bridge::ViewerSettingsState;
    use crate::api::bridge::commands::apply_viewport_commands;
    use crate::api::bridge::state::{EditorHistories, RuntimeMutationCoordinator};
    use crate::api::{ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommandInbox};
    use crate::document::stages::recovery::RecoveryStore;
    use crate::physics::PhysicsActive;
    use crate::semantic::viewport::{
        SemanticFilter, SemanticQuery, SemanticResponse, SemanticWorkingStore,
    };
    use crate::viewport::navigation::camera::{CameraMount, CameraOrientationState, FlyTo};
    use crate::viewport::rendering::sampling::{
        DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
    };
    use crate::viewport::rendering::scene::SceneAnchorIndex;
    use crate::viewport::rendering::scene::visualization::DisplayToggles;
    use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};
    use crate::viewport::stage::{LoaderTuning, ReloadRequest, Spawned, StageInfo};

    fn command_test_app() -> App {
        let mut app = App::new();
        app.init_resource::<ViewportCommandInbox>()
            .init_resource::<ViewportEventOutbox>()
            .init_resource::<ViewportTreeCommandInbox>()
            .init_resource::<SceneAnchorIndex>()
            .init_resource::<ReloadRequest>()
            .init_resource::<SelectedPrim>()
            .init_resource::<SelectedTargets>()
            .init_resource::<ViewerSettingsState>()
            .init_resource::<SamplingCoordinatorState>()
            .init_resource::<DlssCapability>()
            .init_resource::<DlssCameraActivation>()
            .init_resource::<CameraMount>()
            .init_resource::<CameraOrientationState>()
            .init_resource::<FlyTo>()
            .init_resource::<UsdStageTime>()
            .init_resource::<DisplayToggles>()
            .init_resource::<LoaderTuning>()
            .init_resource::<PhysicsActive>()
            .init_resource::<EditorHistories>()
            .init_resource::<RuntimeMutationCoordinator>()
            .init_resource::<Spawned>()
            .insert_resource(StageInfo {
                path: "fixtures/spinner.usda".to_owned(),
                ..default()
            })
            .add_systems(Update, apply_viewport_commands);
        app
    }

    #[test]
    fn runtime_mutation_batch_uses_one_writer_and_preserves_revision_guard() {
        let mut app = command_test_app();
        let stage = openusd::usd::Stage::builder()
            .in_memory("bridge_runtime_batch_test.usda")
            .unwrap();
        stage
            .define_prim("/World")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));

        let batch = RuntimeMutationBatch {
            source_id: "connector-a".to_owned(),
            sequence: 1,
            base_revision: 0,
            operations: vec![
                RuntimeMutation::DefinePrim {
                    path: "/World/Box".to_owned(),
                    type_name: "Cube".to_owned(),
                },
                RuntimeMutation::SetAttribute {
                    prim_path: "/World/Box".to_owned(),
                    name: "size".to_owned(),
                    type_name: "double".to_owned(),
                    value: serde_json::json!(3.0),
                },
            ],
        };
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::ApplyRuntimeMutationBatch {
                batch: batch.clone(),
            },
        );
        app.update();

        let accepted = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("runtime batch should publish an acceptance event");
        assert_eq!(accepted.request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            accepted.event,
            ViewportEvent::RuntimeMutationBatchAccepted {
                source_id,
                sequence: 1,
                base_revision: 0,
                applied_operations: 2,
                ..
            } if source_id == "connector-a"
        ));

        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        assert!(usd_bevy::authoring::prim_exists(&live.stage, "/World/Box"));
        assert!(matches!(
            live.stage.prim(openusd::sdf::path("/World/Box").unwrap()).unwrap().attribute("size").get::<openusd::vt::Value>().unwrap(),
            Some(openusd::vt::Value::Double(v)) if (v - 3.0).abs() < f64::EPSILON
        ));

        app.world_mut()
            .get_non_send_mut::<usd_bevy::LiveStage>()
            .expect("live stage")
            .drain_change_batch();
        let stale_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::ApplyRuntimeMutationBatch {
                batch: batch.clone(),
            },
        );
        app.update();
        let rejected = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("stale runtime batch should be rejected");
        assert_eq!(rejected.request_id.as_deref(), Some(stale_request.as_str()));
        assert!(matches!(
            rejected.event,
            ViewportEvent::CommandRejected { reason, .. } if reason.contains("stale runtime base revision")
        ));

        let duplicate_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::ApplyRuntimeMutationBatch {
                batch: RuntimeMutationBatch {
                    base_revision: 1,
                    ..batch
                },
            },
        );
        app.update();
        let duplicate = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("duplicate runtime batch should be rejected");
        assert_eq!(
            duplicate.request_id.as_deref(),
            Some(duplicate_request.as_str())
        );
        assert!(matches!(
            duplicate.event,
            ViewportEvent::CommandRejected { reason, .. } if reason.contains("not newer than the last accepted sequence")
        ));
    }

    #[test]
    fn runtime_attribute_batch_reaches_bevy_and_semantic_worker() -> anyhow::Result<()> {
        let project_root = tempfile::tempdir()?;
        let mut app =
            super::super::support::runtime_semantic_test_app(project_root.path().to_path_buf());
        let stage = openusd::usd::Stage::builder()
            .in_memory("bridge_runtime_semantic_test.usda")
            .unwrap();
        stage
            .define_prim("/World")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        stage
            .define_prim("/World/Box")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));

        let mut initial_snapshot_loaded = false;
        for _ in 0..200 {
            app.update();
            for response in app
                .world()
                .resource::<SemanticWorkingStore>()
                .drain_responses()
            {
                if matches!(response, SemanticResponse::SnapshotLoaded { .. }) {
                    initial_snapshot_loaded = true;
                }
            }
            if initial_snapshot_loaded {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            initial_snapshot_loaded,
            "initial semantic snapshot did not load"
        );
        // The initial semantic sync publishes a request-independent BIM
        // catalogue event. Drain that bootstrap traffic before asserting the
        // correlation of the next command response.
        while app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .is_some()
        {}

        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::ApplyRuntimeMutationBatch {
                batch: RuntimeMutationBatch {
                    source_id: "connector-a".to_owned(),
                    sequence: 1,
                    base_revision: 0,
                    operations: vec![RuntimeMutation::SetAttribute {
                        prim_path: "/World/Box".to_owned(),
                        name: "Comments".to_owned(),
                        type_name: "string".to_owned(),
                        value: serde_json::json!("external"),
                    }],
                },
            },
        );
        app.update();
        let accepted = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("runtime batch should publish an acceptance event");
        assert_eq!(accepted.request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            accepted.event,
            ViewportEvent::RuntimeMutationBatchAccepted { .. }
        ));

        let mut semantic_delta_applied = false;
        for _ in 0..200 {
            app.update();
            for response in app
                .world()
                .resource::<SemanticWorkingStore>()
                .drain_responses()
            {
                if matches!(response, SemanticResponse::DeltaApplied { .. }) {
                    semantic_delta_applied = true;
                }
            }
            if semantic_delta_applied {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(semantic_delta_applied, "semantic delta did not apply");
        assert!(
            app.world()
                .resource::<usd_bevy::PrimEntities>()
                .entity(app.world().resource::<usd_bevy::PathStore>(), "/World/Box")
                .is_some(),
            "Bevy prim index should retain the externally edited prim"
        );

        let store = app.world().resource::<SemanticWorkingStore>();
        assert!(store.submit_query(
            "runtime-query",
            SemanticQuery {
                filters: vec![SemanticFilter::PropertyTextEquals {
                    name: "Comments".to_owned(),
                    value: "external".to_owned(),
                }],
                limit: 10,
                ..default()
            },
        ));
        let mut matched = false;
        for _ in 0..200 {
            app.update();
            for response in app
                .world()
                .resource::<SemanticWorkingStore>()
                .drain_responses()
            {
                if let SemanticResponse::QueryResult { request_id, result } = response
                    && request_id == "runtime-query"
                {
                    matched = result.total == 1
                        && result.rows.iter().any(|row| row.prim_path == "/World/Box");
                }
            }
            if matched {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matched, "semantic query should see the external attribute");

        let session_id = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage should remain available")
            .session_id();
        let recovery = RecoveryStore::new(project_root.path(), session_id)?;
        let mut recovered = None;
        for _ in 0..200 {
            app.update();
            match recovery.restore() {
                Ok(Some(checkpoint)) => {
                    recovered = Some(checkpoint);
                    break;
                }
                Ok(None) => {}
                Err(error) if error.to_string().contains("checkpoint is incomplete") => {}
                Err(error) => return Err(error),
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let recovered = recovered.expect("runtime mutation should create a recovery checkpoint");
        assert!(usd_bevy::authoring::prim_exists(
            &recovered.stage,
            "/World/Box"
        ));
        Ok(())
    }

    #[test]
    fn untracked_editor_mutations_mark_dirty_invalidate_saved_depth_and_recover_on_save() {
        use crate::viewport::stage::StageHandle;

        let temp_dir = tempfile::tempdir().expect("temp dir creates");
        let save_path = temp_dir.path().join("untracked-mutations.usda");
        let mut app = command_test_app();
        let stage = openusd::usd::Stage::builder()
            .in_memory("untracked_editor_mutations.usda")
            .unwrap();
        stage
            .define_prim("/World")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        stage
            .define_prim("/World/A")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        stage
            .define_prim("/World/B")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        stage
            .define_prim("/World/C")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));
        app.world_mut().insert_resource(StageHandle {
            path: save_path,
            error: None,
        });

        let send_and_expect_editor =
            |app: &mut App, command: ViewportCommand| -> EditorStateReadModel {
                let request_id = app
                    .world_mut()
                    .resource_mut::<ViewportCommandInbox>()
                    .send(command);
                app.update();
                let mut matched = None;
                while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
                    if ev.request_id.as_deref() == Some(request_id.as_str()) {
                        matched = Some(ev.event);
                    }
                }
                match matched.expect("editor command emits a response") {
                    ViewportEvent::EditorCommandCompleted { state, .. } => state,
                    other => panic!("expected EditorCommandCompleted, got {other:?}"),
                }
            };

        let after_edit = send_and_expect_editor(
            &mut app,
            ViewportCommand::SetAttribute {
                prim_path: "/World/A".to_owned(),
                name: "Width".to_owned(),
                type_name: "double".to_owned(),
                value: serde_json::json!(10.0),
            },
        );
        assert!(after_edit.is_dirty);
        assert!(after_edit.can_undo);

        let after_save = send_and_expect_editor(&mut app, ViewportCommand::SaveStage);
        assert!(!after_save.is_dirty);
        assert!(after_save.can_undo);

        // Untracked ClearAttribute must mark dirty and discard saved_depth.
        let after_clear = send_and_expect_editor(
            &mut app,
            ViewportCommand::ClearAttribute {
                prim_path: "/World/A".to_owned(),
                name: "Width".to_owned(),
            },
        );
        assert!(after_clear.is_dirty);
        assert!(after_clear.can_undo);

        let after_undo = send_and_expect_editor(&mut app, ViewportCommand::UndoEditor);
        assert!(
            after_undo.is_dirty,
            "undo after an untracked mutation must stay dirty"
        );
        let after_redo = send_and_expect_editor(&mut app, ViewportCommand::RedoEditor);
        assert!(
            after_redo.is_dirty,
            "redo after an untracked mutation must stay dirty until saved again"
        );

        let after_resave = send_and_expect_editor(&mut app, ViewportCommand::SaveStage);
        assert!(!after_resave.is_dirty);

        // No-op RemovePrim on a missing prim must keep a clean stage clean.
        let after_noop_remove = send_and_expect_editor(
            &mut app,
            ViewportCommand::RemovePrim {
                path: "/World/DoesNotExist".to_owned(),
            },
        );
        assert!(!after_noop_remove.is_dirty);

        // Removing an existing prim marks dirty; saving recovers clean state.
        let after_remove = send_and_expect_editor(
            &mut app,
            ViewportCommand::RemovePrim {
                path: "/World/B".to_owned(),
            },
        );
        assert!(after_remove.is_dirty);
        let after_remove_save = send_and_expect_editor(&mut app, ViewportCommand::SaveStage);
        assert!(!after_remove_save.is_dirty);

        // Moving an existing prim marks dirty.
        let after_move = send_and_expect_editor(
            &mut app,
            ViewportCommand::MovePrim {
                old_path: "/World/C".to_owned(),
                new_path: "/World/CMoved".to_owned(),
            },
        );
        assert!(after_move.is_dirty);
    }

    #[test]
    fn untracked_runtime_mutations_mark_dirty_except_noop_remove() {
        use crate::viewport::stage::StageHandle;

        let temp_dir = tempfile::tempdir().expect("temp dir creates");
        let save_path = temp_dir.path().join("untracked-runtime.usda");
        let mut app = command_test_app();
        let stage = openusd::usd::Stage::builder()
            .in_memory("untracked_runtime_mutations.usda")
            .unwrap();
        stage
            .define_prim("/World")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        stage
            .define_prim("/World/A")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        stage
            .define_prim("/World/B")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        stage
            .define_prim("/World/C")
            .unwrap()
            .set_type_name("Cube")
            .unwrap();
        usd_bevy::authoring::set_attribute(
            &stage,
            "/World/A",
            "Width",
            "double",
            openusd::vt::Value::Double(5.0),
        )
        .unwrap();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));
        app.world_mut().insert_resource(StageHandle {
            path: save_path,
            error: None,
        });

        let apply_batch = |app: &mut App,
                           sequence: u64,
                           operations: Vec<RuntimeMutation>|
         -> EditorStateReadModel {
            let live_rev = app
                .world_mut()
                .get_non_send_mut::<usd_bevy::LiveStage>()
                .expect("live stage")
                .drain_change_batch()
                .map_or_else(
                    || {
                        app.world()
                            .get_non_send::<usd_bevy::LiveStage>()
                            .unwrap()
                            .current_revision()
                            .0
                    },
                    |b| b.revision.0,
                );
            let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
                ViewportCommand::ApplyRuntimeMutationBatch {
                    batch: RuntimeMutationBatch {
                        source_id: "connector-untracked".to_owned(),
                        sequence,
                        base_revision: live_rev,
                        operations,
                    },
                },
            );
            app.update();
            let mut matched = None;
            while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
                if ev.request_id.as_deref() == Some(request_id.as_str()) {
                    matched = Some(ev.event);
                }
            }
            match matched.expect("runtime batch emits response") {
                ViewportEvent::RuntimeMutationBatchAccepted { state, .. } => state,
                other => panic!("expected RuntimeMutationBatchAccepted, got {other:?}"),
            }
        };

        let save_clean = |app: &mut App| {
            let req = app
                .world_mut()
                .resource_mut::<ViewportCommandInbox>()
                .send(ViewportCommand::SaveStage);
            app.update();
            while let Some(ev) = app.world_mut().resource_mut::<ViewportEventOutbox>().pop() {
                if ev.request_id.as_deref() == Some(req.as_str()) {
                    assert!(matches!(
                        ev.event,
                        ViewportEvent::EditorCommandCompleted {
                            state: EditorStateReadModel {
                                is_dirty: false,
                                ..
                            },
                            ..
                        }
                    ));
                }
            }
        };

        // No-op RemovePrim keeps clean state.
        let noop = apply_batch(
            &mut app,
            1,
            vec![RuntimeMutation::RemovePrim {
                path: "/World/Missing".to_owned(),
            }],
        );
        assert!(!noop.is_dirty);

        // Existing RemovePrim marks dirty.
        let removed = apply_batch(
            &mut app,
            2,
            vec![RuntimeMutation::RemovePrim {
                path: "/World/B".to_owned(),
            }],
        );
        assert!(removed.is_dirty);
        save_clean(&mut app);

        // MovePrim marks dirty.
        let moved = apply_batch(
            &mut app,
            3,
            vec![RuntimeMutation::MovePrim {
                old_path: "/World/C".to_owned(),
                new_path: "/World/CMoved".to_owned(),
            }],
        );
        assert!(moved.is_dirty);
        save_clean(&mut app);

        // ClearAttribute marks dirty.
        let cleared = apply_batch(
            &mut app,
            4,
            vec![RuntimeMutation::ClearAttribute {
                prim_path: "/World/A".to_owned(),
                name: "Width".to_owned(),
            }],
        );
        assert!(cleared.is_dirty);
    }
}
