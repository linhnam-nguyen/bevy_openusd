//! Bounded, non-blocking GPU timestamp query telemetry with epoch correlation.
//!
//! Hardware GPU timing availability is probed explicitly from
//! [`WgpuFeatures::TIMESTAMP_QUERY`] and [`RenderQueue::get_timestamp_period`].
//! When [`RenderApp`] and hardware timestamp queries are available, a bounded
//! `N = 4` non-blocking [`wgpu::QuerySet`] + async `MAP_READ` ring brackets the
//! main `RenderGraphSystems::Render` phase and publishes real GPU frame
//! durations into [`GpuTimestampCollector`]. When unavailable, this module
//! truthfully reports [`GpuTimingAvailability::Unavailable`] and `None`
//! durations rather than fabricating zero or CPU-estimated GPU times.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bevy::prelude::{App, IntoScheduleConfigs, Res, ResMut, Resource, Update};
use bevy::render::render_resource::{
    Buffer, BufferDescriptor, BufferUsages, MapMode, PollType, WgpuFeatures,
};
use bevy::render::renderer::{
    PendingCommandBuffers, RenderDevice, RenderGraph, RenderGraphSystems, RenderQueue,
};
use bevy::render::{Render, RenderApp, RenderSystems};
use serde::{Deserialize, Serialize};

use super::aggregate::calculate_percentile;
use crate::viewport::stage::StageInfo;

/// Default bounded sample ring capacity in the main world.
const DEFAULT_GPU_TIMESTAMP_CAPACITY: usize = 256;

const RENDER_RING_SLOTS: usize = 4;
const TIMESTAMP_BUFFER_BYTES: u64 = 16;

const MAP_PENDING: u8 = 0;
const MAP_READY: u8 = 1;
const MAP_FAILED: u8 = 2;

/// Concrete reason why hardware GPU timestamps are not available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GpuTimingUnavailableReason {
    MissingTimestampQueryFeature,
    RenderDeviceUnavailable,
    InvalidTimestampPeriod,
}

/// Explicit GPU timing capability state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GpuTimingAvailability {
    Available,
    Unavailable { reason: GpuTimingUnavailableReason },
}

impl Default for GpuTimingAvailability {
    fn default() -> Self {
        Self::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        }
    }
}

/// Correlation epoch pairing scene activation and GPU device lifetime so stale
/// out-of-order completions are retired instead of attributed to a new epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub(crate) struct RenderTimingEpoch {
    pub(crate) scene_epoch: u64,
    pub(crate) device_epoch: u64,
}

/// Single validated hardware GPU duration sample.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct GpuTimestampSample {
    submission_id: u64,
    gpu_duration_ms: f64,
}

/// Outcome of submitting a completed hardware timestamp readback into the ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimestampRecordOutcome {
    Recorded,
    RetiredStaleEpoch,
    RejectedUnavailable,
    RejectedInvalid,
}

/// Serializable diagnostic snapshot of GPU timestamp telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuTimingSnapshot {
    pub(crate) availability: GpuTimingAvailability,
    pub(crate) epoch: RenderTimingEpoch,
    pub sample_count: usize,
    pub dropped_samples: u64,
    pub retired_stale_samples: u64,
    pub invalid_samples: u64,
    pub latest_submission_id: Option<u64>,
    pub latest_gpu_duration_ms: Option<f64>,
    pub median_gpu_ms: Option<f64>,
    pub p95_gpu_ms: Option<f64>,
}

/// Non-blocking bounded ring collector for hardware GPU timing samples.
#[derive(Resource, Debug, Clone)]
pub(crate) struct GpuTimestampCollector {
    capacity: usize,
    availability: GpuTimingAvailability,
    current_epoch: RenderTimingEpoch,
    samples: VecDeque<GpuTimestampSample>,
    dropped_samples: u64,
    retired_stale_samples: u64,
    invalid_samples: u64,
}

impl Default for GpuTimestampCollector {
    fn default() -> Self {
        Self::new(
            DEFAULT_GPU_TIMESTAMP_CAPACITY,
            GpuTimingAvailability::default(),
        )
    }
}

