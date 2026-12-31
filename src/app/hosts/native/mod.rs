//! In-process Bevy owner. The UI/IPC endpoint never receives the World or Stage.

mod control;
pub(crate) mod delivery_metrics;
mod error;
pub use error::{NativeError, NativeErrorKind};
mod document_recovery;
mod gpu;
pub mod mode_handoff;
mod retirement;
pub use document_recovery::{DocumentDecision, DocumentRecoveryStatus, DocumentRevision};
mod surface;
#[cfg(windows)]
mod windows_vulkan;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bevy::app::PluginsState;
use bevy::prelude::*;
use viewport_protocol::native::NativeConfigurationPhase;
pub use viewport_protocol::native::NativeViewportConfiguration;

use super::owner::{HostProjectRegistry, RenderOwnerLease};
use crate::api::{RenderServerInterface, ViewportBridgeSet};
use crate::app::cadence::RendererCadence;
use crate::app::composition;
use crate::app::headless::{HeadlessRenderPlugin, OffscreenTarget};
use crate::app::launch_options::LaunchOptions;
use crate::diagnostics::performance::native_profile::{
    NativeBenchmarkOverrides, NativeDiagnosticMode, NativeProfile,
};
use crate::viewport::navigation::input::{HostUiInputCapture, ViewportNavigationInput};
use crate::viewport::rendering::sampling::configure_dlss;
use crate::viewport::stage::{StageActivationInputLock, StageInfo};

pub use control::{NativeControl, NativeReply, NativeRequest};
pub use gpu::{NativeGpuContext, NativeGpuFrame, NativeGpuPresenter, NativePresentOutcome};
pub use surface::NativeSurfacePresenter;
pub use viewport_protocol::SessionId as NativeSessionId;
pub use viewport_protocol::ViewportMetrics;
pub use viewport_protocol::native::{
    NativeHostMode, NativeSurfaceRect, NativeViewportAvailability,
};
#[cfg(windows)]
pub use windows_vulkan::WindowsVulkanDirectCompositionPresenter;
pub type NativeRecoveryRecord = viewport_protocol::native::NativeRecoveryRecord<
    project_protocol::ProjectActivationCommand,
    project_protocol::ProjectActivationReply,
>;
pub type NativeRecoveryAttachment = viewport_protocol::native::NativeRecoveryAttachment<
    project_protocol::ProjectActivationCommand,
    project_protocol::ProjectActivationReply,
>;

/// Set before shared composition so only the Native owner uses GPU completion
/// receipts instead of the remote one-texel readback and encoder cadence.
#[derive(Resource, Clone, Copy)]
pub(crate) struct NativePresentation;

/// Signals that opt-in native performance profiling or diagnostic mode is
/// active so hardware GPU timestamp collection can engage on demand.
#[derive(Resource, Debug, Clone, Copy)]
pub(crate) struct NativeDiagnosticsProfiling;

pub struct NativeHostOptions {
    pub registry_path: PathBuf,
    pub asset_root: PathBuf,
    pub initial_configuration: NativeViewportConfiguration,
}

/// Non-Send Bevy owner. Create, step, and destroy on a single designated thread.
/// A qualified platform factory must be supplied by trusted Rust host code.
/// There is deliberately no command to assert compositor qualification from JS.
struct RendererState {
    presenter: Box<dyn NativeGpuPresenter>,
    app: App,
    control: NativeControl,
    frames: gpu::FrameSlot,
    gpu_context: NativeGpuContext,
    diagnostic_mode: NativeDiagnosticMode,
    last_step_end: Option<Instant>,
    last_profile_generation: Option<u64>,
    observed_publications: u64,
    observed_completion_counts: (u64, u64),
    last_presented_activation: Option<u64>,
    preflight_generation: Option<u64>,
    retired_update_completed: bool,
    unreconciled_shutdown_replies: Vec<NativeReply>,
    profile: NativeProfile,
    _lease: RenderOwnerLease,
    gpu_retired: bool,
    terminal_gpu_failure: Option<String>,
    recovery_document: document_recovery::DocumentRecovery,
}

