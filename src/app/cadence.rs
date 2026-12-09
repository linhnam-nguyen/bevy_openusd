//! Runtime authority for headless renderer cadence.
//!
//! The renderer cadence is deliberately separate from WebRTC encoder caps.
//! The headless app runner reads the effective target after each Bevy update,
//! so an accepted FPS change affects the next render interval rather than
//! merely changing metadata on an encoder.

use std::time::{Duration, Instant};

use bevy::app::{App, AppExit, PluginsState};

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingCadence {
    fps: Option<u32>,
    generation: u64,
    request_id: Option<String>,
    encoded: bool,
}

/// Bevy-main-thread state for requested and applied renderer cadence.
#[derive(bevy::prelude::Resource, Debug, Default)]
pub(crate) struct RendererCadence {
    requested_fps: Option<u32>,
    effective_renderer_target_fps: Option<u32>,
    latest_stream_generation: u64,
    local_generation: u64,
    applied_generation: u64,
    effective_encoded_fps: Option<u32>,
    pending_stream: Option<PendingCadence>,
    pending_local: Option<PendingCadence>,
}

/// Result of applying a pending cadence request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AppliedCadence {
    pub(crate) fps: Option<u32>,
    pub(crate) generation: u64,
    pub(crate) changed: bool,
    pub(crate) request_id: Option<String>,
}

impl RendererCadence {
    pub(crate) fn new(initial_fps: Option<u32>) -> Self {
        Self {
            requested_fps: initial_fps,
            effective_renderer_target_fps: initial_fps,
            ..Self::default()
        }
    }

    pub(crate) fn requested_fps(&self) -> Option<u32> {
        self.requested_fps
    }

    pub(crate) fn effective_renderer_target_fps(&self) -> Option<u32> {
        self.effective_renderer_target_fps
    }

    pub(crate) fn applied_generation(&self) -> u64 {
        self.applied_generation
    }

    pub(crate) fn effective_encoded_fps(&self) -> Option<u32> {
        self.effective_encoded_fps
    }

    /// Queues a renderer command without discarding an accepted stream update.
    /// A local request has priority when both sources request a different
    /// target; the stream request remains queued for the next application.
    pub(crate) fn request_local(&mut self, fps: Option<u32>, request_id: String) -> bool {
        self.local_generation = self.local_generation.saturating_add(1);
        self.requested_fps = fps;
        if self.effective_renderer_target_fps == fps {
            return false;
        }

        self.pending_local = Some(PendingCadence {
            fps,
            generation: self.local_generation,
            request_id: Some(request_id),
            encoded: false,
        });
        true
    }

    /// Queues a newer stream-generation cadence request. A stale request is
    /// rejected before it can affect either the effective target or runner.
    pub(crate) fn request_stream(&mut self, fps: Option<u32>, generation: u64) -> bool {
        self.request_output(fps, generation, true)
    }

    pub(crate) fn request_native(&mut self, fps: Option<u32>, generation: u64) -> bool {
        self.request_output(fps, generation, false)
    }

    fn request_output(&mut self, fps: Option<u32>, generation: u64, encoded: bool) -> bool {
        if generation <= self.latest_stream_generation {
            return false;
        }
        self.latest_stream_generation = generation;
        self.requested_fps = fps;
        self.pending_stream = Some(PendingCadence {
            fps,
            generation,
            request_id: None,
            encoded,
        });
        true
    }

    pub(crate) fn apply_pending(&mut self) -> Option<AppliedCadence> {
        // A typed renderer command is the explicit local authority for its
        // own request. A stream request is never overwritten: if local wins,
        // the accepted stream cadence remains queued and is applied next.
        let pending = self
            .pending_local
            .take()
            .or_else(|| self.pending_stream.take())?;
        let changed = self.effective_renderer_target_fps != pending.fps;
        self.effective_renderer_target_fps = pending.fps;
        self.applied_generation = pending.generation;
        if pending.encoded {
            // The streaming router uses 60 FPS for an uncapped transport
            // request; expose that encoder target separately from renderer
            // cadence rather than conflating the two values.
            self.effective_encoded_fps = Some(pending.fps.unwrap_or(60));
        } else if pending.request_id.is_none() {
            self.effective_encoded_fps = None;
        }
        Some(AppliedCadence {
            fps: pending.fps,
            generation: pending.generation,
            changed,
            request_id: pending.request_id,
        })
    }