impl GpuTimestampCollector {
    /// Creates a bounded collector with explicit availability. Capacity is
    /// clamped to at least 1 so the ring invariant always holds.
    #[must_use]
    fn new(capacity: usize, availability: GpuTimingAvailability) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            availability,
            current_epoch: RenderTimingEpoch::default(),
            samples: VecDeque::with_capacity(capacity),
            dropped_samples: 0,
            retired_stale_samples: 0,
            invalid_samples: 0,
        }
    }

    /// Probes hardware GPU timestamp availability from wgpu device features
    /// and optional timestamp period.
    #[must_use]
    fn probe(features: WgpuFeatures, timestamp_period_ns: Option<f32>, capacity: usize) -> Self {
        let availability = availability_from_device_and_period(features, timestamp_period_ns);
        Self::new(capacity, availability)
    }

    #[must_use]
    fn availability(&self) -> GpuTimingAvailability {
        self.availability
    }

    #[must_use]
    pub(crate) fn current_epoch(&self) -> RenderTimingEpoch {
        self.current_epoch
    }

    /// Returns the latest validated hardware GPU `(submission_id, duration_ms)`
    /// pair when hardware timestamps are available.
    #[must_use]
    pub(crate) fn latest_gpu_sample(&self) -> Option<(u64, f64)> {
        if self.availability != GpuTimingAvailability::Available {
            return None;
        }
        self.samples
            .back()
            .map(|sample| (sample.submission_id, sample.gpu_duration_ms))
    }

    #[must_use]
    fn latest_gpu_duration_ms(&self) -> Option<f64> {
        self.latest_gpu_sample().map(|(_, duration_ms)| duration_ms)
    }

    /// Retires samples from a previous scene epoch without reusing them for the
    /// newly active scene.
    fn sync_scene_epoch(&mut self, scene_epoch: u64) {
        if self.current_epoch.scene_epoch == scene_epoch {
            return;
        }
        self.current_epoch.scene_epoch = scene_epoch;
        self.samples.clear();
    }

    fn apply_device_availability(&mut self, availability: GpuTimingAvailability) {
        if self.availability == availability {
            return;
        }
        self.current_epoch.device_epoch = self.current_epoch.device_epoch.saturating_add(1);
        self.availability = availability;
        self.samples.clear();
    }

    fn record_render_drops(&mut self, drops: u64) {
        self.dropped_samples = self.dropped_samples.saturating_add(drops);
    }

    fn record_render_invalid(&mut self, invalid: u64) {
        self.invalid_samples = self.invalid_samples.saturating_add(invalid);
    }

    /// Records a completed hardware GPU timestamp duration in a non-blocking
    /// bounded ring buffer. Never accepts synthetic timings when unavailable
    /// and retires out-of-order completions from superseded epochs.
    fn record_completion(
        &mut self,
        submission_id: u64,
        epoch: RenderTimingEpoch,
        gpu_duration_ms: f64,
    ) -> TimestampRecordOutcome {
        if self.availability != GpuTimingAvailability::Available {
            return TimestampRecordOutcome::RejectedUnavailable;
        }
        if epoch != self.current_epoch {
            self.retired_stale_samples = self.retired_stale_samples.saturating_add(1);
            return TimestampRecordOutcome::RetiredStaleEpoch;
        }
        if !gpu_duration_ms.is_finite() || gpu_duration_ms < 0.0 {
            self.invalid_samples = self.invalid_samples.saturating_add(1);
            return TimestampRecordOutcome::RejectedInvalid;
        }

        if self.samples.len() >= self.capacity {
            let _ = self.samples.pop_front();
            self.dropped_samples = self.dropped_samples.saturating_add(1);
        }

        self.samples.push_back(GpuTimestampSample {
            submission_id,
            gpu_duration_ms,
        });

        TimestampRecordOutcome::Recorded
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> GpuTimingSnapshot {
        if self.availability != GpuTimingAvailability::Available || self.samples.is_empty() {
            return GpuTimingSnapshot {
                availability: self.availability,
                epoch: self.current_epoch,
                sample_count: 0,
                dropped_samples: self.dropped_samples,
                retired_stale_samples: self.retired_stale_samples,
                invalid_samples: self.invalid_samples,
                latest_submission_id: None,
                latest_gpu_duration_ms: None,
                median_gpu_ms: None,
                p95_gpu_ms: None,
            };
        }

        let mut durations: Vec<f64> = self
            .samples
            .iter()
            .map(|sample| sample.gpu_duration_ms)
            .collect();
        durations.sort_by(f64::total_cmp);

        GpuTimingSnapshot {
            availability: self.availability,
            epoch: self.current_epoch,
            sample_count: durations.len(),
            dropped_samples: self.dropped_samples,
            retired_stale_samples: self.retired_stale_samples,
            invalid_samples: self.invalid_samples,
            latest_submission_id: self.samples.back().map(|sample| sample.submission_id),
            latest_gpu_duration_ms: self.latest_gpu_duration_ms(),
            median_gpu_ms: Some(calculate_percentile(&durations, 0.50)),
            p95_gpu_ms: Some(calculate_percentile(&durations, 0.95)),
        }
    }
}

