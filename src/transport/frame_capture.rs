//! GPU Frame Readback system for Bevy headless offscreen rendering.
//!
//! Captures rendered pixel buffers from the offscreen `Image` asset each frame
//! and forwards raw RGBA frames into a channel for the WebRTC video encoding pipeline.

use crate::app::headless::OffscreenTarget;
use bevy::prelude::*;
use bevy::render::gpu_readback::{Readback, ReadbackComplete};
use bevy::render::renderer::RenderDevice;
use std::collections::VecDeque;
use std::sync::{Arc, mpsc::SyncSender};
use viewport_streaming::{FrameTrace, FrameTransportMetrics, VideoFrame};

const MAX_PENDING_READBACK_TRACES: usize = 8;

/// Channel sink resource for pushing rendered video frames to the WebRTC encoder.
#[derive(Resource)]
pub struct FrameCaptureSink {
    pub sender: SyncSender<VideoFrame>,
}

#[derive(Resource, Clone)]
pub(crate) struct FrameTransportResource(pub FrameTransportMetrics);

/// FIFO correlation between a render-start identity and Bevy's asynchronous
/// readback completion stream. Bevy submits one readback for this entity per
/// render frame and drains completions in submission order.
#[derive(Resource)]
pub(crate) struct FrameReadbackCorrelation {
    metrics: FrameTransportMetrics,
    pending: VecDeque<FrameTrace>,
    in_flight_readbacks: usize,
    unmatched_readbacks: usize,
}

impl FrameReadbackCorrelation {
    pub(crate) fn new(metrics: FrameTransportMetrics) -> Self {
        Self {
            metrics,
            pending: VecDeque::with_capacity(MAX_PENDING_READBACK_TRACES),
            in_flight_readbacks: 0,
            unmatched_readbacks: 0,
        }
    }

    pub(crate) fn push_render_trace(&mut self) {
        self.in_flight_readbacks = self.in_flight_readbacks.saturating_add(1);
        if self.pending.len() >= MAX_PENDING_READBACK_TRACES {
            self.metrics.record_readback_correlation_overflow();
            self.metrics
                .record_readback_correlation_high_water(self.pending.len());
            // Keep the FIFO bounded by evicting only the oldest tracked trace
            // into `unmatched_readbacks`. Evicted completions fail closed
            // (`None`) so pixels are never paired with the wrong render
            // identity, while newer submissions remain tracked so exact FIFO
            // correlation recovers automatically once the overflow drains.
            if self.pending.pop_front().is_some() {
                self.unmatched_readbacks = self.unmatched_readbacks.saturating_add(1);
            }
        }
        self.pending.push_back(self.metrics.next_render_trace());
        self.metrics
            .record_readback_correlation_high_water(self.pending.len());
    }

    pub(crate) fn take_readback_trace(&mut self) -> Option<FrameTrace> {
        if self.in_flight_readbacks == 0 {
            return None;
        }
        self.in_flight_readbacks -= 1;
        if self.unmatched_readbacks > 0 {
            self.unmatched_readbacks -= 1;
            return None;
        }
        self.pending
            .pop_front()
            .map(|trace| self.metrics.mark_readback_complete(trace))
    }
}

/// Frame capture plugin that registers the frame extraction system in the render schedule.
pub struct FrameCapturePlugin {
    pub sender: SyncSender<VideoFrame>,
    pub metrics: FrameTransportMetrics,
}

impl Plugin for FrameCapturePlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(FrameCaptureSink {
            sender: self.sender.clone(),
        })
        .insert_resource(FrameTransportResource(self.metrics.clone()))
        .insert_resource(FrameReadbackCorrelation::new(self.metrics.clone()))
        .add_systems(Startup, setup_frame_readback);
    }
}

