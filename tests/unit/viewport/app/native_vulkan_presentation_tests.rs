use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, S_OK};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::core::HRESULT;

use super::*;

const DXGI_STATUS_OCCLUDED: HRESULT = HRESULT(0x087A_0001);

struct ClosureDriver<P, F> {
    present: P,
    flush: F,
}

impl<P, F> SwapchainPresentDriver for ClosureDriver<P, F>
where
    P: FnMut() -> HRESULT,
    F: FnMut(),
{
    fn present_once(&mut self) -> HRESULT {
        (self.present)()
    }

    fn flush_d3d(&mut self) {
        (self.flush)();
    }
}

#[test]
fn busy_present_retains_pending_backbuffer_and_retries_on_steady_state_idle_tick() {
    let id = FrameIdentity {
        configuration: 4,
        activation: 2,
        serial: 11,
    };
    let mut ready_slots = [Some(id), None, None];
    let mut pending_backbuffer = None;
    let mut frame_permit = true;
    let mut last_consumed = 10;
    let mut recovery_required = false;

    let (action, obsolete) = select_presentation_action(
        &mut ready_slots,
        &mut pending_backbuffer,
        4,
        2,
        last_consumed,
    );
    assert_eq!(
        action,
        BackbufferPresentAction::CopyReadySlot {
            index: 0,
            identity: id,
        }
    );
    assert_eq!(obsolete, 0);

    // Simulate slot transitioned to D3dPending after CopyResource, then single-shot
    // Present returning DXGI_ERROR_WAS_STILL_DRAWING.
    ready_slots[0] = None;
    let mut flush_calls = 0usize;
    let mut driver = ClosureDriver {
        present: || DXGI_ERROR_WAS_STILL_DRAWING,
        flush: || flush_calls += 1,
    };
    let first = execute_swapchain_present_with_retry(
        id,
        &mut pending_backbuffer,
        &mut frame_permit,
        &mut last_consumed,
        &mut recovery_required,
        None,
        &mut driver,
    )
    .expect("busy DXGI Present must defer without error");
    assert_eq!(first.outcome, NativePresentOutcome::Deferred);
    assert_eq!(first.busy_retries, 1);
    assert_eq!(flush_calls, 1);
    assert_eq!(pending_backbuffer, Some(id));
    assert!(
        frame_permit,
        "frame latency permit stays reserved until Present succeeds"
    );
    assert_eq!(last_consumed, 10);
    assert!(!recovery_required);

    // On a subsequent idle tick with no Ready slots, selection must choose
    // RetryPendingBackbuffer for the retained backbuffer frame.
    let (retry_action, retry_obsolete) = select_presentation_action(
        &mut ready_slots,
        &mut pending_backbuffer,
        4,
        2,
        last_consumed,
    );
    assert_eq!(
        retry_action,
        BackbufferPresentAction::RetryPendingBackbuffer(id)
    );
    assert_eq!(retry_obsolete, 0);

    // Once DXGI accepts Present on the idle tick, pending_backbuffer clears,
    // permit is consumed, and last_consumed advances.
    let mut driver = ClosureDriver {
        present: || S_OK,
        flush: || flush_calls += 1,
    };
    let second = execute_swapchain_present_with_retry(
        id,
        &mut pending_backbuffer,
        &mut frame_permit,
        &mut last_consumed,
        &mut recovery_required,
        None,
        &mut driver,
    )
    .expect("retry Present succeeds");
    assert_eq!(second.outcome, NativePresentOutcome::Submitted);
    assert_eq!(second.busy_retries, 0);
    assert_eq!(flush_calls, 1);
    assert_eq!(pending_backbuffer, None);
    assert!(!frame_permit);
    assert_eq!(last_consumed, 11);

    // Subsequent idle tick sees no remaining work to present.
    let (idle_action, _) = select_presentation_action(
        &mut ready_slots,
        &mut pending_backbuffer,
        4,
        2,
        last_consumed,
    );
    assert_eq!(idle_action, BackbufferPresentAction::None);
}

#[test]
fn bounded_flush_retries_was_still_drawing_and_positive_status_within_budget() {
    let id = FrameIdentity {
        configuration: 1,
        activation: 1,
        serial: 5,
    };
    let mut pending_backbuffer = None;
    let mut frame_permit = true;
    let mut last_consumed = 4;
    let mut recovery_required = false;

    let mut attempts = 0usize;
    let mut flushes = 0usize;
    let started = Instant::now();
    let deadline = started + FLUSH_DXGI_LATENCY_TIMEOUT;
    let mut driver = ClosureDriver {
        present: || {
            attempts += 1;
            match attempts {
                1 => DXGI_ERROR_WAS_STILL_DRAWING,
                2 => DXGI_STATUS_OCCLUDED,
                _ => S_OK,
            }
        },
        flush: || flushes += 1,
    };
    let report = execute_swapchain_present_with_retry(
        id,
        &mut pending_backbuffer,
        &mut frame_permit,
        &mut last_consumed,
        &mut recovery_required,
        Some(deadline),
        &mut driver,
    )
    .expect("bounded retry succeeds once DXGI accepts Present");

    assert_eq!(report.outcome, NativePresentOutcome::Submitted);
    assert_eq!(report.busy_retries, 1);
    assert_eq!(report.nonpresent_statuses, 1);
    assert_eq!(attempts, 3);
    assert_eq!(
        flushes, 1,
        "D3D11 Flush must run once on first rejected Present rather than spamming every retry"
    );
    assert_eq!(pending_backbuffer, None);
    assert!(!frame_permit);
    assert_eq!(last_consumed, 5);
    assert!(!recovery_required);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "bounded retry must complete promptly inside latency budget"
    );
}