fn availability_from_device_and_period(
    features: WgpuFeatures,
    timestamp_period_ns: Option<f32>,
) -> GpuTimingAvailability {
    if !features.contains(WgpuFeatures::TIMESTAMP_QUERY) {
        return GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::MissingTimestampQueryFeature,
        };
    }
    if let Some(period) = timestamp_period_ns
        && (!period.is_finite() || period <= 0.0)
    {
        return GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::InvalidTimestampPeriod,
        };
    }
    GpuTimingAvailability::Available
}

/// Decodes a 16-byte little-endian `[start_ticks, end_ticks]` GPU timestamp
/// readback into milliseconds using the queue's timestamp period.
///
/// Rejects non-finite/non-positive periods, unwritten zero start ticks, and
/// inverted (`end_ticks < start_ticks`) timestamps rather than fabricating zero.
#[must_use]
fn decode_frame_duration_ms(bytes: &[u8; 16], period_ns: f32) -> Option<f64> {
    let period_ns = f64::from(period_ns);
    if !period_ns.is_finite() || period_ns <= 0.0 {
        return None;
    }
    let start_ticks = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let end_ticks = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if start_ticks == 0 || end_ticks < start_ticks {
        return None;
    }
    let duration_ms = ((end_ticks - start_ticks) as f64) * period_ns / 1_000_000.0;
    (duration_ms.is_finite() && duration_ms >= 0.0).then_some(duration_ms)
}

struct SharedGpuTimestampChannel {
    pending_completions: Mutex<VecDeque<(u64, RenderTimingEpoch, f64)>>,
    render_dropped: AtomicU64,
    render_invalid: AtomicU64,
    scene_epoch: AtomicU64,
    device_epoch: AtomicU64,
    render_availability: Mutex<GpuTimingAvailability>,
}

impl SharedGpuTimestampChannel {
    fn new(initial_availability: GpuTimingAvailability) -> Self {
        Self {
            pending_completions: Mutex::new(VecDeque::with_capacity(
                DEFAULT_GPU_TIMESTAMP_CAPACITY,
            )),
            render_dropped: AtomicU64::new(0),
            render_invalid: AtomicU64::new(0),
            scene_epoch: AtomicU64::new(0),
            device_epoch: AtomicU64::new(0),
            render_availability: Mutex::new(initial_availability),
        }
    }

    fn current_epoch(&self) -> RenderTimingEpoch {
        RenderTimingEpoch {
            scene_epoch: self.scene_epoch.load(Ordering::Acquire),
            device_epoch: self.device_epoch.load(Ordering::Acquire),
        }
    }

    fn publish_availability(&self, availability: GpuTimingAvailability) {
        if let Ok(mut guard) = self.render_availability.lock() {
            *guard = availability;
        }
    }

    fn push_completion(&self, submission_id: u64, epoch: RenderTimingEpoch, duration_ms: f64) {
        if let Ok(mut queue) = self.pending_completions.lock() {
            if queue.len() >= DEFAULT_GPU_TIMESTAMP_CAPACITY {
                let _ = queue.pop_front();
                self.render_dropped.fetch_add(1, Ordering::Relaxed);
            }
            queue.push_back((submission_id, epoch, duration_ms));
        }
    }
}