    pub(crate) fn wait_duration(&self) -> Option<Duration> {
        self.effective_renderer_target_fps
            .map(|fps| Duration::from_secs_f64(1.0 / f64::from(fps)))
    }
}

/// Runs a headless Bevy app with the currently effective renderer cadence.
pub(crate) fn run_headless(mut app: App) -> AppExit {
    let plugins_state = app.plugins_state();
    if plugins_state != PluginsState::Cleaned {
        while app.plugins_state() == PluginsState::Adding {
            std::thread::yield_now();
        }
        app.finish();
        app.cleanup();
    }

    let managed = std::env::var_os("USDHUB_HANDOFF_DIR").is_some();
    let mut announced = false;
    let mut published_controller = None;
    let mut target_admission_committed = false;
    loop {
        let start = Instant::now();
        app.update();
        if managed {
            use super::hosts::native::mode_handoff::{self, Mode};
            if !announced {
                announced = mode_handoff::ready(Mode::Remote).is_ok();
            }
            if announced {
                if !target_admission_committed && mode_handoff::remote_target_committed().unwrap_or(false) {
                    if let Some(bus) = app.world().get_resource::<crate::api::RenderServerInterface>() {
                        target_admission_committed = bus.shared().commit_target_restoration().is_ok();
                    }
                }
                if let Err(error) = mode_handoff::advance_restoration(app.world_mut(), Mode::Remote) {
                    bevy::log::error!("Target workspace restoration failed: {error}");
                }
                if let Some(bus) = app.world().get_resource::<crate::api::RenderServerInterface>() {
                    if let Ok(controller) = bus.shared().handoff_controller() {
                        if controller != published_controller
                            && mode_handoff::controller_ready(controller.as_ref()).is_ok() {
                            published_controller = controller;
                        }
                    }
                }
            }
            if mode_handoff::target_abort_requested(Mode::Remote).unwrap_or(false)
                && mode_handoff::workspace_quiescent(app.world()) {
                let clean = app.world().get_non_send::<usd_bevy::LiveStage>().is_none_or(|stage|
                    !stage.is_authoring_frozen() && stage.snapshot_persisted_changes().is_empty())
                    && !crate::api::owner_document_is_dirty(app.world());
                let sealed = clean && app.world().get_resource::<crate::api::RenderServerInterface>()
                    .is_some_and(|bus| bus.shared().try_seal_idle_handoff().unwrap_or(false));
                if sealed {
                    if mode_handoff::seal_target_abort(Mode::Remote).is_ok() { return AppExit::Success; }
                    if let Some(bus) = app.world().get_resource::<crate::api::RenderServerInterface>() {
                        let _ = bus.shared().cancel_idle_handoff();
                    }
                }
            }
            if (mode_handoff::target_transition().is_ok_and(|target| target.is_none()) || target_admission_committed)
                && let Ok(Some(request)) = mode_handoff::pending(Mode::Remote) {
                match mode_handoff::resolve_remote_handoff(app.world_mut(), &request) {
                    Ok(true) => return AppExit::Success,
                    Ok(false) => {}, // allow accepted work to settle before sealing
                    Err(error) => { let _ = mode_handoff::finish(&request, false, Some(error.to_string())); }
                }
            }
        }

        if let Some(exit) = app.should_exit() {
            return exit;
        }

        let elapsed = start.elapsed();
        // Keep the configured renderer/encoder FPS unchanged. Only bypass the
        // runner's sleep while a projected activation awaits its GPU receipt.
        let awaiting_initial_receipt = app.world()
            .get_resource::<crate::viewport::stage::StageInfo>()
            .is_some_and(|info| matches!(info.initial_gpu_projection.as_ref(),
                Some(viewport_protocol::InitialGpuProjection::Pending)))
            && app.world().get_resource::<usd_bevy::ProgressiveProjectionState>()
                .is_some_and(|state| state.readiness() == usd_bevy::ProjectionReadiness::Ready);
        if !awaiting_initial_receipt
            && let Some(wait) = app
            .world()
            .get_resource::<RendererCadence>()
            .and_then(RendererCadence::wait_duration)
            && elapsed < wait
        {
            std::thread::sleep(wait - elapsed);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/app/cadence_inline_tests.rs"]
mod tests;