fn setup_frame_readback(
    mut commands: Commands,
    target: Res<OffscreenTarget>,
    metrics: Res<FrameTransportResource>,
) {
    let metrics = metrics.0.clone();
    commands
        .spawn(Readback::texture(target.image_handle.clone()))
        .observe(
            move |mut event: On<ReadbackComplete>,
                  sink: Res<FrameCaptureSink>,
                  target: Res<OffscreenTarget>,
                  mut correlation: ResMut<FrameReadbackCorrelation>,
                  mut counters: Option<
                ResMut<crate::diagnostics::performance::RendererCounters>,
            >| {
                let data = std::mem::take(&mut event.event_mut().data);
                dispatch_readback_frame(
                    data,
                    &sink,
                    &target,
                    &mut correlation,
                    &metrics,
                    counters.as_deref_mut(),
                );
            },
        );
}

fn dispatch_readback_frame(
    data: Vec<u8>,
    sink: &FrameCaptureSink,
    target: &OffscreenTarget,
    correlation: &mut FrameReadbackCorrelation,
    metrics: &FrameTransportMetrics,
    mut counters: Option<&mut crate::diagnostics::performance::RendererCounters>,
) {
    let trace = match correlation.take_readback_trace() {
        Some(trace) => trace,
        None => {
            metrics.record_readback_identity_miss();
            // Forward rendered pixels even when trace correlation missed or is
            // draining an overflow, without fabricating a render-to-readback
            // latency sample (`readback_timestamp_ns` stays `None`).
            metrics.next_render_trace()
        }
    };
    metrics.record_readback_completion();
    if data.is_empty() {
        metrics.record_invalid_readback();
        return;
    }

    let readback_bytes = data.len();
    let Some((rgba, repacked)) = unpack_rgba_readback(data, target.width, target.height) else {
        let row_bytes = (target.width as usize).saturating_mul(4);
        let aligned_row_bytes = RenderDevice::align_copy_bytes_per_row(row_bytes);
        metrics.record_invalid_readback();
        bevy::log::debug!(
            "[viewport-frame-capture] dropping {}-byte readback for {}x{} target (expected {} padded bytes)",
            readback_bytes,
            target.width,
            target.height,
            aligned_row_bytes.saturating_mul(target.height as usize)
        );
        return;
    };

    metrics.record_captured(readback_bytes, repacked);
    let frame = VideoFrame {
        rgba: Arc::new(rgba),
        width: target.width,
        height: target.height,
        generation: target.generation,
        trace,
    };

    if let Some(counters) = counters.as_deref_mut() {
        counters.captured_frames += 1;
    }

    if sink.sender.try_send(frame).is_err() {
        metrics.record_queue_full_drop();
        if let Some(counters) = counters {
            counters.frame_queue_drops += 1;
        }
    } else {
        metrics.record_queued(trace);
    }
}

fn unpack_rgba_readback(mut data: Vec<u8>, width: u32, height: u32) -> Option<(Vec<u8>, bool)> {
    if width == 0 || height == 0 {
        return None;
    }

    let row_bytes = (width as usize).checked_mul(4)?;
    let aligned_row_bytes = RenderDevice::align_copy_bytes_per_row(row_bytes);
    let expected_bytes = aligned_row_bytes.checked_mul(height as usize)?;
    if data.len() != expected_bytes {
        return None;
    }

    if aligned_row_bytes == row_bytes {
        return Some((data, false));
    }

    // The GPU allocation already owns all bytes. Compact rows in place so a
    // padded readback does not create a second full-frame allocation. The
    // overlapping copy is safe because `copy_within` handles source/dest
    // overlap and rows are moved from the front towards the back.
    for row_index in 1..height as usize {
        let source_start = row_index * aligned_row_bytes;
        let destination_start = row_index * row_bytes;
        data.copy_within(source_start..source_start + row_bytes, destination_start);
    }
    data.truncate(row_bytes * height as usize);
    Some((data, true))
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/transport/frame_capture_inline_tests.rs"]
mod tests;