#[derive(Resource, Clone)]
struct GpuTimestampBridge(Arc<SharedGpuTimestampChannel>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotHarvestAction {
    StillPending,
    ReadAndUnmap {
        submission_id: u64,
        epoch: RenderTimingEpoch,
    },
    FailedRelease,
}

enum TimestampSlotState {
    Free,
    InFlight {
        submission_id: u64,
        epoch: RenderTimingEpoch,
        status: Arc<AtomicU8>,
    },
}

impl TimestampSlotState {
    fn poll_harvest(&mut self) -> SlotHarvestAction {
        let Self::InFlight {
            submission_id,
            epoch,
            ref status,
        } = *self
        else {
            return SlotHarvestAction::StillPending;
        };

        match status.load(Ordering::Acquire) {
            MAP_PENDING => SlotHarvestAction::StillPending,
            MAP_READY => {
                *self = Self::Free;
                SlotHarvestAction::ReadAndUnmap {
                    submission_id,
                    epoch,
                }
            }
            _ => {
                *self = Self::Free;
                SlotHarvestAction::FailedRelease
            }
        }
    }
}

struct TimestampSlot {
    query_set: wgpu::QuerySet,
    resolve_buf: Buffer,
    readback_buf: Buffer,
    state: TimestampSlotState,
}

#[derive(Resource, Default)]
struct RenderGpuTimestampRing {
    initialized: bool,
    supports_encoder_writes: bool,
    availability: GpuTimingAvailability,
    next_submission_id: u64,
    active_slot: Option<(usize, u64, RenderTimingEpoch)>,
    slots: Vec<TimestampSlot>,
}

impl RenderGpuTimestampRing {
    fn ensure_initialized(&mut self, device: &RenderDevice, queue: &RenderQueue) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        let features = device.features();
        let period_ns = queue.get_timestamp_period();
        self.availability = availability_from_device_and_period(features, Some(period_ns));
        if self.availability != GpuTimingAvailability::Available {
            return;
        }
        self.supports_encoder_writes =
            features.contains(WgpuFeatures::TIMESTAMP_QUERY_INSIDE_ENCODERS);
        self.next_submission_id = 1;
        let wgpu_device = device.wgpu_device();
        self.slots = (0..RENDER_RING_SLOTS)
            .map(|_| {
                let query_set = wgpu_device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("usdhub_frame_gpu_timestamps"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                });
                let resolve_buf: Buffer = wgpu_device
                    .create_buffer(&BufferDescriptor {
                        label: Some("usdhub_frame_gpu_timestamp_resolve"),
                        size: TIMESTAMP_BUFFER_BYTES,
                        usage: BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    })
                    .into();
                let readback_buf: Buffer = wgpu_device
                    .create_buffer(&BufferDescriptor {
                        label: Some("usdhub_frame_gpu_timestamp_readback"),
                        size: TIMESTAMP_BUFFER_BYTES,
                        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    })
                    .into();
                TimestampSlot {
                    query_set,
                    resolve_buf,
                    readback_buf,
                    state: TimestampSlotState::Free,
                }
            })
            .collect();
    }

    fn take_free_slot(&mut self) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| matches!(slot.state, TimestampSlotState::Free))
    }
}