impl RendererState {
    /// Constructs the shared product graph without starting WebRTC/capture.
    /// The caller must retire any older unpatched remote owner first.
    pub fn start(
        options: NativeHostOptions,
        create_presenter: impl FnOnce(
            &NativeGpuContext,
        ) -> Result<Box<dyn NativeGpuPresenter>, NativeError>,
    ) -> Result<Self, NativeError> {
        let diagnostic_mode = NativeDiagnosticMode::from_environment()
            .map_err(|error| NativeError::new(NativeErrorKind::Initialization, error))?;
        let benchmark = NativeBenchmarkOverrides::from_environment()
            .map_err(|error| NativeError::new(NativeErrorKind::InvalidConfiguration, error))?;
        let config = benchmark.normalize(options.initial_configuration)?;
        let profile = NativeProfile::new("owner", diagnostic_mode);
        let lease = RenderOwnerLease::acquire(&options.registry_path).map_err(|error| {
            if let Err(receipt_error) =
                mode_handoff::record_preownership_failure(mode_handoff::Mode::Native)
            {
                bevy::log::warn!("Cannot record pre-ownership failure: {receipt_error}");
            }
            NativeError::caused_by(
                NativeErrorKind::AdmissionFailed,
                "Acquire workspace renderer ownership",
                error,
            )
        })?;
        let mut app = App::new();
        configure_dlss(&mut app);
        let plugins = DefaultPlugins
            .build()
            .disable::<bevy::winit::WinitPlugin>()
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: bevy::window::ExitCondition::DontExit,
                ..default()
            })
            .set(bevy::asset::AssetPlugin {
                file_path: options.asset_root.to_string_lossy().into_owned(),
                ..default()
            })
            .set(bevy::log::LogPlugin {
                custom_layer: crate::diagnostics::log_capture::loader_log_custom_layer,
                ..default()
            });
        // The production presenter still samples a mutable camera image from
        // the owner thread. Only the render-only isolation run may pipeline
        // until an immutable render-schedule export boundary is integrated.
        let plugins = if diagnostic_mode == NativeDiagnosticMode::RenderOnlyPipelined {
            plugins
        } else {
            plugins.disable::<bevy::render::pipelined_rendering::PipelinedRenderingPlugin>()
        };
        #[cfg(windows)]
        let plugins = plugins.set(bevy::render::RenderPlugin {
            render_creation: bevy::render::settings::WgpuSettings {
                backends: Some(bevy::render::settings::Backends::VULKAN),
                features: bevy::render::settings::WgpuSettings::default().features
                    | bevy::render::settings::WgpuFeatures::VULKAN_EXTERNAL_MEMORY_WIN32,
                ..default()
            }
            .into(),
            ..default()
        });
        app.add_plugins(plugins);
        let session_origin =
            crate::diagnostics::performance::counters::SessionTimingOrigin::default();
        app.insert_resource(NativePresentation)
            .insert_resource(session_origin)
            .insert_resource(delivery_metrics::NativeDeliveryMetrics::with_origin(
                session_origin.instant(),
            ))
            .init_resource::<crate::viewport::rendering::governor::ViewQualityGovernor>()
            .insert_resource(HostProjectRegistry(options.registry_path))
            .init_resource::<HostUiInputCapture>()
            .add_plugins(HeadlessRenderPlugin {
                width: config.metrics.requested_width,
                height: config.metrics.requested_height,
            })
            .insert_resource(ViewportNavigationInput::with_viewport_size(
                config.metrics.requested_width,
                config.metrics.requested_height,
            ))
            .add_systems(
                Update,
                super::resize::apply_stream_configuration.before(ViewportBridgeSet::ApplyCommands),
            );
        if profile.enabled() {
            app.insert_resource(NativeDiagnosticsProfiling);
        }
        let launch = LaunchOptions {
            headless: true,
            idle: true,
            transport: None,
            width: config.metrics.requested_width,
            height: config.metrics.requested_height,
            fps: config
                .metrics
                .preferred_fps
                .unwrap_or(viewport_protocol::stream::MAX_FPS),
            ..Default::default()
        };
        composition::configure_shared_application(&mut app, &launch, "", options.asset_root, false);
        crate::api::install_application_bus(&mut app);
        let bus = app.world().resource::<RenderServerInterface>().shared();
        let control = NativeControl::new_with_benchmark(bus, config.clone(), benchmark);
        app.insert_resource(
            crate::viewport::navigation::interaction::NativeInteractionController(control.clone()),
        );
        let frames = gpu::install(&mut app, profile.enabled())?;
        let started = Instant::now();
        while app.plugins_state() == PluginsState::Adding {
            if started.elapsed() > Duration::from_secs(30) {
                return Err("Native GPU initialization timed out".into());
            }
            bevy::tasks::tick_global_task_pools_on_main_thread();
            std::thread::sleep(Duration::from_millis(1));
        }
        app.finish();
        // PipelinedRenderingPlugin::cleanup transfers RenderApp to its worker.
        // Keep the exact device/queue handles before that transfer. Never ask
        // the main app to retrieve RenderApp again after cleanup.
        let context = gpu::context(&mut app)?;
        app.cleanup();
        // Fail closed on the actual product composition path, not only on
        // the isolated application-bus test fixture.
        if app
            .world()
            .contains_resource::<crate::transport::webrtc::WebRtcTransportState>()
            || app
                .world()
                .contains_resource::<crate::transport::FrameTransportResource>()
        {
            return Err(
                "Native product composition initialized a prohibited media transport".into(),
            );
        }
        if profile.enabled() {
            eprintln!(
                "[native-profile] diagnostic_mode={diagnostic_mode:?} benchmark={benchmark:?} debug_assertions={} adapter={:?} features={:?} limits={:?}",
                cfg!(debug_assertions),
                context.adapter.get_info(),
                context.device.wgpu_device().features(),
                context.device.limits()
            );
        }
        let presenter = create_presenter(&context)?;
        presenter.preflight(&context, &config)?;
        Ok(Self {
            app,
            presenter,
            control,
            frames,
            last_presented_activation: None,
            preflight_generation: None,
            retired_update_completed: false,
            unreconciled_shutdown_replies: Vec::new(),
            gpu_context: context,
            diagnostic_mode,
            last_step_end: None,
            last_profile_generation: None,
            observed_publications: 0,
            observed_completion_counts: (0, 0),
            profile,
            _lease: lease,
            gpu_retired: false,
            terminal_gpu_failure: None,
            recovery_document: document_recovery::DocumentRecovery::default(),
        })
    }

    pub fn control(&self) -> NativeControl {
        self.control.clone()
    }
    pub fn admission_retired(&self) -> bool {
        self.control.is_retired()
    }

    /// Clean shutdown only. Dirty authoring stays admitted so the existing
    /// Save workflow can resolve it; never implicitly discard a loaded stage.
    pub fn try_begin_shutdown(&mut self) -> Result<bool, NativeError> {
        if self.gpu_retired {
            return Ok(true);
        }
        if self.terminal_gpu_failure.is_some() {
            self.advance_terminal_document()?;
            return Ok(self.terminal_document_ready());
        }
        if self.control.is_retired() {
            self.advance_retired_work()?;
            if !self.unreconciled_shutdown_replies.is_empty() || !self.control.retired_and_drained()
            {
                return Ok(false);
            }
        }
        let world = self.app.world();
        if !self.document_recovery_status().is_resolved() {
            return Ok(false);
        }
        if world.contains_resource::<StageActivationInputLock>()
            || !crate::document::stage_project::renderer_authority_released(world)
            || world
                .get_resource::<crate::api::ViewportCommandInbox>()
                .is_some_and(|q| !q.is_empty())
            || world
                .get_resource::<crate::api::ViewportTreeCommandInbox>()
                .is_some_and(|q| !q.is_empty())
            || world
                .get_resource::<crate::api::ViewportEventOutbox>()
                .is_some_and(|q| !q.is_empty())
        {
            return Ok(false);
        }
        let generation = world
            .get_resource::<StageInfo>()
            .map_or(0, |s| s.activation_generation)
            .checked_add(1)
            .ok_or("Native stage generation exhausted")?;
        let handoff = self.pending_mode_handoff()?;
        if let Some(request) = handoff {
            if self.control.is_retired() {
                // A dirty decision already validated and persisted the descriptor
                // under its reversible admission fence. Never recapture after retirement.
                mode_handoff::validate_source_capture(&request).map_err(|error| {
                    NativeError::caused_by(
                        NativeErrorKind::Retirement,
                        "Validate retained workspace",
                        error,
                    )
                })?;
            } else {
                if !self.control.try_begin_document_decision()? {
                    return Ok(false);
                }
                let result = mode_handoff::capture(self.app.world_mut(), &request)
                    .map_err(|error| {
                        NativeError::caused_by(
                            NativeErrorKind::Retirement,
                            "Capture active workspace",
                            error,
                        )
                    })
                    .and_then(|_| self.control.retire_after_document_decision());
                if let Err(error) = result {
                    self.recovery_document.clear_decision();
                    if self.control.finish_document_decision().is_err() {
                        self.control.retire();
                    }
                    return Err(error);
                }
            }
        } else if !self.control.try_retire_if_idle()? {
            return Ok(false);
        }
        if self
            .app
            .world()
            .get_non_send::<usd_bevy::LiveStage>()
            .is_some()
        {
            crate::viewport::stage::clear_active_stage_for_generation(
                self.app.world_mut(),
                generation,
            );
        }
        // A pre-deactivation update is not the final retired owner update.
        self.retired_update_completed = false;
        Ok(true)
    }

    /// Drain owner-only results without losing sequenced events or correlated outcomes.
    /// Correlated replies are retained in `unreconciled_shutdown_replies` until
    /// a trusted host consumer acknowledges them via `reconcile_shutdown_replies`.
    pub fn advance_shutdown(&mut self) -> Result<bool, NativeError> {
        if self.terminal_gpu_failure.is_some() {
            self.advance_terminal_document()?;
            if !self.terminal_document_ready() {
                return Ok(false);
            }
        } else if !self.can_stop() {
            self.advance_retired_work()?;
        }
        self.try_shutdown_gpu()
    }

    /// Progress accepted work before document deactivation, even when the
    /// controller was already retired by an IPC failure. Bound retained batches:
    /// no additional results are removed from the bus until the front batch is acknowledged.
    pub fn advance_retired_work(&mut self) -> Result<(), NativeError> {
        if self.gpu_retired {
            return Ok(());
        }
        if !self.control.is_retired() {
            return Err("Native admission is still open".into());
        }
        if self.terminal_gpu_failure.is_some() {
            return self.advance_terminal_document();
        }
        retirement::advance_retired_owner(self)
    }

    /// Terminal recovery deliberately does not run an ECS or render schedule.
    fn advance_terminal_document(&mut self) -> Result<(), NativeError> {
        crate::document::stage_project::advance_terminal_publication(self.app.world_mut());
        document_recovery::reject_unstarted(self.app.world_mut())?;
        if self.unreconciled_shutdown_replies.is_empty() {
            self.retain_retired_results()?;
        }
        Ok(())
    }

    fn document_recovery_status(&self) -> DocumentRecoveryStatus {
        self.recovery_document.status(
            self.app.world(),
            self.control.idle_for_document_decision()
                && self.unreconciled_shutdown_replies.is_empty(),
        )
    }

    fn resolve_document(
        &mut self,
        decision: DocumentDecision,
        revision: Option<DocumentRevision>,
    ) -> Result<(), NativeError> {
        if self.control.is_retired() {
            // A terminal/irreversibly retired owner must never reopen admission.
            self.control.clear_retired_input_reset()?;
            let drained =
                self.control.retired_and_drained() && self.unreconciled_shutdown_replies.is_empty();
            return self.recovery_document.resolve(
                self.app.world_mut(),
                drained,
                decision,
                revision,
            );
        }
        if matches!(decision, DocumentDecision::Cancel) {
            // Cancel before irreversible retirement preserves the live session.
            self.recovery_document.clear_decision();
            return Ok(());
        }
        if !self.control.try_begin_document_decision()? {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "Accepted work remains; request a fresh document decision",
            ));
        }
        // The owning host holds its Project admission and delivery gates during
        // this synchronous original-World operation. No render schedule runs.
        // Every ordinary error leaves through the temporary-fence release.
        let drained = self.control.idle_for_document_decision()
            && self.unreconciled_shutdown_replies.is_empty();
        // Preflight and persist the source descriptor before resolving a dirty
        // decision. Save changes canonical bytes but not the captured identity
        // or camera/settings; Discard only authorizes the exact revision.
        let result = (|| {
            if let Some(request) = self.pending_mode_handoff()? {
                mode_handoff::capture(self.app.world_mut(), &request).map_err(|error| {
                    NativeError::caused_by(
                        NativeErrorKind::Retirement,
                        "Capture workspace before document decision",
                        error,
                    )
                })?;
            }
            self.recovery_document
                .resolve(self.app.world_mut(), drained, decision, revision)
        })();
        match result {
            Ok(()) => {
                // No admission gap between a successful decision and retirement.
                // Stage clearing still requires the separate shutdown checks.
                if let Err(error) = self.control.retire_after_document_decision() {
                    self.recovery_document.clear_decision();
                    return Err(error);
                }
                Ok(())
            }
            Err(error) => {
                self.recovery_document.clear_decision();
                // Preserve the original Save cause. If the fence cannot be
                // released safely, close admission rather than claim resume.
                if self.control.finish_document_decision().is_err() {
                    self.control.retire();
                }
                Err(error)
            }
        }
    }

    fn pending_mode_handoff(&self) -> Result<Option<mode_handoff::Request>, NativeError> {
        if std::env::var_os("USDHUB_HANDOFF_DIR").is_none() {
            return Ok(None);
        }
        mode_handoff::pending(mode_handoff::Mode::Native).map_err(|error| {
            NativeError::caused_by(NativeErrorKind::Retirement, "Read managed handoff", error)
        })
    }

    fn mode_handoff_quiescent(&self) -> bool {
        mode_handoff::workspace_quiescent(self.app.world())
            && self.control.idle_for_document_decision()
            && self.unreconciled_shutdown_replies.is_empty()
    }

    fn terminal_document_ready(&self) -> bool {
        self.control.is_retired() && self.document_recovery_status().is_resolved()
    }

    fn retain_retired_results(&mut self) -> Result<(), NativeError> {
        let reply = self.control.drain_retired_results()?;
        match &reply {
            NativeReply::Polled {
                events,
                activations,
                ..
            } if !events.is_empty() || !activations.is_empty() => {
                self.unreconciled_shutdown_replies.push(reply);
            }
            NativeReply::Polled { .. } => {}
            _ => return Err("Unexpected retired result reply".into()),
        }
        Ok(())
    }

    /// Number of sequenced result batches retained during shutdown awaiting trusted
    /// host reconciliation.
    pub fn unreconciled_shutdown_reply_count(&self) -> usize {
        self.unreconciled_shutdown_replies.len()
    }

    /// Trusted owner-only reconciliation consumer for correlated replies
    /// retained during shutdown. Each reply is removed only after `consumer`
    /// returns `Ok(true)`; `Ok(false)` is pending. On error, the failing reply and all subsequent replies
    /// remain retained so `can_stop()` stays false.
    pub fn reconcile_shutdown_replies<F>(&mut self, mut consumer: F) -> Result<usize, NativeError>
    where
        F: FnMut(&NativeReply) -> Result<bool, NativeError>,
    {
        let mut reconciled = 0;
        while let Some(reply) = self.unreconciled_shutdown_replies.first() {
            if !consumer(reply)? {
                break;
            }
            let _ = self.unreconciled_shutdown_replies.remove(0);
            reconciled += 1;
        }
        Ok(reconciled)
    }

    /// Attempt platform retirement only after the existing document gate passes.
    pub fn try_shutdown_gpu(&mut self) -> Result<bool, NativeError> {
        if self.gpu_retired {
            return Ok(true);
        }
        if !self.can_stop() {
            return Ok(false);
        }
        let result = if self.terminal_gpu_failure.is_some() {
            self.presenter.try_shutdown_terminal()
        } else {
            self.presenter.try_shutdown()
        };
        let retired = match result {
            Ok(retired) => retired,
            Err(error) => {
                if error.kind() == NativeErrorKind::TerminalDeviceLoss
                    && self.terminal_gpu_failure.is_none()
                {
                    self.block_terminal_gpu(&error);
                }
                return Err(error);
            }
        };
        self.gpu_retired = retired;
        Ok(retired)
    }

    /// Close application admission without destroying the renderer or releasing
    /// its workspace lease. The qualified host must separately resolve
    /// pending document work and establish a fresh owner before remounting.
    pub fn retire_session(&self) {
        self.control.retire();
    }

    /// Called only by the owning host after retirement. Reconcile all returned
    /// replies before checking shutdown readiness; never replay authoring work.
    pub fn drain_retired_results(&self) -> Result<NativeReply, NativeError> {
        self.control.drain_retired_results()
    }

    /// Run one update from the platform owner loop. No blocking UI IPC or pixel
    /// readback. The returned interval is a scheduling hint, not measured FPS.
    pub fn step(&mut self) -> Result<Option<Duration>, NativeError> {
        if self.gpu_retired {
            return Err(NativeError::new(
                NativeErrorKind::Retirement,
                "Native renderer is retired",
            ));
        }
        if let Some(reason) = self.terminal_gpu_failure.clone() {
            self.advance_terminal_document()?;
            return Err(NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                reason,
            ));
        }
        let started = Instant::now();
        if let Some(previous_end) = self.last_step_end.take() {
            self.profile
                .duration("owner_gap", started.saturating_duration_since(previous_end));
        }
        if self.diagnostic_mode != NativeDiagnosticMode::RenderOnlyPipelined {
            let _ = self.frames.take();
        }
        let config = self.control.pending()?;
        let mut prepared = false;
        let retired_at_start = self.control.is_retired();
        if !retired_at_start {
            let preflight = if self.preflight_generation == Some(config.metrics.generation) {
                Ok(())
            } else {
                self.presenter.preflight(&self.gpu_context, &config)
            };
            match preflight {
                Ok(()) => match self.control.queue_configuration(&config) {
                    Ok(queued) => {
                        prepared = queued;
                        if prepared {
                            self.preflight_generation = Some(config.metrics.generation);
                        }
                    }
                    Err(error) => {
                        self.control.unavailable(error.to_string());
                        retirement::hide_checked(self)?;
                        self.last_presented_activation = None;
                        return Err(error);
                    }
                },
                Err(error) => {
                    self.preflight_generation = None;
                    if error.kind() == NativeErrorKind::TerminalDeviceLoss {
                        self.block_terminal_gpu(&error);
                        return Err(error);
                    }
                    let (phase, recovery_note) = match self.presenter.try_recover(&self.gpu_context)
                    {
                        Ok(true) => {
                            // Surface/device recovered; the next step retries preflight.
                            (
                                NativeConfigurationPhase::Preparing,
                                format!("{error} (surface recovered; awaiting next frame)"),
                            )
                        }
                        Ok(false) => (NativeConfigurationPhase::Failed, error.to_string()),
                        Err(recovery_error)
                            if recovery_error.kind() == NativeErrorKind::TerminalDeviceLoss =>
                        {
                            self.block_terminal_gpu(&recovery_error);
                            return Err(recovery_error);
                        }
                        Err(recovery_error) => (
                            NativeConfigurationPhase::RecoveryBlocked,
                            format!("{error}; recovery failed: {recovery_error}"),
                        ),
                    };
                    self.control.unavailable_for(
                        &config,
                        phase,
                        format!("Native configuration rejected before resize: {recovery_note}"),
                    );
                    retirement::hide_checked(self)?;
                    self.last_presented_activation = None;
                }
            }
        }
        let mut flush_adapter = PresenterFlushAdapter {
            presenter: &mut *self.presenter,
            gpu: &self.gpu_context,
        };
        let flush_result = run_pre_update_flush_step(
            StepPresentationContext {
                world: self.app.world_mut(),
                control: &self.control,
                config: &config,
                diagnostic_mode: self.diagnostic_mode,
                last_presented_activation: &mut self.last_presented_activation,
                preflight_generation: &mut self.preflight_generation,
                profile: &mut self.profile,
            },
            prepared,
            retired_at_start,
            &mut flush_adapter,
        );
        let flush_state = match flush_result {
            Ok(state) => state,
            Err(error) => {
                if error.kind() == NativeErrorKind::TerminalDeviceLoss {
                    self.block_terminal_gpu(&error);
                }
                return Err(error);
            }
        };
        prepared = flush_state.prepared;

        // Continue processing already admitted authoring work on its owner
        // even after frontend retirement. The host decides when it is safe to
        // destroy the renderer; retirement alone must not drop a LiveStage.
        let update_started = self.profile.start();
        self.app.update();
        if let Err(error) =
            mode_handoff::advance_restoration(self.app.world_mut(), mode_handoff::Mode::Native)
        {
            return Err(NativeError::caused_by(
                NativeErrorKind::RecoveryBlocked,
                "Restore target workspace",
                error,
            ));
        }
        self.profile.elapsed("bevy_update_cpu", update_started);
        self.profile.count("owner_updates", 1);
        let publications = self.frames.published_count();
        self.profile.count(
            "gpu_image_publications",
            publications.saturating_sub(self.observed_publications),
        );
        self.observed_publications = publications;
        let completion_counts = self.frames.completion_counts();
        self.profile.count(
            "render_queue_completion_callbacks",
            completion_counts
                .0
                .saturating_sub(self.observed_completion_counts.0),
        );
        self.profile.count(
            "untracked_render_completions",
            completion_counts
                .1
                .saturating_sub(self.observed_completion_counts.1),
        );
        self.observed_completion_counts = completion_counts;
        self.retired_update_completed |= retired_at_start;
        if let Some(cadence) = self.app.world().get_resource::<RendererCadence>() {
            self.control
                .note_renderer_cadence(cadence.effective_renderer_target_fps());
        }
        if self.app.should_exit().is_some() {
            self.control
                .unavailable("Native Bevy app requested exit".into());
            retirement::hide_checked(self)?;
            return Err("Native Bevy app requested exit".into());
        }
        let current_target = self.app.world().resource::<OffscreenTarget>();
        let activation = self
            .app
            .world()
            .get_resource::<StageInfo>()
            .map_or(0, |s| s.activation_generation);
        if self.profile.enabled() && self.last_profile_generation != Some(current_target.generation)
        {
            self.last_profile_generation = Some(current_target.generation);
            self.profile.count("applied_configurations", 1);
            eprintln!(
                "[native-profile] render_generation={} output={}x{} css={}x{} dpr={} vsync={} fps={:?} activation={activation}",
                current_target.generation,
                current_target.width,
                current_target.height,
                config.metrics.css_width,
                config.metrics.css_height,
                config.metrics.device_pixel_ratio,
                config.vsync,
                config.metrics.preferred_fps
            );
        }
        let published = self.frames.take();
        if published
            .as_ref()
            .is_some_and(|published| &published.device != self.gpu_context.device.wgpu_device())
        {
            let error = NativeError::new(
                NativeErrorKind::TerminalDeviceLoss,
                "Native renderer GPU device changed; explicit owner restart required",
            );
            self.block_terminal_gpu(&error);
            return Err(error);
        }
        let frame = published.map(|published| published.frame).filter(|f| {
            f.target_generation == current_target.generation
                && f.activation_generation == activation
                && f.width == current_target.width
                && f.height == current_target.height
        });
        if frame.is_some() {
            self.control.note_rendered();
        }
        let frame = frame.filter(|f| {
            f.target_generation == config.metrics.generation
                && f.width == config.metrics.requested_width
                && f.height == config.metrics.requested_height
        });
        let presentation_started = self.profile.start();
        let still_current = !self.control.is_retired() && self.control.pending()? == config;
        if !prepared || !still_current || config.surface.is_none() {
            retirement::hide_checked(self)?;
            self.last_presented_activation = None;
        } else if self.diagnostic_mode.render_only() {
            // Deliberately no export or presentation. Poll for progress, not
            // completion, and never publish an applied surface for this run.
            retirement::hide_checked(self)?;
            self.control.unavailable_for(
                &config,
                NativeConfigurationPhase::Diagnostic,
                format!(
                    "Native diagnostic {:?}: no displayed frame",
                    self.diagnostic_mode
                ),
            );
            self.last_presented_activation = None;
            let poll_started = self.profile.start();
            let result = self
                .gpu_context
                .device
                .wgpu_device()
                .poll(wgpu::PollType::Poll);
            self.profile
                .elapsed("render_only_device_poll_cpu", poll_started);
            result.map_err(|error| {
                NativeError::caused_by(
                    NativeErrorKind::Presentation,
                    "Native diagnostic GPU poll failed",
                    error,
                )
            })?;
        } else if let Some(frame) = frame {
            let outcome = self.presenter.present(&self.gpu_context, &frame, &config);
            if let Err(error) = apply_post_update_present_outcome(
                StepPresentationContext {
                    world: self.app.world_mut(),
                    control: &self.control,
                    config: &config,
                    diagnostic_mode: self.diagnostic_mode,
                    last_presented_activation: &mut self.last_presented_activation,
                    preflight_generation: &mut self.preflight_generation,
                    profile: &mut self.profile,
                },
                activation,
                flush_state,
                outcome,
                || self.presenter.hide(),
            ) {
                if error.kind() == NativeErrorKind::TerminalDeviceLoss {
                    self.block_terminal_gpu(&error);
                }
                return Err(error);
            }
        } else if self.last_presented_activation != Some(activation)
            || self.control.current_applied().as_ref() != Some(&config)
        {
            // An unchanged, successfully presented generation may remain
            // visible across a harmless missing frame. A stale activation or
            // pending resize may not masquerade as the newly applied view.
            self.control.unavailable_for(
                &config,
                NativeConfigurationPhase::Preparing,
                "Waiting for current native GPU image".into(),
            );
            retirement::hide_checked(self)?;
            self.last_presented_activation = None;
        }
        self.profile
            .elapsed("presentation_cpu", presentation_started);
        self.profile.duration("owner_step_cpu", started.elapsed());
        let _ = RendererCadence::sync_demand_dirty_reasons(self.app.world_mut());
        let interval = self
            .app
            .world_mut()
            .get_resource_mut::<RendererCadence>()
            .and_then(|mut cadence| cadence.record_frame_and_wait());
        let wait = interval.map(|wait| wait.saturating_sub(started.elapsed()));
        if let Some(wait) = wait {
            self.profile.duration("requested_owner_wait", wait);
        }
        self.profile.report_if_due();
        self.last_step_end = self.profile.start();
        Ok(wait)
    }

    /// Terminal device loss cannot authorize GPU work, release or a second writer.
    /// Until the platform contract and document-only recovery are established,
    /// retain the owner. Hiding is best effort; never overwrite the cause.
    fn block_terminal_gpu(&mut self, error: &NativeError) {
        // Keep the first cause and never re-enter best-effort visual hiding.
        if self.terminal_gpu_failure.is_some() {
            return;
        }
        let reason = error.to_string();
        self.terminal_gpu_failure = Some(reason.clone());
        self.control.unavailable(reason);
        self.control.retire();
        self.last_presented_activation = None;
        if let Err(hide_error) = self.presenter.hide() {
            bevy::log::error!("Native terminal loss visual hide failed: {hide_error}");
        }
    }

    /// Conservative owner shutdown gate. First resolve the active document
    /// through the existing authority, retire admission, complete owner updates
    /// and reconcile returned results. The qualified host must separately
    /// prevent external Project authority requests and retain this owner on
    /// failure; this predicate is not a complete mode-switch coordinator.
    pub fn can_stop(&self) -> bool {
        if self.terminal_gpu_failure.is_some() {
            return self.terminal_document_ready();
        }
        self.retired_update_completed
            && self.unreconciled_shutdown_replies.is_empty()
            && self.control.retired_and_drained()
            && self
                .app
                .world()
                .get_non_send::<usd_bevy::LiveStage>()
                .is_none()
            && !self
                .app
                .world()
                .contains_resource::<StageActivationInputLock>()
            && crate::document::stage_project::renderer_authority_released(self.app.world())
            && self
                .app
                .world()
                .get_resource::<crate::api::ViewportCommandInbox>()
                .is_none_or(crate::api::ViewportCommandInbox::is_empty)
            && self
                .app
                .world()
                .get_resource::<crate::api::ViewportTreeCommandInbox>()
                .is_none_or(crate::api::ViewportTreeCommandInbox::is_empty)
            && self
                .app
                .world()
                .get_resource::<crate::api::ViewportEventOutbox>()
                .is_none_or(crate::api::ViewportEventOutbox::is_empty)
    }
}

