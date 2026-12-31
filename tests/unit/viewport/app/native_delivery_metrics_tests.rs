use super::*;

#[test]
fn native_delivery_metrics_tracks_ack_generations_against_shared_origin() {
    let origin = Instant::now();
    let mut metrics = NativeDeliveryMetrics::with_origin(origin);
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);

    metrics.record_deferred();
    assert_eq!(metrics.snapshot().displayed_ack_generation, None);
    assert_eq!(metrics.snapshot().deferred_frames, 1);

    metrics.record_submitted(7, 2);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.submitted_frames, 1);
    assert_eq!(snapshot.deferred_frames, 1);
    assert_eq!(snapshot.displayed_ack_generation, Some(7));
    assert_eq!(snapshot.displayed_ack_activation, Some(2));
    assert!(
        snapshot
            .first_presented_ack_ms
            .is_some_and(|ms| ms.is_finite() && ms >= 0.0)
    );
}

#[test]
fn pre_update_flush_runs_only_when_live_stage_has_changes_and_avoids_deferred_inflation() {
    use super::super::{
        NativeControl, NativeError, NativeErrorKind, NativeGpuContext, NativeGpuFrame,
        NativeGpuPresenter, NativePresentOutcome, NativeRequest, NativeSurfaceRect,
        NativeViewportConfiguration, StepPresentationContext, StepSurfaceFlush,
        apply_post_update_present_outcome, run_pre_update_flush_step,
    };
    use crate::diagnostics::performance::native_profile::{NativeDiagnosticMode, NativeProfile};
    use crate::viewport::stage::StageInfo;
    use bevy::prelude::*;
    use viewport_protocol::ViewportMetrics;
    use viewport_streaming::RenderServerInterface;

    // Minimal presenter relying on the default no-op `flush_completed` implementation.
    struct DefaultFlushPresenter;
    impl NativeGpuPresenter for DefaultFlushPresenter {
        fn preflight(
            &self,
            _gpu: &NativeGpuContext,
            _config: &NativeViewportConfiguration,
        ) -> Result<(), NativeError> {
            Ok(())
        }
        fn present(
            &mut self,
            _gpu: &NativeGpuContext,
            _frame: &NativeGpuFrame,
            _config: &NativeViewportConfiguration,
        ) -> Result<NativePresentOutcome, NativeError> {
            Ok(NativePresentOutcome::Deferred)
        }
        fn hide(&mut self) -> Result<(), NativeError> {
            Ok(())
        }
    }
    fn assert_presenter_trait<T: NativeGpuPresenter>() {}
    assert_presenter_trait::<DefaultFlushPresenter>();

    struct MockPresenter {
        events: Vec<&'static str>,
        flush_activations: Vec<u64>,
        next_flush: Result<NativePresentOutcome, NativeError>,
        next_present: Result<NativePresentOutcome, NativeError>,
        hide_calls: usize,
    }
    impl MockPresenter {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                flush_activations: Vec::new(),
                next_flush: Ok(NativePresentOutcome::Submitted),
                next_present: Ok(NativePresentOutcome::Deferred),
                hide_calls: 0,
            }
        }

        fn flush_completed_step(
            &mut self,
            activation: u64,
        ) -> Result<NativePresentOutcome, NativeError> {
            self.events.push("flush_completed");
            self.flush_activations.push(activation);
            std::mem::replace(&mut self.next_flush, Ok(NativePresentOutcome::Deferred))
        }

        fn present_step(&mut self) -> Result<NativePresentOutcome, NativeError> {
            self.events.push("present");
            std::mem::replace(&mut self.next_present, Ok(NativePresentOutcome::Deferred))
        }

        fn hide_step(&mut self) -> Result<(), NativeError> {
            self.events.push("hide");
            self.hide_calls += 1;
            Ok(())
        }
    }
    impl NativeGpuPresenter for MockPresenter {
        fn preflight(
            &self,
            _gpu: &NativeGpuContext,
            _config: &NativeViewportConfiguration,
        ) -> Result<(), NativeError> {
            Ok(())
        }
        fn present(
            &mut self,
            _gpu: &NativeGpuContext,
            _frame: &NativeGpuFrame,
            _config: &NativeViewportConfiguration,
        ) -> Result<NativePresentOutcome, NativeError> {
            self.present_step()
        }
        fn flush_completed(
            &mut self,
            _gpu: &NativeGpuContext,
            _config: &NativeViewportConfiguration,
            activation: u64,
        ) -> Result<NativePresentOutcome, NativeError> {
            self.flush_completed_step(activation)
        }
        fn hide(&mut self) -> Result<(), NativeError> {
            self.hide_step()
        }
    }
    impl StepSurfaceFlush for MockPresenter {
        fn flush_completed(
            &mut self,
            _config: &NativeViewportConfiguration,
            activation: u64,
        ) -> Result<NativePresentOutcome, NativeError> {
            self.flush_completed_step(activation)
        }

        fn hide_surface(&mut self) -> Result<(), NativeError> {
            self.hide_step()
        }
    }
    assert_presenter_trait::<MockPresenter>();

    let (control, _bus, session) =
        NativeControl::open_for_authority_test_on(RenderServerInterface::default());
    let mut config = NativeViewportConfiguration {
        metrics: ViewportMetrics::default(),
        surface: Some(NativeSurfaceRect {
            left: 0,
            top: 0,
            width: 1280,
            height: 720,
        }),
        vsync: true,
    };
    config.metrics.generation = 2;
    control
        .dispatch(NativeRequest::Configure {
            session,
            configuration: config.clone(),
        })
        .expect("configure native viewport");
    assert!(control.queue_configuration(&config).expect("queue config"));
    assert!(control.presented(&config));

    let usda = r#"#usda 1.0
