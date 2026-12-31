//! Generation-bound GPU image publication on Bevy's own render queue.

use super::{NativeError, NativeErrorKind};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bevy::asset::AssetId;
use bevy::camera::NormalizedRenderTarget;
use bevy::prelude::*;
use bevy::render::camera::ExtractedCamera;
use bevy::render::render_asset::RenderAssets;
use bevy::render::render_resource::Texture;
use bevy::render::renderer::{RenderAdapter, RenderDevice, RenderInstance, RenderQueue};
use bevy::render::texture::GpuImage;
use bevy::render::view::ViewTarget;
use bevy::render::{Extract, ExtractSchedule, Render, RenderApp, RenderSystems};

use crate::app::headless::OffscreenTarget;
use crate::viewport::stage::StageInfo;
use viewport_protocol::native::NativeViewportConfiguration;

/// The exact GPU context owned by Bevy, not a second independently opened device.
#[derive(Clone)]
pub struct NativeGpuContext {
    pub instance: RenderInstance,
    pub adapter: RenderAdapter,
    pub device: RenderDevice,
    pub queue: RenderQueue,
}

/// GPU resource only. No mapped buffer, image bytes, network or video codec.
#[derive(Clone)]
pub struct NativeGpuFrame {
    pub texture: Texture,
    pub target_generation: u64,
    pub activation_generation: u64,
    pub width: u32,
    pub height: u32,
}

/// Outcome of a qualified GPU presentation attempt. Deferred is not a present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativePresentOutcome {
    Submitted,
    Deferred,
}

/// Platform-owned implementation must use the qualified composition route.
/// Called only on the owner thread, after Bevy submits the frame. Implementors
/// must validate client bounds, device identity, GPU synchronization and VSync.
/// A successful return means a present was submitted, not measured display FPS.
pub trait NativeGpuPresenter {
    /// Validate the requested device/surface capabilities without mutating resources.
    fn preflight(
        &self,
        gpu: &NativeGpuContext,
        config: &NativeViewportConfiguration,
    ) -> Result<(), NativeError>;
    fn present(
        &mut self,
        gpu: &NativeGpuContext,
        frame: &NativeGpuFrame,
        config: &NativeViewportConfiguration,
    ) -> Result<NativePresentOutcome, NativeError>;
    /// Flush an already-rendered export slot before starting the next Bevy
    /// update when pending live-stage edits would otherwise delay presentation.
    fn flush_completed(
        &mut self,
        _gpu: &NativeGpuContext,
        _config: &NativeViewportConfiguration,
        _activation: u64,
    ) -> Result<NativePresentOutcome, NativeError> {
        Ok(NativePresentOutcome::Deferred)
    }
    fn hide(&mut self) -> Result<(), NativeError>;
    /// Called repeatedly by the owner after application quiescence. Never
    /// authorize destruction while platform resources are still in flight.
    fn try_shutdown(&mut self) -> Result<bool, NativeError> {
        Err(NativeError::new(
            NativeErrorKind::Retirement,
            "This presenter has no qualified GPU shutdown contract",
        ))
    }
    /// Terminal shutdown is a separate proof from ordinary presentation.
    /// Implementations must not assume a lost device means all shared work retired.
    fn try_shutdown_terminal(&mut self) -> Result<bool, NativeError> {
        Err(NativeError::new(
            NativeErrorKind::RecoveryBlocked,
            "No qualified terminal GPU retirement contract",
        ))
    }
    /// Attempt safe, nonblocking surface/device recovery after a destructive
    /// presentation error. Returns `Ok(true)` only once all prior in-flight
    /// GPU slots have retired and replacement resources are ready for a fresh
    /// preflight; `Ok(false)` while waiting for in-flight slots to complete;
    /// `Err` if recovery is impossible and the owner must stay fail-closed.
    fn try_recover(&mut self, _gpu: &NativeGpuContext) -> Result<bool, NativeError> {
        Ok(false)
    }
}

#[derive(Default, Resource)]
struct ExtractedFrame {
    target: Option<AssetId<Image>>,
    target_generation: u64,
    activation_generation: u64,
    width: u32,
    height: u32,
}

/// The owner must not use a published image with a cached context belonging
/// to a different device (for example after Bevy device recovery).
pub(super) struct PublishedFrame {
    pub(super) frame: NativeGpuFrame,
    pub(super) device: wgpu::Device,
}

const MAX_COMPLETION_CALLBACKS: u64 = 32;

#[derive(Default)]
struct FrameCounters {
    publications: AtomicU64,
    completion_callbacks: AtomicU64,
    pending_callbacks: AtomicU64,
    skipped_callbacks: AtomicU64,
}