impl retirement::RetiredOwner for RendererState {
    fn terminal_reason(&self) -> Option<&str> {
        self.terminal_gpu_failure.as_deref()
    }

    fn progress_accepted_work(&mut self) {
        self.app.update();
        self.retired_update_completed = true;
    }

    fn retain_completed_results(&mut self) -> Result<(), NativeError> {
        if self.unreconciled_shutdown_replies.is_empty() {
            self.retain_retired_results()?;
        }
        Ok(())
    }

    fn hide_surface(&mut self) -> Result<(), NativeError> {
        self.presenter.hide()
    }

    fn record_terminal_loss(&mut self, error: &NativeError) {
        self.block_terminal_gpu(error);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreUpdateFlushState {
    flushed: bool,
    activation: u64,
    prepared: bool,
}

struct StepPresentationContext<'a> {
    world: &'a mut World,
    control: &'a NativeControl,
    config: &'a NativeViewportConfiguration,
    diagnostic_mode: NativeDiagnosticMode,
    last_presented_activation: &'a mut Option<u64>,
    preflight_generation: &'a mut Option<u64>,
    profile: &'a mut NativeProfile,
}

fn record_delivery_submitted(
    world: &mut World,
    profile: &NativeProfile,
    generation: u64,
    activation: u64,
) {
    if let Some(mut delivery) = world.get_resource_mut::<delivery_metrics::NativeDeliveryMetrics>()
    {
        delivery.record_submitted(generation, activation);
        if profile.enabled() {
            let snapshot = delivery.snapshot();
            if snapshot.submitted_frames == 1 {
                eprintln!(
                    "[native-profile] ack_gen={:?} ack_activation={:?} deferred={} first_ack_ms={:?}",
                    snapshot.displayed_ack_generation,
                    snapshot.displayed_ack_activation,
                    snapshot.deferred_frames,
                    snapshot.first_presented_ack_ms,
                );
            }
        }
    }
}

trait StepSurfaceFlush {
    fn flush_completed(
        &mut self,
        config: &NativeViewportConfiguration,
        activation: u64,
    ) -> Result<NativePresentOutcome, NativeError>;
    fn hide_surface(&mut self) -> Result<(), NativeError>;
}

struct PresenterFlushAdapter<'a> {
    presenter: &'a mut dyn NativeGpuPresenter,
    gpu: &'a NativeGpuContext,
}