(
    defaultPrim = "World"
    upAxis = "Y"
)
def Xform "World" {
    def Xform "Node" {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;
    let stage = usd_bevy::snippet::UsdSnippet::new(usda)
        .open_stage()
        .expect("stage opens");
    let mut app = App::new();
    app.add_plugins((usd_bevy::UsdPlugin, usd_bevy::LiveStagePlugin))
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .insert_resource(NativeDeliveryMetrics::with_origin(Instant::now()))
        .insert_resource(StageInfo {
            activation_generation: 3,
            ..Default::default()
        });
    app.world_mut()
        .insert_non_send(usd_bevy::LiveStage::new(stage));
    app.update();
    assert!(
        !app.world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage")
            .has_changes(),
        "settled stage must start idle with has_changes() == false"
    );

    let mut presenter = MockPresenter::new();
    let mut last_presented_activation = Some(3);
    let mut preflight_generation = Some(config.metrics.generation);
    let mut profile = NativeProfile::new("test", NativeDiagnosticMode::Full);

    // 1. Steady-state idle frame (`has_changes() == false`): flush_completed MUST NOT run,
    //    and a post-update Deferred counts normally.
    presenter.next_flush = Ok(NativePresentOutcome::Submitted);
    presenter.next_present = Ok(NativePresentOutcome::Deferred);
    let idle_flush = run_pre_update_flush_step(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        true,
        false,
        &mut presenter,
    )
    .expect("idle pre-update flush gate succeeds");
    assert!(!idle_flush.flushed);
    assert!(
        presenter.events.is_empty(),
        "flush_completed must never run on steady-state idle frames"
    );
    presenter.events.push("app_update");
    app.update();
    let outcome = presenter.present_step();
    apply_post_update_present_outcome(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        3,
        idle_flush,
        outcome,
        || presenter.hide_step(),
    )
    .expect("idle post-update deferred succeeds");
    assert_eq!(presenter.events, vec!["app_update", "present"]);
    assert_eq!(
        app.world()
            .resource::<NativeDeliveryMetrics>()
            .snapshot()
            .deferred_frames,
        1
    );
    assert_eq!(presenter.hide_calls, 0);

    // 2. Live edit frame (`has_changes() == true`): flush_completed runs BEFORE app.update(),
    //    and a post-update Deferred on that same step must NOT inflate deferred_frames or hide.
    presenter.events.clear();
    presenter.next_flush = Ok(NativePresentOutcome::Submitted);
    presenter.next_present = Ok(NativePresentOutcome::Deferred);
    let moved = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(4.0, 5.0, 6.0)).to_cols_array(),
    );
    {
        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Node", &moved)
            .expect("author transform edit");
        assert!(live.has_changes(), "authored edit must set has_changes()");
    }
    let edit_flush = run_pre_update_flush_step(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        true,
        false,
        &mut presenter,
    )
    .expect("edit pre-update flush succeeds");
    assert!(edit_flush.flushed);
    assert_eq!(edit_flush.activation, 3);
    assert_eq!(presenter.flush_activations, vec![3]);
    assert_eq!(
        app.world()
            .resource::<NativeDeliveryMetrics>()
            .snapshot()
            .submitted_frames,
        1
    );
    presenter.events.push("app_update");
    app.update();
    let post_outcome = presenter.present_step();
    apply_post_update_present_outcome(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        3,
        edit_flush,
        post_outcome,
        || presenter.hide_step(),
    )
    .expect("post-update deferred after flush succeeds");
    assert_eq!(
        presenter.events,
        vec!["flush_completed", "app_update", "present"],
        "flush_completed must execute strictly before app.update()"
    );
    let snapshot = app.world().resource::<NativeDeliveryMetrics>().snapshot();
    assert_eq!(snapshot.submitted_frames, 1);
    assert_eq!(
        snapshot.deferred_frames, 1,
        "post-update Deferred after pre-update flush must not inflate deferred_frames"
    );
    assert_eq!(presenter.hide_calls, 0);
    assert_eq!(last_presented_activation, Some(3));

    // 3. Mid-update activation switch after pre-update flush: post-update Deferred for the
    //    new activation must still count as deferred and hide the stale surface.
    presenter.events.clear();
    presenter.next_flush = Ok(NativePresentOutcome::Submitted);
    presenter.next_present = Ok(NativePresentOutcome::Deferred);
    let moved_2 = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(-3.0, 8.0, 1.0)).to_cols_array(),
    );
    {
        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Node", &moved_2)
            .expect("author second transform edit");
        assert!(live.has_changes());
    }
    let switch_flush = run_pre_update_flush_step(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        true,
        false,
        &mut presenter,
    )
    .expect("pre-switch flush succeeds");
    assert!(switch_flush.flushed);
    app.update();
    app.world_mut()
        .resource_mut::<StageInfo>()
        .activation_generation = 4;
    let switch_outcome = presenter.present_step();
    apply_post_update_present_outcome(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        4,
        switch_flush,
        switch_outcome,
        || presenter.hide_step(),
    )
    .expect("post-switch deferred hides stale activation");
    assert_eq!(
        app.world()
            .resource::<NativeDeliveryMetrics>()
            .snapshot()
            .deferred_frames,
        2
    );
    assert_eq!(presenter.hide_calls, 1);
    assert_eq!(last_presented_activation, None);

    // 4. Error handling: non-terminal and terminal flush errors are never swallowed.
    last_presented_activation = Some(4);
    preflight_generation = Some(config.metrics.generation);
    assert!(control.presented(&config));
    let moved_3 = openusd::gf::Mat4d(
        bevy::math::DMat4::from_translation(bevy::math::DVec3::new(9.0, -4.0, 2.0)).to_cols_array(),
    );
    {
        let live = app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .expect("live stage");
        usd_bevy::live::author_transform_matrix(&live.stage, "/World/Node", &moved_3)
            .expect("author edit for error test");
        assert!(live.has_changes());
    }
    presenter.next_flush = Err(NativeError::new(
        NativeErrorKind::Presentation,
        "transient swapchain failure",
    ));
    let failed_flush = run_pre_update_flush_step(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        true,
        false,
        &mut presenter,
    )
    .expect("non-terminal flush error marks surface failed for recovery");
    assert!(!failed_flush.flushed);
    assert!(!failed_flush.prepared);
    assert_eq!(preflight_generation, None);
    assert_eq!(last_presented_activation, None);
    assert_eq!(presenter.hide_calls, 2);

    // Terminal device loss propagates immediately.
    last_presented_activation = Some(4);
    preflight_generation = Some(config.metrics.generation);
    presenter.next_flush = Err(NativeError::new(
        NativeErrorKind::TerminalDeviceLoss,
        "device removed during flush",
    ));
    let terminal = run_pre_update_flush_step(
        StepPresentationContext {
            world: app.world_mut(),
            control: &control,
            config: &config,
            diagnostic_mode: NativeDiagnosticMode::Full,
            last_presented_activation: &mut last_presented_activation,
            preflight_generation: &mut preflight_generation,
            profile: &mut profile,
        },
        true,
        false,
        &mut presenter,
    )
    .expect_err("terminal device loss must propagate");
    assert_eq!(terminal.kind(), NativeErrorKind::TerminalDeviceLoss);
    assert_eq!(preflight_generation, None);
}