/// Installs the main-world [`GpuTimestampCollector`] and, when [`RenderApp`] is
/// present, wires the non-blocking `RenderApp` `wgpu::QuerySet` timestamp ring.
///
/// When [`RenderApp`] is absent (e.g. headless unit-test worlds without a GPU
/// renderer), availability is truthfully reported as
/// [`GpuTimingUnavailableReason::RenderDeviceUnavailable`].
pub(crate) fn install(app: &mut App) {
    if app.world().contains_resource::<GpuTimestampCollector>() {
        return;
    }

    let has_render_app = app.get_sub_app(RenderApp).is_some();
    if !has_render_app {
        let unavailable = GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
        };
        app.insert_resource(GpuTimestampCollector::new(
            DEFAULT_GPU_TIMESTAMP_CAPACITY,
            unavailable,
        ))
        .insert_resource(GpuTimestampBridge(Arc::new(
            SharedGpuTimestampChannel::new(unavailable),
        )))
        .add_systems(Update, sync_gpu_timestamp_epoch_system);
        return;
    }

    let collector = app
        .get_sub_app(RenderApp)
        .map(|sub| sub.world())
        .and_then(|world| {
            let device = world.get_resource::<RenderDevice>()?;
            let period_ns = world
                .get_resource::<RenderQueue>()
                .map(|queue| queue.get_timestamp_period());
            Some(GpuTimestampCollector::probe(
                device.features(),
                period_ns,
                DEFAULT_GPU_TIMESTAMP_CAPACITY,
            ))
        })
        .unwrap_or_else(|| {
            GpuTimestampCollector::new(
                DEFAULT_GPU_TIMESTAMP_CAPACITY,
                GpuTimingAvailability::Unavailable {
                    reason: GpuTimingUnavailableReason::RenderDeviceUnavailable,
                },
            )
        });
    let bridge = GpuTimestampBridge(Arc::new(SharedGpuTimestampChannel::new(
        collector.availability(),
    )));

    app.insert_resource(collector)
        .insert_resource(bridge.clone())
        .add_systems(Update, sync_gpu_timestamp_epoch_system);

    if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
        render_app
            .insert_resource(bridge)
            .init_resource::<RenderGpuTimestampRing>()
            .add_systems(
                Render,
                harvest_gpu_timestamps_system.after(RenderSystems::Render),
            )
            .add_systems(
                RenderGraph,
                begin_gpu_frame_timestamp_system
                    .in_set(RenderGraphSystems::Begin)
                    .before(RenderGraphSystems::Render),
            )
            .add_systems(
                RenderGraph,
                end_gpu_frame_timestamp_system
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
            );
    }
}

fn begin_gpu_frame_timestamp_system(
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    bridge: Res<GpuTimestampBridge>,
    mut ring: ResMut<RenderGpuTimestampRing>,
    mut pending_buffers: ResMut<PendingCommandBuffers>,
) {
    ring.ensure_initialized(&render_device, &render_queue);
    bridge.0.publish_availability(ring.availability);
    if ring.availability != GpuTimingAvailability::Available {
        return;
    }

    ring.active_slot = None;
    let Some(slot_index) = ring.take_free_slot() else {
        bridge.0.render_dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };

    let submission_id = ring.next_submission_id;
    ring.next_submission_id = ring.next_submission_id.saturating_add(1);
    let epoch = bridge.0.current_epoch();

    let mut encoder = render_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("usdhub_gpu_timestamp_begin"),
    });
    let slot = &ring.slots[slot_index];
    if ring.supports_encoder_writes {
        encoder.write_timestamp(&slot.query_set, 0);
    } else {
        let _pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("usdhub_gpu_timestamp_begin_pass"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &slot.query_set,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: None,
            }),
        });
    }
    pending_buffers.push_encoder(encoder, "gpu_timestamp_begin");
    ring.active_slot = Some((slot_index, submission_id, epoch));
}

fn end_gpu_frame_timestamp_system(
    render_device: Res<RenderDevice>,
    mut ring: ResMut<RenderGpuTimestampRing>,
    mut pending_buffers: ResMut<PendingCommandBuffers>,
) {
    let Some((slot_index, submission_id, epoch)) = ring.active_slot.take() else {
        return;
    };

    let supports_encoder_writes = ring.supports_encoder_writes;
    let slot = &mut ring.slots[slot_index];
    let mut encoder = render_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("usdhub_gpu_timestamp_end"),
    });
    if supports_encoder_writes {
        encoder.write_timestamp(&slot.query_set, 1);
    } else {
        let _pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("usdhub_gpu_timestamp_end_pass"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &slot.query_set,
                beginning_of_pass_write_index: None,
                end_of_pass_write_index: Some(1),
            }),
        });
    }
    encoder.resolve_query_set(&slot.query_set, 0..2, &slot.resolve_buf, 0);
    encoder.copy_buffer_to_buffer(
        &slot.resolve_buf,
        0,
        &slot.readback_buf,
        0,
        TIMESTAMP_BUFFER_BYTES,
    );

    let status = Arc::new(AtomicU8::new(MAP_PENDING));
    let status_for_callback = status.clone();
    encoder.map_buffer_on_submit(&slot.readback_buf, MapMode::Read, .., move |result| {
        status_for_callback.store(
            if result.is_ok() {
                MAP_READY
            } else {
                MAP_FAILED
            },
            Ordering::Release,
        );
    });
    pending_buffers.push_encoder(encoder, "gpu_timestamp_end");
    slot.state = TimestampSlotState::InFlight {
        submission_id,
        epoch,
        status,
    };
}

