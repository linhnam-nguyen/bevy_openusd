#[cfg(test)]
mod tests {
    use bevy::prelude::*;
    use viewport_protocol::*;

    use crate::animation::UsdStageTime;
    use crate::api::bridge::ViewerSettingsState;
    use crate::api::bridge::bim::properties_lifecycle::{
        PendingBimCatalogueRequests, replay_pending_bim_catalogue,
    };
    use crate::api::bridge::commands::apply_viewport_commands;
    use crate::api::bridge::product_stage_lifecycle_hooks;
    use crate::api::bridge::state::{EditorHistories, RuntimeMutationCoordinator};
    use crate::api::{
        CommandOrigin, ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommandInbox,
    };
    use crate::physics::PhysicsActive;
    use crate::viewport::navigation::camera::{
        ArcballCamera, CameraMount, CameraOrientationState, CameraProjectionMemory, FlyTo,
    };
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
            .init_resource::<CameraProjectionMemory>()
            .init_resource::<FlyTo>()
            .init_resource::<UsdStageTime>()
            .init_resource::<DisplayToggles>()
            .init_resource::<LoaderTuning>()
            .init_resource::<PhysicsActive>()
            .init_resource::<EditorHistories>()
            .init_resource::<RuntimeMutationCoordinator>()
            .init_resource::<crate::bim::BimClassificationFieldCatalogueState>()
            .init_resource::<Spawned>()
            .insert_resource(StageInfo {
                path: "fixtures/spinner.usda".to_owned(),
                ..default()
            })
            .add_systems(Update, apply_viewport_commands);
        app
    }

    fn catalogue_replay_test_app() -> App {
        let mut app = command_test_app();
        app.init_resource::<PendingBimCatalogueRequests>()
            .add_systems(
                Update,
                replay_pending_bim_catalogue.after(apply_viewport_commands),
            );
        app
    }

    #[test]
    fn commands_update_runtime_state_and_publish_correlated_events() {
        let mut app = command_test_app();
        let stage = usd_bevy::LiveStage::new(
            openusd::usd::Stage::builder()
                .in_memory("playback-commands.usda")
                .expect("test stage"),
        );
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        clock.reset_for_stage(Some(stage.stage_identity()));
        clock.end_time_code = 1.0;
        clock.playback_readiness = TimelinePlaybackReadiness::CanonicalReady;
        app.world_mut().insert_non_send(stage);
        let request_ids = {
            let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
            vec![
                inbox.send(ViewportCommand::SetOverlay {
                    overlay: OverlayKind::Wireframe,
                    enabled: true,
                }),
                inbox.send(ViewportCommand::SetPlayback { playing: true }),
                inbox.send(ViewportCommand::Seek { seconds: 999.0 }),
                inbox.send(ViewportCommand::SetPhysicsRunning { running: true }),
            ]
        };

        app.update();

        assert_eq!(
            app.world()
                .resource::<DisplayToggles>()
                .renderer
                .render_mode,
            RenderMode::Wireframe
        );
        assert!(app.world().resource::<UsdStageTime>().playing);
        assert_eq!(app.world().resource::<UsdStageTime>().seconds, 1.0 / 24.0);
        assert!(app.world().resource::<PhysicsActive>().0);

        let events: Vec<_> =
            std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
                .collect();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0].request_id.as_deref(),
            Some(request_ids[0].as_str())
        );
        assert!(matches!(
            events[0].event,
            ViewportEvent::PresentationChanged { .. }
        ));
        assert_eq!(
            events[1].request_id.as_deref(),
            Some(request_ids[1].as_str())
        );
        assert!(matches!(
            events[1].event,
            ViewportEvent::TimelineChanged { .. }
        ));
        assert_eq!(
            events[2].request_id.as_deref(),
            Some(request_ids[2].as_str())
        );
        assert!(matches!(
            events[2].event,
            ViewportEvent::TimelineChanged { .. }
        ));
        assert_eq!(
            events[3].request_id.as_deref(),
            Some(request_ids[3].as_str())
        );
        assert!(matches!(
            events[3].event,
            ViewportEvent::PhysicsChanged { running: true }
        ));
    }

    #[test]
    fn activation_lock_rejects_playback_commands_for_the_retained_stage() {
        let mut app = command_test_app();
        let stage = usd_bevy::LiveStage::new(
            openusd::usd::Stage::builder()
                .in_memory("retained-stage.usda")
                .expect("test stage"),
        );
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        clock.reset_for_stage(Some(stage.stage_identity()));
        clock.end_time_code = 48.0;
        clock.playback_readiness = TimelinePlaybackReadiness::CanonicalReady;
        app.world_mut().insert_non_send(stage);
        app.world_mut()
            .insert_resource(crate::viewport::stage::StageActivationInputLock {
                session: SessionId::new("playback-test"),
                request_id: "replace-stage".to_owned(),
            });
        let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
        inbox.send(ViewportCommand::SetPlayback { playing: true });
        inbox.send(ViewportCommand::Seek { seconds: 1.0 });

        app.update();

        let clock = app.world().resource::<UsdStageTime>();
        assert!(!clock.playing);
        assert_eq!(clock.seconds, 0.0);
        let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
        for _ in 0..2 {
            let event = outbox.pop().expect("commands receive correlated rejection");
            assert!(matches!(event.event, ViewportEvent::CommandRejected { .. }));
        }
    }

    #[test]
    fn stale_projection_readiness_rejects_playback_before_clock_refresh() {
        let mut app = command_test_app();
        let stage = usd_bevy::LiveStage::new(
            openusd::usd::Stage::builder()
                .in_memory("unready-projection.usda")
                .expect("test stage"),
        );
        let mut clock = app.world_mut().resource_mut::<UsdStageTime>();
        clock.reset_for_stage(Some(stage.stage_identity()));
        clock.end_time_code = 48.0;
        clock.playback_readiness = TimelinePlaybackReadiness::CanonicalReady;
        app.world_mut().insert_non_send(stage);
        app.init_resource::<usd_bevy::ProgressiveProjectionState>();
        let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
        inbox.send(ViewportCommand::SetPlayback { playing: true });
        inbox.send(ViewportCommand::Seek { seconds: 1.0 });

        app.update();

        let clock = app.world().resource::<UsdStageTime>();
        assert!(!clock.playing);
        assert_eq!(clock.seconds, 0.0);
        let mut outbox = app.world_mut().resource_mut::<ViewportEventOutbox>();
        for _ in 0..2 {
            let event = outbox.pop().expect("unready projection rejects commands");
            assert!(matches!(event.event, ViewportEvent::CommandRejected { .. }));
        }
    }

    #[test]
    fn standard_view_switches_mounted_camera_to_arcball_without_losing_rig_state() {
        let mut app = command_test_app();
        let rig = ArcballCamera {
            focus: Vec3::new(1.0, 2.0, 3.0),
            distance: 7.5,
            zoom_target: 7.5,
            ..Default::default()
        };
        let mut transform = Transform::default();
        crate::viewport::navigation::camera::apply_rig(&rig, &mut transform);
        let entity = app
            .world_mut()
            .spawn((
                Camera3d::default(),
                Camera {
                    viewport: Some(bevy::camera::Viewport {
                        physical_size: UVec2::new(1280, 720),
                        ..default()
                    }),
                    ..default()
                },
                transform,
                rig.clone(),
                bevy::camera_controller::pan_orbit_camera::controller::component::PanOrbitCamera::default(),
            ))
            .id();
        let projection = app.world().get::<Projection>(entity).unwrap().clone();
        let transform = *app.world().get::<Transform>(entity).unwrap();
        let scope = crate::viewport::navigation::camera::CameraScope {
            entity,
            stage_generation: 0,
        };
        app.world_mut()
            .resource_mut::<CameraProjectionMemory>()
            .suspend(scope, &projection, &transform, &rig)
            .unwrap();
        *app.world_mut().resource_mut::<CameraMount>() = CameraMount::Mounted {
            prim_path: "/World/Camera".to_owned(),
        };
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetStandardView {
                view: StandardView::Top,
            },
        );

        app.update();

        assert!(matches!(
            app.world().resource::<CameraMount>(),
            CameraMount::Arcball
        ));
        let fly_to = app.world().resource::<FlyTo>();
        assert_eq!(fly_to.target_focus, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(fly_to.target_distance, 7.5);
        assert_eq!(fly_to.target_elevation, Some(core::f32::consts::FRAC_PI_2));
        let events: Vec<_> =
            std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
                .collect();
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events[0].event,
            ViewportEvent::CameraOrientationChanged { .. }
        ));
        assert_eq!(events[1].request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            events[1].event,
            ViewportEvent::CameraSourceChanged {
                source: CameraSource::Arcball
            }
        ));
        assert_eq!(events[2].request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            events[2].event,
            ViewportEvent::CameraStandardViewStarted {
                view: StandardView::Top
            }
        ));
    }

    #[test]
    fn grid_origin_command_updates_presentation_state_and_event() {
        let mut app = command_test_app();
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetGroundGridOrigin {
                origin: GroundGridOrigin::WorldOrigin,
            },
        );

        app.update();

        assert_eq!(
            app.world().resource::<DisplayToggles>().ground_grid_origin,
            GroundGridOrigin::WorldOrigin
        );
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("grid-origin command publishes a presentation event");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::PresentationChanged { presentation } = event.event else {
            panic!("expected presentation change");
        };
        assert_eq!(
            presentation.ground_grid_origin,
            GroundGridOrigin::WorldOrigin
        );
    }

    #[test]
    fn snapshot_contains_only_logical_viewport_state() {
        let mut app = command_test_app();
        let request_id = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::RequestSnapshot);

        app.update();

        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("snapshot command must emit a response");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::Snapshot { state } = event.event else {
            panic!("expected a snapshot event");
        };
        assert_eq!(state.stage.display_name, "fixtures/spinner.usda");
        assert!(state.scene.prims.is_empty());
        assert!(state.selection.targets.is_empty());
        assert!(state.selection.primary.is_none());
    }

    #[test]
    fn explicit_catalogue_request_replays_the_current_catalogue_with_correlation() {
        let mut app = command_test_app();
        let catalogue = BimClassificationFieldCatalogue {
            semantic_revision: 17,
            fields: vec![BimClassificationFieldDescriptor::new(
                BimFieldKey::property("BIM:Instance:Longueur"),
                "Longueur",
                BimPropertyScope::Instance,
            )],
        };
        app.world_mut()
            .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
            .replace(catalogue.clone());
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::RequestBimClassificationFieldCatalogue {
                known_revision: Some(0),
            },
        );

        app.update();

        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("catalogue request must emit a response");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        assert_eq!(
            event.event,
            ViewportEvent::BimClassificationFieldCatalogueChanged { catalogue }
        );
    }

    #[test]
    fn catalogue_request_is_suppressed_while_unready_and_replays_once_populated() {
        let mut app = catalogue_replay_test_app();
        let snapshot_req = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::RequestSnapshot);
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::RequestBimClassificationFieldCatalogue {
                known_revision: Some(0),
            },
        );

        app.update();

        let tick1_events: Vec<_> =
            std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
                .collect();
        assert_eq!(
            tick1_events.len(),
            1,
            "only the snapshot should be emitted while the catalogue is unready"
        );
        assert_eq!(
            tick1_events[0].request_id.as_deref(),
            Some(snapshot_req.as_str())
        );
        assert!(matches!(
            tick1_events[0].event,
            ViewportEvent::Snapshot { .. }
        ));

        let catalogue = BimClassificationFieldCatalogue {
            semantic_revision: 0,
            fields: vec![BimClassificationFieldDescriptor::new(
                BimFieldKey::Category,
                "Category",
                BimPropertyScope::Instance,
            )],
        };
        app.world_mut()
            .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
            .replace(catalogue.clone());

        // Populate without sending a second command; the original deferred request must auto-replay.
        app.update();

        let tick2_events: Vec<_> =
            std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
                .collect();
        assert_eq!(
            tick2_events.len(),
            1,
            "only the explicit deferred catalogue request should replay, not RequestSnapshot"
        );
        assert_eq!(
            tick2_events[0].request_id.as_deref(),
            Some(request_id.as_str()),
            "replayed catalogue must preserve the original unready request_id"
        );
        assert_eq!(
            tick2_events[0].event,
            ViewportEvent::BimClassificationFieldCatalogueChanged { catalogue }
        );

        app.world_mut()
            .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
            .clear();
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::RequestBimClassificationFieldCatalogue {
                known_revision: Some(0),
            },
        );

        app.update();

        assert!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .is_none(),
            "cleared catalogue must suppress replies again until repopulated"
        );
    }

    #[test]
    fn deferred_catalogue_requests_deduplicate_per_origin_and_replay_empty_ready_catalogue() {
        let mut app = catalogue_replay_test_app();
        let remote_a = SessionId::new("remote-a");
        let remote_b = SessionId::new("remote-b");

        let (_local_first, local_latest, _remote_first, remote_latest) = {
            let mut inbox = app.world_mut().resource_mut::<ViewportCommandInbox>();
            let local_first = inbox.send(ViewportCommand::RequestBimClassificationFieldCatalogue {
                known_revision: Some(0),
            });
            let local_latest =
                inbox.send(ViewportCommand::RequestBimClassificationFieldCatalogue {
                    known_revision: Some(0),
                });
            let remote_first = inbox.send_for_origin(
                CommandOrigin::Controller(remote_a.clone()),
                ViewportCommand::RequestBimClassificationFieldCatalogue {
                    known_revision: Some(0),
                },
            );
            let remote_latest = inbox.send_for_origin(
                CommandOrigin::Controller(remote_a.clone()),
                ViewportCommand::RequestBimClassificationFieldCatalogue {
                    known_revision: Some(0),
                },
            );
            (local_first, local_latest, remote_first, remote_latest)
        };

        app.update();
        assert!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .is_none(),
            "unready catalogue must hold deferred requests without premature replies"
        );

        let empty_catalogue = BimClassificationFieldCatalogue {
            semantic_revision: 0,
            fields: Vec::new(),
        };
        app.world_mut()
            .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
            .replace(empty_catalogue.clone());

        app.update();

        let events: Vec<_> =
            std::iter::from_fn(|| app.world_mut().resource_mut::<ViewportEventOutbox>().pop())
                .collect();
        assert_eq!(
            events.len(),
            2,
            "deduplication must retain only the latest deferred request per origin"
        );
        assert_eq!(
            events[0].request_id.as_deref(),
            Some(local_latest.as_str()),
            "local origin must replay only its newest request_id"
        );
        assert!(events[0].admits_delivery_to(&remote_a));
        assert!(events[0].admits_delivery_to(&remote_b));
        assert_eq!(
            events[0].event,
            ViewportEvent::BimClassificationFieldCatalogueChanged {
                catalogue: empty_catalogue.clone(),
            }
        );

        assert_eq!(
            events[1].request_id.as_deref(),
            Some(remote_latest.as_str()),
            "remote origin must replay only its newest request_id"
        );
        assert!(
            events[1].admits_delivery_to(&remote_a),
            "remote replay must remain deliverable to the requesting session"
        );
        assert!(
            !events[1].admits_delivery_to(&remote_b),
            "remote replay must be scoped strictly to the requesting session"
        );
        assert_eq!(
            events[1].event,
            ViewportEvent::BimClassificationFieldCatalogueChanged {
                catalogue: empty_catalogue,
            }
        );
    }

    #[test]
    fn deferred_catalogue_request_is_discarded_on_generation_bump_and_stage_reset() {
        let mut app = catalogue_replay_test_app();
        app.world_mut()
            .resource_mut::<StageInfo>()
            .activation_generation = 1;
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::RequestBimClassificationFieldCatalogue {
                known_revision: Some(0),
            },
        );
        app.update();
        assert!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .is_none()
        );

        // Activation generation bump must discard requests queued for the previous stage.
        app.world_mut()
            .resource_mut::<StageInfo>()
            .activation_generation = 2;
        let stage2_catalogue = BimClassificationFieldCatalogue {
            semantic_revision: 0,
            fields: vec![BimClassificationFieldDescriptor::new(
                BimFieldKey::Type,
                "Type",
                BimPropertyScope::Type,
            )],
        };
        app.world_mut()
            .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
            .replace(stage2_catalogue.clone());
        app.update();
        assert!(
            app.world_mut()
                .resource_mut::<ViewportEventOutbox>()
                .pop()
                .is_none(),
            "stale deferred request from generation 1 must never receive generation 2 catalogue"
        );

        // Same-generation stage resets (derived and source-derived) must also clear pending requests.
        let hooks = product_stage_lifecycle_hooks();
        for reset_hook in [hooks.on_reset_derived, hooks.on_reset_source_derived] {
            app.world_mut()
                .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
                .clear();
            app.world_mut()
                .resource_mut::<StageInfo>()
                .activation_generation = 0;
            app.world_mut().resource_mut::<ViewportCommandInbox>().send(
                ViewportCommand::RequestBimClassificationFieldCatalogue {
                    known_revision: Some(0),
                },
            );
            app.update();
            assert!(
                app.world_mut()
                    .resource_mut::<ViewportEventOutbox>()
                    .pop()
                    .is_none()
            );

            reset_hook(app.world_mut(), 0);
            app.world_mut()
                .resource_mut::<crate::bim::BimClassificationFieldCatalogueState>()
                .replace(stage2_catalogue.clone());
            app.update();
            assert!(
                app.world_mut()
                    .resource_mut::<ViewportEventOutbox>()
                    .pop()
                    .is_none(),
                "stage lifecycle reset must clear same-generation deferred catalogue requests"
            );
        }
    }

    #[test]
    fn editor_commands_author_the_live_stage_and_publish_correlation() {
        let mut app = command_test_app();
        let stage = openusd::usd::Stage::builder()
            .in_memory("bridge_editor_test.usda")
            .unwrap();
        stage
            .define_prim("/World")
            .unwrap()
            .set_type_name("Xform")
            .unwrap();
        app.world_mut()
            .insert_non_send(usd_bevy::LiveStage::new(stage));

        let define_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::DefinePrim {
                path: "/World/Box".to_owned(),
                type_name: "Cube".to_owned(),
            },
        );
        app.update();

        let define_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("define should publish an event");
        assert_eq!(
            define_event.request_id.as_deref(),
            Some(define_request.as_str())
        );
        assert!(matches!(
            define_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::DefinePrim,
                ..
            }
        ));

        let attribute_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetAttribute {
                prim_path: "/World/Box".to_owned(),
                name: "size".to_owned(),
                type_name: "double".to_owned(),
                value: serde_json::json!(2.5),
            },
        );
        app.update();
        let attribute_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("attribute should publish an event");
        assert_eq!(
            attribute_event.request_id.as_deref(),
            Some(attribute_request.as_str())
        );
        assert!(matches!(
            attribute_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::SetAttribute,
                ..
            }
        ));

        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        assert!(usd_bevy::authoring::prim_exists(&live.stage, "/World/Box"));
        let value = live
            .stage
            .prim(openusd::sdf::path("/World/Box").unwrap())
            .unwrap()
            .attribute("size")
            .get::<openusd::vt::Value>()
            .unwrap();
        assert!(matches!(
            value,
            Some(openusd::vt::Value::Double(v)) if (v - 2.5).abs() < f64::EPSILON
        ));

        let undo_request = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::UndoEditor);
        app.update();
        let undo_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("undo should publish an event");
        assert_eq!(
            undo_event.request_id.as_deref(),
            Some(undo_request.as_str())
        );
        assert!(matches!(
            undo_event.event,
            ViewportEvent::EditorCommandCompleted {
                operation: EditorOperation::Undo,
                ..
            }
        ));
        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        let size = live.stage.prim("/World/Box").unwrap().attribute("size");
        assert!(!matches!(size.get::<openusd::vt::Value>().unwrap(),
            Some(openusd::vt::Value::Double(v)) if (v - 2.5).abs() < f64::EPSILON));
    }

    #[test]
    fn mounting_authored_camera_cancels_active_fly_to_including_ortho_scale() {
        let mut app = command_test_app();
        let rig = ArcballCamera::default();
        let mut transform = Transform::default();
        crate::viewport::navigation::camera::apply_rig(&rig, &mut transform);
        app.world_mut().spawn((
            Camera3d::default(),
            transform,
            rig,
            bevy::camera_controller::pan_orbit_camera::controller::component::PanOrbitCamera::default(),
        ));
        *app.world_mut().resource_mut::<FlyTo>() = FlyTo {
            start_focus: Vec3::ZERO,
            start_distance: 10.0,
            target_focus: Vec3::new(5.0, 0.0, 0.0),
            target_distance: 2.0,
            start_ortho_scale: Some(1.0),
            target_ortho_scale: Some(0.2),
            duration: 0.4,
            remaining: 0.4,
            ..Default::default()
        };

        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetCameraSource {
                source: CameraSource::Authored {
                    prim_path: "/World/ShotCam".to_owned(),
                },
            },
        );
        app.update();

        assert!(matches!(
            app.world().resource::<CameraMount>(),
            CameraMount::Mounted { prim_path } if prim_path == "/World/ShotCam"
        ));
        let fly = app.world().resource::<FlyTo>();
        assert_eq!(fly.remaining, 0.0);
        assert_eq!(fly.start_ortho_scale, None);
        assert_eq!(fly.target_ortho_scale, None);
    }
}