impl StepSurfaceFlush for PresenterFlushAdapter<'_> {
    fn flush_completed(
        &mut self,
        config: &NativeViewportConfiguration,
        activation: u64,
    ) -> Result<NativePresentOutcome, NativeError> {
        self.presenter.flush_completed(self.gpu, config, activation)
    }

    fn hide_surface(&mut self) -> Result<(), NativeError> {
        self.presenter.hide()
    }
}

fn run_pre_update_flush_step(
    ctx: StepPresentationContext<'_>,
    prepared: bool,
    retired_at_start: bool,
    surface: &mut impl StepSurfaceFlush,
) -> Result<PreUpdateFlushState, NativeError> {
    let has_pending_stage_sync = ctx
        .world
        .get_non_send::<usd_bevy::LiveStage>()
        .is_some_and(usd_bevy::LiveStage::has_changes);
    let pre_activation = ctx
        .world
        .get_resource::<StageInfo>()
        .map_or(0, |s| s.activation_generation);
    let mut state = PreUpdateFlushState {
        flushed: false,
        activation: pre_activation,
        prepared,
    };
    if has_pending_stage_sync
        && prepared
        && !retired_at_start
        && ctx.config.surface.is_some()
        && ctx.diagnostic_mode == NativeDiagnosticMode::Full
        && *ctx.last_presented_activation == Some(pre_activation)
        && ctx.control.pending()? == *ctx.config
    {
        match surface.flush_completed(ctx.config, pre_activation) {
            Ok(NativePresentOutcome::Submitted) if ctx.control.presented(ctx.config) => {
                state.flushed = true;
                *ctx.last_presented_activation = Some(pre_activation);
                ctx.profile.count("accepted_present_submissions", 1);
                record_delivery_submitted(
                    ctx.world,
                    ctx.profile,
                    ctx.config.metrics.generation,
                    pre_activation,
                );
            }
            Ok(NativePresentOutcome::Submitted) => {
                surface.hide_surface()?;
                *ctx.last_presented_activation = None;
            }
            Ok(NativePresentOutcome::Deferred) => {}
            Err(error) => {
                *ctx.preflight_generation = None;
                if error.kind() == NativeErrorKind::TerminalDeviceLoss {
                    return Err(error);
                }
                ctx.control.unavailable_for(
                    ctx.config,
                    NativeConfigurationPhase::Failed,
                    error.to_string(),
                );
                surface.hide_surface()?;
                *ctx.last_presented_activation = None;
                state.prepared = false;
            }
        }
    }
    Ok(state)
}

