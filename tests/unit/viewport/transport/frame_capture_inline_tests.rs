use super::{
    FrameCaptureSink, FrameReadbackCorrelation, MAX_PENDING_READBACK_TRACES,
    dispatch_readback_frame, unpack_rgba_readback,
};
use crate::app::headless::OffscreenTarget;
use bevy::prelude::Handle;
use bevy::render::renderer::RenderDevice;
use std::sync::mpsc::sync_channel;
use viewport_streaming::FrameTransportMetrics;

#[test]
fn render_identity_survives_asynchronous_readback_completion() {
    let metrics = FrameTransportMetrics::default();
    let mut correlation = FrameReadbackCorrelation::new(metrics);

    correlation.push_render_trace();
    correlation.push_render_trace();

    let first = correlation
        .take_readback_trace()
        .expect("first render trace must match first readback");
    let second = correlation
        .take_readback_trace()
        .expect("second render trace must match second readback");

    assert_eq!(first.sequence, 1);
    assert_eq!(second.sequence, 2);
    assert!(first.readback_timestamp_ns.is_some());
    assert!(second.readback_timestamp_ns.is_some());
}

#[test]
fn correlation_overflow_is_bounded_and_fails_closed() {
    let metrics = FrameTransportMetrics::default();
    let mut correlation = FrameReadbackCorrelation::new(metrics.clone());

    for _ in 0..=MAX_PENDING_READBACK_TRACES {
        correlation.push_render_trace();
    }

    assert!(correlation.pending.len() <= MAX_PENDING_READBACK_TRACES);
    assert!(correlation.take_readback_trace().is_none());
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.readback_correlation_overflows, 1);
    assert_eq!(
        snapshot.readback_correlation_high_water as usize,
        MAX_PENDING_READBACK_TRACES
    );
    assert_eq!(snapshot.readback_identity_misses, 0);
}

#[test]
fn strips_gpu_row_padding_from_rgba_readback() {
    let width = 130;
    let height = 2;
    let row_bytes = width * 4;
    let aligned_row_bytes = RenderDevice::align_copy_bytes_per_row(row_bytes as usize);
    let mut data = vec![0u8; aligned_row_bytes * height as usize];
    data[..row_bytes as usize].fill(1);
    data[aligned_row_bytes..aligned_row_bytes + row_bytes as usize].fill(2);

    let (rgba, repacked) =
        unpack_rgba_readback(data, width, height).expect("padded readback is valid");

    assert_eq!(rgba.len(), row_bytes as usize * height as usize);
    assert!(rgba[..row_bytes as usize].iter().all(|byte| *byte == 1));
    assert!(rgba[row_bytes as usize..].iter().all(|byte| *byte == 2));
    assert!(repacked);
}

#[test]
fn compacts_padded_rows_without_changing_the_frame_bytes() {
    let width = 130;
    let height = 3;
    let row_bytes = width * 4;
    let aligned_row_bytes = RenderDevice::align_copy_bytes_per_row(row_bytes as usize);
    let mut data = vec![0u8; aligned_row_bytes * height as usize];
    for row in 0..height as usize {
        let start = row * aligned_row_bytes;
        data[start..start + row_bytes as usize].fill((row + 3) as u8);
    }
    let original_capacity = data.capacity();

    let (rgba, repacked) =
        unpack_rgba_readback(data, width, height).expect("padded readback is valid");

    assert!(repacked);
    assert_eq!(rgba.capacity(), original_capacity);
    for row in 0..height as usize {
        let start = row * row_bytes as usize;
        assert!(
            rgba[start..start + row_bytes as usize]
                .iter()
                .all(|byte| *byte == (row + 3) as u8)
        );
    }
}

#[test]
fn keeps_aligned_rgba_readback_unchanged() {
    let width = 64;
    let height = 2;
    let data = vec![7u8; width as usize * height as usize * 4];

    assert_eq!(
        unpack_rgba_readback(data.clone(), width, height),
        Some((data, false))
    );
}

#[test]
fn correlation_recovers_after_overflow_while_rendering_continues() {
    let metrics = FrameTransportMetrics::default();
    let mut correlation = FrameReadbackCorrelation::new(metrics);

    for _ in 0..(MAX_PENDING_READBACK_TRACES + 3) {
        correlation.push_render_trace();
    }

    // Drain the 3 evicted completions while rendering keeps submitting new
    // frames once backlog drops below capacity.
    assert!(correlation.take_readback_trace().is_none());
    assert!(correlation.take_readback_trace().is_none());
    assert!(correlation.take_readback_trace().is_none());

    // Continue rendering while prior frames are still in flight.
    let recovered = correlation
        .take_readback_trace()
        .expect("correlation must recover after evicted readbacks drain");
    assert_eq!(recovered.sequence, 4);
    assert!(recovered.readback_timestamp_ns.is_some());

    correlation.push_render_trace();
    let next = correlation
        .take_readback_trace()
        .expect("subsequent completions remain correlated while rendering continues");
    assert_eq!(next.sequence, 5);
}

#[test]
fn dispatch_readback_frame_delivers_video_frame_on_identity_miss() {
    let metrics = FrameTransportMetrics::default();
    let mut correlation = FrameReadbackCorrelation::new(metrics.clone());
    for _ in 0..=MAX_PENDING_READBACK_TRACES {
        correlation.push_render_trace();
    }

    let (sender, receiver) = sync_channel(2);
    let sink = FrameCaptureSink { sender };
    let target = OffscreenTarget {
        image_handle: Handle::default(),
        width: 64,
        height: 2,
        generation: 2,
    };
    let rgba = vec![9u8; 64 * 2 * 4];

    dispatch_readback_frame(
        rgba.clone(),
        &sink,
        &target,
        &mut correlation,
        &metrics,
        None,
    );

    let frame = receiver
        .try_recv()
        .expect("uncorrelated readback must still deliver rendered pixels");
    assert_eq!(frame.width, 64);
    assert_eq!(frame.height, 2);
    assert_eq!(frame.generation, 2);
    assert_eq!(&*frame.rgba, rgba.as_slice());
    assert_eq!(frame.trace.readback_timestamp_ns, None);

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.readback_identity_misses, 1);
    assert_eq!(snapshot.queued_frames, 1);
    assert_eq!(snapshot.render_to_readback_avg_ms, None);
}