fn harvest_gpu_timestamps_system(
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    bridge: Res<GpuTimestampBridge>,
    mut ring: ResMut<RenderGpuTimestampRing>,
) {
    if ring.availability != GpuTimingAvailability::Available || ring.slots.is_empty() {
        return;
    }
    let period_ns = render_queue.get_timestamp_period();
    if !period_ns.is_finite() || period_ns <= 0.0 {
        ring.availability = GpuTimingAvailability::Unavailable {
            reason: GpuTimingUnavailableReason::InvalidTimestampPeriod,
        };
        bridge.0.publish_availability(ring.availability);
        return;
    }

    let _ = render_device.poll(PollType::Poll);

    for slot in &mut ring.slots {
        match slot.state.poll_harvest() {
            SlotHarvestAction::StillPending => continue,
            SlotHarvestAction::ReadAndUnmap {
                submission_id,
                epoch,
            } => {
                let decoded = slot
                    .readback_buf
                    .slice(..)
                    .get_mapped_range()
                    .ok()
                    .and_then(|mapped| {
                        let bytes: &[u8; 16] = mapped
                            .get(..TIMESTAMP_BUFFER_BYTES as usize)?
                            .try_into()
                            .ok()?;
                        decode_frame_duration_ms(bytes, period_ns)
                    });
                slot.readback_buf.unmap();
                match decoded {
                    Some(duration_ms) => {
                        bridge.0.push_completion(submission_id, epoch, duration_ms);
                    }
                    None => {
                        bridge.0.render_invalid.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            SlotHarvestAction::FailedRelease => {
                bridge.0.render_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn sync_gpu_timestamp_epoch_system(
    stage_info: Option<Res<StageInfo>>,
    bridge: Option<Res<GpuTimestampBridge>>,
    mut collector: ResMut<GpuTimestampCollector>,
) {
    if let Some(stage_info) = stage_info {
        collector.sync_scene_epoch(stage_info.activation_generation);
    }
    let Some(bridge) = bridge else {
        return;
    };

    if let Ok(availability) = bridge.0.render_availability.lock() {
        collector.apply_device_availability(*availability);
    }

    let epoch = collector.current_epoch();
    bridge
        .0
        .scene_epoch
        .store(epoch.scene_epoch, Ordering::Release);
    bridge
        .0
        .device_epoch
        .store(epoch.device_epoch, Ordering::Release);

    let render_drops = bridge.0.render_dropped.swap(0, Ordering::AcqRel);
    if render_drops > 0 {
        collector.record_render_drops(render_drops);
    }
    let render_invalid = bridge.0.render_invalid.swap(0, Ordering::AcqRel);
    if render_invalid > 0 {
        collector.record_render_invalid(render_invalid);
    }

    if let Ok(mut queue) = bridge.0.pending_completions.lock() {
        while let Some((submission_id, sample_epoch, duration_ms)) = queue.pop_front() {
            match collector.record_completion(submission_id, sample_epoch, duration_ms) {
                TimestampRecordOutcome::Recorded => {}
                TimestampRecordOutcome::RetiredStaleEpoch => {
                    bevy::log::debug!(
                        "retired stale GPU timestamp submission {submission_id} for epoch {sample_epoch:?}"
                    );
                }
                TimestampRecordOutcome::RejectedUnavailable
                | TimestampRecordOutcome::RejectedInvalid => {
                    bevy::log::debug!(
                        "rejected GPU timestamp submission {submission_id} (availability={:?})",
                        collector.availability()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/diagnostics/performance/gpu_timestamps_tests.rs"]
mod tests;
