//! Truthful native viewport frame-delivery diagnostics.
//!
//! Tracks direct shared GPU texture presentation counts, deferred attempts,
//! and acknowledged display generations against the shared session timing
//! origin without altering host admission or acknowledgement semantics.

use std::time::Instant;

use bevy::prelude::Resource;
use serde::{Deserialize, Serialize};

/// Immutable diagnostic snapshot of native viewport presentation delivery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct NativeDeliverySnapshot {
    pub(crate) submitted_frames: u64,
    pub(crate) deferred_frames: u64,
    pub(crate) displayed_ack_generation: Option<u64>,
    pub(crate) displayed_ack_activation: Option<u64>,
    pub(crate) first_presented_ack_ms: Option<f64>,
}

/// Runtime resource owned by the native host tracking presentation counts and
/// display-acknowledgement milestones without altering admission semantics.
#[derive(Resource, Debug, Clone)]
pub(crate) struct NativeDeliveryMetrics {
    started_at: Instant,
    submitted_frames: u64,
    deferred_frames: u64,
    displayed_ack_generation: Option<u64>,
    displayed_ack_activation: Option<u64>,
    first_presented_ack_ms: Option<f64>,
}

impl NativeDeliveryMetrics {
    pub(crate) fn with_origin(started_at: Instant) -> Self {
        Self {
            started_at,
            submitted_frames: 0,
            deferred_frames: 0,
            displayed_ack_generation: None,
            displayed_ack_activation: None,
            first_presented_ack_ms: None,
        }
    }

    /// Records a submitted shared GPU presentation that passed host
    /// acknowledgement.
    pub(crate) fn record_submitted(&mut self, target_generation: u64, activation_generation: u64) {
        self.submitted_frames = self.submitted_frames.saturating_add(1);
        self.displayed_ack_generation = Some(target_generation);
        self.displayed_ack_activation = Some(activation_generation);
        if self.first_presented_ack_ms.is_none() {
            self.first_presented_ack_ms = Some(
                Instant::now()
                    .saturating_duration_since(self.started_at)
                    .as_secs_f64()
                    * 1000.0,
            );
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
            submitted_frames: self.submitted_frames,
            deferred_frames: self.deferred_frames,
            displayed_ack_generation: self.displayed_ack_generation,
            displayed_ack_activation: self.displayed_ack_activation,
            first_presented_ack_ms: self.first_presented_ack_ms,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/app/native_delivery_metrics_tests.rs"]
mod tests;