#[derive(Clone, Resource)]
pub(super) struct FrameSlot {
    frame: Arc<Mutex<Option<PublishedFrame>>>,
    counters: Arc<FrameCounters>,
    measure_completion: bool,
}

impl FrameSlot {
    pub(super) fn published_count(&self) -> u64 {
        self.counters.publications.load(Ordering::Relaxed)
    }

    pub(super) fn completion_counts(&self) -> (u64, u64) {
        (
            self.counters.completion_callbacks.load(Ordering::Relaxed),
            self.counters.skipped_callbacks.load(Ordering::Relaxed),
        )
    }

    pub(super) fn take(&self) -> Option<PublishedFrame> {
        self.frame.lock().ok()?.take()
    }
}

pub(super) fn install(app: &mut App, measure_completion: bool) -> Result<FrameSlot, NativeError> {
    let slot = FrameSlot {
        frame: Arc::new(Mutex::new(None)),
        counters: Arc::new(FrameCounters::default()),
        measure_completion,
    };
    let render = app
        .get_sub_app_mut(RenderApp)
        .ok_or("Native RenderApp unavailable")?;
    render
        .insert_resource(slot.clone())
        .init_resource::<ExtractedFrame>()
        .add_systems(ExtractSchedule, extract_target)
        .add_systems(Render, publish_frame.in_set(RenderSystems::Cleanup));
    Ok(slot)
}

pub(super) fn context(app: &mut App) -> Result<NativeGpuContext, NativeError> {
    let render = app
        .get_sub_app_mut(RenderApp)
        .ok_or("Native RenderApp unavailable")?;
    let world = render.world();
    Ok(NativeGpuContext {
        instance: world
            .get_resource::<RenderInstance>()
            .ok_or("Render instance unavailable")?
            .clone(),
        adapter: world
            .get_resource::<RenderAdapter>()
            .ok_or("Render adapter unavailable")?
            .clone(),
        device: world
            .get_resource::<RenderDevice>()
            .ok_or("Render device unavailable")?
            .clone(),
        queue: world
            .get_resource::<RenderQueue>()
            .ok_or("Render queue unavailable")?
            .clone(),
    })
}

fn extract_target(
    target: Extract<Option<Res<OffscreenTarget>>>,
    stage: Extract<Option<Res<StageInfo>>>,
    mut extracted: ResMut<ExtractedFrame>,
) {
    *extracted = ExtractedFrame::default();
    if let Some(target) = target.as_deref() {
        extracted.target = Some(target.image_handle.id());
        extracted.target_generation = target.generation;
        extracted.activation_generation = stage.as_deref().map_or(0, |s| s.activation_generation);
        extracted.width = target.width;
        extracted.height = target.height;
    }
}

fn publish_frame(
    extracted: Res<ExtractedFrame>,
    images: Res<RenderAssets<GpuImage>>,
    views: Query<(&ExtractedCamera, &ViewTarget)>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    slot: Res<FrameSlot>,
) {
    let Ok(mut mailbox) = slot.frame.lock() else {
        return;
    };
    *mailbox = None;
    let Some(target) = extracted.target else {
        return;
    };
    if !views.iter().any(|(camera, view)| {
        matches!(&camera.target, Some(NormalizedRenderTarget::Image(image)) if image.handle.id() == target)
            && view.needs_present()
    }) { return; }
    let Some(image) = images.get(target) else {
        return;
    };
    let size = image.texture.size();
    if size.width != extracted.width || size.height != extracted.height {
        return;
    }
    *mailbox = Some(PublishedFrame {
        frame: NativeGpuFrame {
            texture: image.texture.clone(),
            target_generation: extracted.target_generation,
            activation_generation: extracted.activation_generation,
            width: extracted.width,
            height: extracted.height,
        },
        device: device.wgpu_device().clone(),
    });
    slot.counters.publications.fetch_add(1, Ordering::Relaxed);
    drop(mailbox);
    if slot.measure_completion {
        // Observe actual queue completion notifications without blocking. The
        // bounded callback budget is independent of the export texture pool.
        let counters = slot.counters.clone();
        if counters
            .pending_callbacks
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |pending| {
                (pending < MAX_COMPLETION_CALLBACKS).then_some(pending + 1)
            })
            .is_ok()
        {
            queue.on_submitted_work_done(move || {
                counters
                    .completion_callbacks
                    .fetch_add(1, Ordering::Relaxed);
                counters.pending_callbacks.fetch_sub(1, Ordering::AcqRel);
            });
        } else {
            counters.skipped_callbacks.fetch_add(1, Ordering::Relaxed);
        }
    }
}
