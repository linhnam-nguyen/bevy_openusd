#[cfg(test)]
mod tests {
    use bevy::prelude::*;
    use viewport_protocol::*;

    use crate::animation::UsdStageTime;
    use crate::api::bridge::ViewerSettingsState;
    use crate::api::bridge::commands::{apply_pending_renderer_cadence, apply_viewport_commands};
    use crate::api::bridge::state::{EditorHistories, RuntimeMutationCoordinator};
    use crate::api::{ViewportCommandInbox, ViewportEventOutbox, ViewportTreeCommandInbox};
    use crate::app::cadence::RendererCadence;
    use crate::physics::PhysicsActive;
    use crate::viewport::navigation::camera::{CameraMount, CameraOrientationState, FlyTo};
    use crate::viewport::rendering::sampling::{
        DlssCameraActivation, DlssCapability, SamplingCoordinatorState,
    };
    use crate::viewport::rendering::scene::SceneAnchorIndex;
    use crate::viewport::rendering::scene::visualization::DisplayToggles;
    use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets, SolariCapability};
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
    fn renderer_configuration_applies_and_preserves_command_correlation() {
        let mut app = command_test_app();
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: RendererConfiguration::default(),
            },
        );

        app.update();

        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("renderer configuration must publish a response");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::PresentationChanged { presentation } = event.event else {
            panic!("renderer configuration should publish an authoritative presentation event");
        };
        assert_eq!(presentation.renderer, RendererConfiguration::default());
    }

    #[test]
    fn uniform_color_renderer_configuration_is_accepted_for_b2() {
        let mut app = command_test_app();
        let configuration = RendererConfiguration {
            render_mode: RenderMode::UniformColor,
            ..Default::default()
        };
        let request_id = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SetRendererConfiguration { configuration });

        app.update();

        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            configuration
        );
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("uniform renderer configuration must publish a response");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::PresentationChanged { presentation } = event.event else {
            panic!("uniform renderer configuration should publish a presentation event");
        };
        assert_eq!(presentation.renderer.render_mode, RenderMode::UniformColor);
    }

    #[test]
    fn ray_traced_renderer_configuration_rejects_without_supported_solari() {
        let mut app = command_test_app();
        app.init_resource::<SolariCapability>();
        let before = app.world().resource::<DisplayToggles>().renderer;
        let request_id = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: RendererConfiguration {
                    render_mode: RenderMode::RayTraced,
                    ..Default::default()
                },
            },
        );

        app.update();

        assert_eq!(app.world().resource::<DisplayToggles>().renderer, before);
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("unsupported ray traced configuration must publish a rejection");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        assert!(matches!(
            event.event,
            ViewportEvent::CommandRejected { reason, .. }
                if reason.contains("unsupported")
        ));
    }

    #[test]
    fn renderer_fps_event_is_published_only_after_cadence_application() {
        let mut app = command_test_app();
        app.insert_resource(RendererCadence::new(Some(60)))
            .add_systems(
                Update,
                apply_pending_renderer_cadence.after(apply_viewport_commands),
            );
        let configuration = RendererConfiguration {
            preferred_fps: Some(120),
            ..Default::default()
        };
        let request_id = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SetRendererConfiguration { configuration });

        app.update();

        let cadence = app.world().resource::<RendererCadence>();
        assert_eq!(cadence.effective_renderer_target_fps(), Some(120));
        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            configuration
        );
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("applied FPS must publish a presentation event");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        let ViewportEvent::PresentationChanged { presentation } = event.event else {
            panic!("FPS application must publish a presentation event");
        };
        assert_eq!(presentation.renderer.preferred_fps, Some(120));
    }

    #[test]
    fn renderer_configuration_keeps_edges_independent_from_render_mode() {
        let mut app = command_test_app();
        let shaded_edges = RendererConfiguration {
            edges: true,
            render_mode: RenderMode::Shaded,
            ..Default::default()
        };
        let first_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: shaded_edges,
            },
        );
        app.update();

        let first_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("shaded edge configuration should publish a response");
        assert_eq!(
            first_event.request_id.as_deref(),
            Some(first_request.as_str())
        );
        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            shaded_edges
        );

        let wireframe_edges = RendererConfiguration {
            render_mode: RenderMode::Wireframe,
            ..shaded_edges
        };
        let second_request = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: wireframe_edges,
            },
        );
        app.update();

        let second_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("wireframe configuration should publish a response");
        assert_eq!(
            second_event.request_id.as_deref(),
            Some(second_request.as_str())
        );
        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            wireframe_edges
        );
        assert!(wireframe_edges.edges);
    }

    #[test]
    fn repeated_renderer_configuration_is_idempotent() {
        let mut app = command_test_app();
        let configuration = RendererConfiguration {
            grid: false,
            shadows: false,
            edges: true,
            render_mode: RenderMode::Wireframe,
            preferred_fps: Some(120),
            ..Default::default()
        };

        let first_request = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SetRendererConfiguration { configuration });
        app.update();
        let first_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("first renderer configuration should publish a response");
        assert_eq!(
            first_event.request_id.as_deref(),
            Some(first_request.as_str())
        );
        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            configuration
        );

        let second_request = app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(ViewportCommand::SetRendererConfiguration { configuration });
        app.update();
        let second_event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("repeated renderer configuration should publish a response");
        assert_eq!(
            second_event.request_id.as_deref(),
            Some(second_request.as_str())
        );
        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            configuration
        );
    }

    #[test]
    fn renderer_command_reaches_the_real_webrtc_gateway_boundary() {
        let mut app = command_test_app();
        let interface = crate::api::RenderServerInterface::default();
        app.insert_resource(interface.clone());
        app.add_systems(
            PreUpdate,
            crate::transport::webrtc::drain_remote_commands.before(apply_viewport_commands),
        );
        app.add_systems(
            PostUpdate,
            crate::transport::webrtc::publish_authoritative_events.after(apply_viewport_commands),
        );

        interface
            .submit_trusted_local_viewport_command(ViewportCommandEnvelope::new(
                "test-renderer-1",
                ViewportCommand::SetRendererConfiguration {
                    configuration: RendererConfiguration {
                        grid: false,
                        ..Default::default()
                    },
                },
            ))
            .expect("must submit");

        app.update();

        assert!(!app.world().resource::<DisplayToggles>().renderer.grid);
        let event = interface
            .pop_viewport_event()
            .expect("server must publish authoritative renderer state");
        assert_eq!(event.request_id.as_deref(), Some("test-renderer-1"));
        assert!(matches!(
            event.event,
            ViewportEvent::PresentationChanged { presentation } if !presentation.renderer.grid
        ));
    }

    #[test]
    fn pending_stream_fps_survives_a_same_frame_renderer_command() {
        let mut app = command_test_app();
        app.insert_resource(RendererCadence::new(Some(60)))
            .add_systems(
                Update,
                apply_pending_renderer_cadence.after(apply_viewport_commands),
            );
        app.world_mut()
            .resource_mut::<RendererCadence>()
            .request_stream(Some(120), 2);
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: RendererConfiguration::default(),
            },
        );

        app.update();

        assert_eq!(
            app.world()
                .resource::<RendererCadence>()
                .effective_renderer_target_fps(),
            Some(120)
        );
    }

    #[test]
    fn renderer_configuration_propagates_feature_edges_and_adaptive_quality_to_governor() {
        use std::time::{Duration, Instant};

        use crate::diagnostics::performance::{RendererCounters, collect_renderer_counters_system};
        use crate::viewport::rendering::governor::{
            AdaptiveQualityDirectives, FrameSampleCondition, GovernorFrameSample,
            ViewQualityGovernor,
        };

        let mut app = command_test_app();
        app.init_resource::<RendererCounters>()
            .init_resource::<ViewQualityGovernor>()
            .add_systems(Last, collect_renderer_counters_system);

        // Invalid crease angle must reject cleanly without modifying DisplayToggles.
        let bad_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: RendererConfiguration {
                    feature_edges: true,
                    feature_edge_crease_angle_deg: 0,
                    ..Default::default()
                },
            },
        );
        app.update();
        let rejected = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("invalid crease angle must publish rejection");
        assert_eq!(rejected.request_id.as_deref(), Some(bad_req.as_str()));
        assert!(matches!(
            rejected.event,
            ViewportEvent::CommandRejected { .. }
        ));
        assert!(
            !app.world()
                .resource::<DisplayToggles>()
                .renderer
                .feature_edges
        );

        // Valid Adaptive + Feature edges command updates DisplayToggles, publishes
        // PresentationChanged, and syncs ViewQualityGovernor via collect_renderer_counters_system.
        let adaptive_config = RendererConfiguration {
            feature_edges: true,
            feature_edge_crease_angle_deg: 45,
            quality_policy: QualityPolicy::Adaptive,
            quality_floor: QualityFloor::High,
            ..Default::default()
        };
        let adaptive_req = app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: adaptive_config,
            },
        );
        app.update();

        assert_eq!(
            app.world().resource::<DisplayToggles>().renderer,
            adaptive_config
        );
        let event = app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("valid configuration must publish PresentationChanged");
        assert_eq!(event.request_id.as_deref(), Some(adaptive_req.as_str()));
        let ViewportEvent::PresentationChanged { presentation } = event.event else {
            panic!("expected PresentationChanged event");
        };
        assert_eq!(presentation.renderer, adaptive_config);

        // Drive slow frames directly on the governor after collect_renderer_counters_system
        // synced Adaptive + High floor: directives scale down to High tier.
        let mut now = Instant::now();
        let slow_sample = GovernorFrameSample {
            epoch: app.world().resource::<ViewQualityGovernor>().epoch(),
            target_frame_ms: 16.666,
            cpu_duration_ms: 35.0,
            gpu_duration_ms: None,
            gpu_timing_available: false,
            upload_duration_ms: None,
            submitted_draw_batches: Some(200),
            submitted_triangles: Some(100_000),
            draw_counters_complete: true,
            includes_gpu_indirect_culling: false,
            condition: FrameSampleCondition::SteadyState,
        };
        {
            let mut governor = app.world_mut().resource_mut::<ViewQualityGovernor>();
            for _ in 0..18 {
                let _ = governor.observe(slow_sample, now);
                now += Duration::from_millis(60);
            }
        }
        let high_floor_directives = app.world().resource::<ViewQualityGovernor>().directives();
        assert!(
            high_floor_directives.edge_budget_scale < 1.0,
            "Adaptive policy synced from SetRendererConfiguration must allow governor scaling"
        );

        // Lowering quality_floor via SetRendererConfiguration to Low lets the governor step further.
        let low_floor_config = RendererConfiguration {
            quality_floor: QualityFloor::Low,
            ..adaptive_config
        };
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: low_floor_config,
            },
        );
        app.update();
        {
            let mut governor = app.world_mut().resource_mut::<ViewQualityGovernor>();
            for _ in 0..24 {
                let _ = governor.observe(slow_sample, now);
                now += Duration::from_millis(60);
            }
        }
        let low_floor_directives = app.world().resource::<ViewQualityGovernor>().directives();
        assert!(
            low_floor_directives.edge_budget_scale < high_floor_directives.edge_budget_scale,
            "lowering quality_floor via command must permit deeper adaptive scaling"
        );

        // Switching back to Fixed immediately restores exact baseline directives via
        // collect_renderer_counters_system.
        let fixed_config = RendererConfiguration {
            quality_policy: QualityPolicy::Fixed,
            ..low_floor_config
        };
        app.world_mut().resource_mut::<ViewportCommandInbox>().send(
            ViewportCommand::SetRendererConfiguration {
                configuration: fixed_config,
            },
        );
        app.update();
        assert_eq!(
            app.world().resource::<ViewQualityGovernor>().directives(),
            AdaptiveQualityDirectives::baseline()
        );
    }
}