fn apply_post_update_present_outcome<H>(
    ctx: StepPresentationContext<'_>,
    activation: u64,
    flush_state: PreUpdateFlushState,
    outcome: Result<NativePresentOutcome, NativeError>,
    mut hide_surface: H,
) -> Result<(), NativeError>
where
    H: FnMut() -> Result<(), NativeError>,
{
    match outcome {
        Ok(NativePresentOutcome::Submitted) if ctx.control.presented(ctx.config) => {
            *ctx.last_presented_activation = Some(activation);
            ctx.profile.count("accepted_present_submissions", 1);
            record_delivery_submitted(
                ctx.world,
                ctx.profile,
                ctx.config.metrics.generation,
                activation,
            );
        }
        Ok(NativePresentOutcome::Submitted) => {
            hide_surface()?;
            *ctx.last_presented_activation = None;
        }
        Ok(NativePresentOutcome::Deferred) => {
            let flushed_current_activation =
                flush_state.flushed && flush_state.activation == activation;
            if !flushed_current_activation {
                ctx.profile.count("deferred_presentation", 1);
                if let Some(mut delivery) = ctx
                    .world
                    .get_resource_mut::<delivery_metrics::NativeDeliveryMetrics>()
                {
                    delivery.record_deferred();
                }
            }
            if ctx.diagnostic_mode != NativeDiagnosticMode::Full {
                ctx.control.unavailable_for(
                    ctx.config,
                    NativeConfigurationPhase::Diagnostic,
                    format!(
                        "Native diagnostic {:?}: no displayed frame",
                        ctx.diagnostic_mode
                    ),
                );
                hide_surface()?;
                *ctx.last_presented_activation = None;
            } else if !flushed_current_activation
                && (*ctx.last_presented_activation != Some(activation)
                    || ctx.control.current_applied().as_ref() != Some(ctx.config))
            {
                ctx.control.unavailable_for(
                    ctx.config,
                    NativeConfigurationPhase::Preparing,
                    "Waiting for native presentation".into(),
                );
                hide_surface()?;
                *ctx.last_presented_activation = None;
            }
        }
        Err(error) => {
            *ctx.preflight_generation = None;
            if error.kind() == NativeErrorKind::TerminalDeviceLoss {
                return Err(error);
            }
            ctx.control.unavailable_for(
                ctx.config,
                NativeConfigurationPhase::Failed,
                error.to_string(),
            );
            hide_surface()?;
            *ctx.last_presented_activation = None;
        }
    }
    Ok(())
}