#[test]
fn bounded_flush_timeout_retains_pending_backbuffer_for_later_retry() {
    let id = FrameIdentity {
        configuration: 2,
        activation: 3,
        serial: 9,
    };
    let mut pending_backbuffer = None;
    let mut frame_permit = true;
    let mut last_consumed = 8;
    let mut recovery_required = false;

    let mut attempts = 0usize;
    let started = Instant::now();
    let deadline = started + Duration::from_millis(6);
    let mut driver = ClosureDriver {
        present: || {
            attempts += 1;
            DXGI_ERROR_WAS_STILL_DRAWING
        },
        flush: || {},
    };
    let report = execute_swapchain_present_with_retry(
        id,
        &mut pending_backbuffer,
        &mut frame_permit,
        &mut last_consumed,
        &mut recovery_required,
        Some(deadline),
        &mut driver,
    )
    .expect("exhausted retry budget defers cleanly");

    assert_eq!(report.outcome, NativePresentOutcome::Deferred);
    assert!(
        attempts >= 2,
        "must perform bounded retries before expiring"
    );
    assert_eq!(report.busy_retries, attempts as u64);
    assert_eq!(pending_backbuffer, Some(id));
    assert!(frame_permit);
    assert_eq!(last_consumed, 8);
    assert!(!recovery_required);
}

#[test]
fn newer_ready_slot_supersedes_pending_backbuffer_and_older_slot_is_freed() {
    let pending = FrameIdentity {
        configuration: 3,
        activation: 1,
        serial: 20,
    };
    let older_ready = FrameIdentity {
        configuration: 3,
        activation: 1,
        serial: 19,
    };
    let newer_ready = FrameIdentity {
        configuration: 3,
        activation: 1,
        serial: 22,
    };

    // Older ready slot must be discarded while pending_backbuffer wins.
    let mut slots_with_older = [Some(older_ready), None, None];
    let mut pending_slot = Some(pending);
    let (action_older, obsolete_older) =
        select_presentation_action(&mut slots_with_older, &mut pending_slot, 3, 1, 15);
    assert_eq!(
        action_older,
        BackbufferPresentAction::RetryPendingBackbuffer(pending)
    );
    assert_eq!(obsolete_older, 1);
    assert_eq!(slots_with_older, [None, None, None]);
    assert_eq!(pending_slot, Some(pending));

    // Strictly newer ready slot supersedes pending_backbuffer and frees older ready siblings.
    let mut slots_with_newer = [Some(older_ready), Some(newer_ready), None];
    let mut pending_slot = Some(pending);
    let (action_newer, obsolete_newer) =
        select_presentation_action(&mut slots_with_newer, &mut pending_slot, 3, 1, 15);
    assert_eq!(
        action_newer,
        BackbufferPresentAction::CopyReadySlot {
            index: 1,
            identity: newer_ready,
        }
    );
    assert_eq!(obsolete_newer, 1);
    assert_eq!(slots_with_newer, [None, Some(newer_ready), None]);
}

#[test]
fn stale_configuration_activation_consumed_serial_and_present_error_clear_pending_backbuffer() {
    let pending = FrameIdentity {
        configuration: 5,
        activation: 2,
        serial: 30,
    };
    let mut empty = [None, None, None];

    // Mismatched configuration (resize/reconfigure) clears pending_backbuffer.
    let mut pending_resize = Some(pending);
    let (action, _) = select_presentation_action(&mut empty, &mut pending_resize, 6, 2, 25);
    assert_eq!(action, BackbufferPresentAction::None);
    assert_eq!(pending_resize, None);

    // Mismatched activation (stage switch) clears pending_backbuffer.
    let mut pending_activation = Some(pending);
    let (action, _) = select_presentation_action(&mut empty, &mut pending_activation, 5, 3, 25);
    assert_eq!(action, BackbufferPresentAction::None);
    assert_eq!(pending_activation, None);

    // Already-consumed serial clears pending_backbuffer.
    let mut pending_consumed = Some(pending);
    let (action, _) = select_presentation_action(&mut empty, &mut pending_consumed, 5, 2, 30);
    assert_eq!(action, BackbufferPresentAction::None);
    assert_eq!(pending_consumed, None);

    // Negative HRESULT error clears pending_backbuffer and marks recovery_required.
    let mut pending_error = Some(pending);
    let mut frame_permit = true;
    let mut last_consumed = 25;
    let mut recovery_required = false;
    let mut driver = ClosureDriver {
        present: || E_FAIL,
        flush: || {},
    };
    let err = execute_swapchain_present_with_retry(
        pending,
        &mut pending_error,
        &mut frame_permit,
        &mut last_consumed,
        &mut recovery_required,
        Some(Instant::now() + FLUSH_DXGI_LATENCY_TIMEOUT),
        &mut driver,
    )
    .expect_err("negative HRESULT must propagate as presentation error");
    assert_eq!(err.kind(), NativeErrorKind::Presentation);
    assert_eq!(pending_error, None);
    assert!(recovery_required);
    assert_eq!(last_consumed, 25);
}
