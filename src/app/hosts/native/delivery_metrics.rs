//! Truthful native viewport frame-delivery diagnostics.
//!
//! Tracks direct shared GPU texture presentation counts, zero CPU copy bytes,
//! deferred attempts, and acknowledged display generations without altering
//! host admission or acknowledgement semantics.

use std::time::Instant;

use bevy::prelude::Resource;
use serde::{Deserialize, Serialize};

/// Authoritative presentation transport route for the native viewport host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeDeliveryRoute {
    /// Direct GPU texture sharing with zero CPU pixel readback.
    SharedGpuTexture,
}

/// Immutable diagnostic snapshot of native viewport presentation delivery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct NativeDeliverySnapshot {
    pub(crate) route: NativeDeliveryRoute,
    pub(crate) submitted_frames: u64,
    pub(crate) deferred_frames: u64,
    pub(crate) displayed_ack_generation: Option<u64>,
    pub(crate) displayed_ack_activation: Option<u64>,
    pub(crate) cpu_copy_bytes: u64,
    pub(crate) first_presented_ack_ms: Option<f64>,
}

/// Runtime resource owned by the native host tracking presentation route and
/// display-acknowledgement milestones without altering admission semantics.
#[derive(Resource, Debug, Clone)]
pub(crate) struct NativeDeliveryMetrics {
    started_at: Instant,
    route: NativeDeliveryRoute,
    submitted_frames: u64,
    deferred_frames: u64,
    displayed_ack_generation: Option<u64>,
    displayed_ack_activation: Option<u64>,
    cpu_copy_bytes: u64,
    first_presented_ack_ms: Option<f64>,
}

impl NativeDeliveryMetrics {
    pub(crate) fn new(route: NativeDeliveryRoute) -> Self {
        Self {
            started_at: Instant::now(),
            route,
            submitted_frames: 0,
            deferred_frames: 0,
            displayed_ack_generation: None,
            displayed_ack_activation: None,
            cpu_copy_bytes: 0,
            first_presented_ack_ms: None,
        }
    }

    /// Records a submitted shared GPU presentation that passed host
    /// acknowledgement. CPU copy bytes remain strictly zero on the shared GPU
    /// texture path.
    pub(crate) fn record_submitted(&mut self, target_generation: u64, activation_generation: u64) {
        self.submitted_frames = self.submitted_frames.saturating_add(1);
        self.displayed_ack_generation = Some(target_generation);
        self.displayed_ack_activation = Some(activation_generation);
        if self.first_presented_ack_ms.is_none() {
            self.first_presented_ack_ms = Some(self.started_at.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// Records a deferred present attempt without advancing the acknowledged
    /// display generation.
    pub(crate) fn record_deferred(&mut self) {
        self.deferred_frames = self.deferred_frames.saturating_add(1);
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> NativeDeliverySnapshot {
        NativeDeliverySnapshot {
            route: self.route,
            submitted_frames: self.submitted_frames,
            deferred_frames: self.deferred_frames,
            displayed_ack_generation: self.displayed_ack_generation,
            displayed_ack_activation: self.displayed_ack_activation,
            cpu_copy_bytes: self.cpu_copy_bytes,
            first_presented_ack_ms: self.first_presented_ack_ms,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_delivery_metrics_tests.rs"]
mod tests;