/// Non-Send owner handle. Explicit shutdown is the sole ordinary release path.
/// Premature Drop retains the complete owner and workspace lease rather than
/// silently destroying an unresolved document or imported GPU resource.
pub struct NativeRenderer {
    state: Option<Box<RendererState>>,
}

impl NativeRenderer {
    pub fn start(
        options: NativeHostOptions,
        create_presenter: impl FnOnce(
            &NativeGpuContext,
        ) -> Result<Box<dyn NativeGpuPresenter>, NativeError>,
    ) -> Result<Self, NativeError> {
        Ok(Self {
            state: Some(Box::new(RendererState::start(options, create_presenter)?)),
        })
    }
    fn state(&self) -> &RendererState {
        self.state
            .as_deref()
            .expect("renderer state exists until Drop")
    }
    fn state_mut(&mut self) -> &mut RendererState {
        self.state
            .as_deref_mut()
            .expect("renderer state exists until Drop")
    }
    pub fn control(&self) -> NativeControl {
        self.state().control()
    }
    /// Apply a transient inspection action from trusted, in-process host code.
    /// The caller must supply the live subscribed controller's invocation token
    /// and observed stamp. None disables inspection. No serialized command is added.
    pub fn set_inspection_transparency(
        &mut self,
        session: &NativeSessionId,
        token: u64,
        stamp: viewport_protocol::viewport::interaction::InteractionStamp,
        opacity: Option<f32>,
    ) -> Result<(), NativeError> {
        use crate::viewport::navigation::interaction::{
            InspectionInvocation, apply_native_inspection,
        };
        let state = self.state_mut();
        if state.gpu_retired || state.terminal_gpu_failure.is_some() {
            return Err(NativeError::new(
                NativeErrorKind::AdmissionFailed,
                "Native renderer is unavailable",
            ));
        }
        let control = state.control.clone();
        let _permit = control.controller_execution(session).map_err(|error| {
            NativeError::new(NativeErrorKind::SessionRejected, format!("{error:?}"))
        })?;
        // Synchronous host effects must not overtake queued controller actions.
        if !control.idle_for_document_decision()
            || state
                .app
                .world()
                .get_resource::<crate::api::ViewportCommandInbox>()
                .is_some_and(|queue| !queue.is_empty())
            || state
                .app
                .world()
                .get_resource::<crate::api::ViewportTreeCommandInbox>()
                .is_some_and(|queue| !queue.is_empty())
        {
            return Err(NativeError::new(
                NativeErrorKind::AdmissionFailed,
                "Native controller has pending work",
            ));
        }
        apply_native_inspection(
            state.app.world_mut(),
            InspectionInvocation {
                session,
                token,
                stamp,
                opacity,
            },
            &_permit,
        )
        .map_err(|message| NativeError::new(NativeErrorKind::AdmissionFailed, message))
    }

    pub fn admission_retired(&self) -> bool {
        self.state().admission_retired()
    }
    pub fn try_begin_shutdown(&mut self) -> Result<bool, NativeError> {
        self.state_mut().try_begin_shutdown()
    }
    pub fn advance_shutdown(&mut self) -> Result<bool, NativeError> {
        self.state_mut().advance_shutdown()
    }
    pub fn advance_retired_work(&mut self) -> Result<(), NativeError> {
        self.state_mut().advance_retired_work()
    }
    pub fn unreconciled_shutdown_reply_count(&self) -> usize {
        self.state().unreconciled_shutdown_reply_count()
    }
    pub fn reconcile_shutdown_replies<F>(&mut self, consumer: F) -> Result<usize, NativeError>
    where
        F: FnMut(&NativeReply) -> Result<bool, NativeError>,
    {
        self.state_mut().reconcile_shutdown_replies(consumer)
    }
    pub fn try_shutdown_gpu(&mut self) -> Result<bool, NativeError> {
        self.state_mut().try_shutdown_gpu()
    }
    pub fn retire_session(&self) {
        self.state().retire_session();
    }
    pub fn drain_retired_results(&self) -> Result<NativeReply, NativeError> {
        self.state().drain_retired_results()
    }
    pub fn step(&mut self) -> Result<Option<Duration>, NativeError> {
        let state = self.state_mut();
        let result = state.step();
        if let Err(error) = &result {
            if error.kind() == NativeErrorKind::TerminalDeviceLoss
                && state.terminal_gpu_failure.is_none()
            {
                state.block_terminal_gpu(error);
            }
        }
        result
    }
    /// Query the original owner, without triggering rendering or mutating the document.
    /// An idle workspace may switch processes without reconstructing a stage.
    pub fn mode_handoff_quiescent(&self) -> bool {
        self.state().mode_handoff_quiescent()
    }
    pub fn document_recovery_status(&self) -> DocumentRecoveryStatus {
        self.state().document_recovery_status()
    }
    /// Resolve exactly the document revision displayed to the user.
    pub fn resolve_document(
        &mut self,
        decision: DocumentDecision,
        revision: Option<DocumentRevision>,
    ) -> Result<(), NativeError> {
        self.state_mut().resolve_document(decision, revision)
    }
    pub fn terminal_gpu_lost(&self) -> bool {
        self.state().terminal_gpu_failure.is_some()
    }
    pub fn can_stop(&self) -> bool {
        self.state().can_stop()
    }
}

impl Drop for NativeRenderer {
    fn drop(&mut self) {
        let Some(state) = self.state.take() else {
            return;
        };
        if state.gpu_retired {
            drop(state);
        } else {
            state.control.abandon();
            bevy::log::error!(
                "Native renderer dropped before checked document/GPU retirement; owner and lease quarantined"
            );
            // A retained lease forbids another writer for this workspace.
            // Do not call fallible platform APIs or block in a destructor.
            let _ = Box::leak(state);
        }
    }
}
