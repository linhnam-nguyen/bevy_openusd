//! Generation-bound contract between selection presentation and the render world.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use bevy::camera::{MainPassResolutionOverride, NormalizedRenderTarget};
use bevy::prelude::*;
use viewport_protocol::SceneAnchor;

// One full-screen mask/composite per admitted group, reusing one mask texture.
// This bounds the additional passes independently of the size of each group.
// Excess groups are color-highlighted, not silently merged or discarded.
pub(super) const MAX_GROUPS: usize = 8;
pub(super) type GroupMask = u8;

pub(super) fn group_bit(slot: usize) -> GroupMask {
    if slot < MAX_GROUPS { 1u8 << slot } else { 0 }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CoverageView {
    pub entity: Entity,
    pub target: Option<NormalizedRenderTarget>,
    pub samples: u32,
    pub size: Option<UVec2>,
    pub origin: UVec2,
    pub internal_size: Option<UVec2>,
    pub scale_bits: u32,
}

impl CoverageView {
    pub fn from_camera(
        entity: Entity,
        camera: &Camera,
        target: Option<NormalizedRenderTarget>,
        msaa: Option<&Msaa>,
        resolution: Option<&MainPassResolutionOverride>,
    ) -> Self {
        Self {
            entity,
            target,
            samples: msaa.map_or(0, |msaa| msaa.samples()),
            size: camera.physical_viewport_size(),
            origin: camera
                .viewport
                .as_ref()
                .map_or(UVec2::ZERO, |v| v.physical_position),
            internal_size: resolution.map(|resolution| resolution.0),
            scale_bits: camera.target_scaling_factor().unwrap_or(1.0).to_bits(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CoverageKey {
    pub selection: u64,
    pub projection: u64,
    pub scene: (u64, u64),
    pub views: Vec<CoverageView>,
    pub normal_color: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CoverageRequest {
    pub epoch: u64,
    pub key: CoverageKey,
    pub groups: Vec<SceneAnchor>,
}

impl CoverageRequest {
    pub fn all(&self) -> GroupMask {
        (0..self.groups.len()).fold(0, |mask, slot| mask | group_bit(slot))
    }

    pub fn bit_for(&self, anchor: &SceneAnchor) -> GroupMask {
        self.groups
            .iter()
            .position(|group| group == anchor)
            .map_or(0, group_bit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverageResult {
    epoch: u64,
    sequence: u64,
    ready: GroupMask,
}

/// The renderer may run on another thread. Only the latest complete frame's
/// small result crosses this boundary; no ECS references or GPU data do.
#[derive(Resource, Clone, Default)]
pub(crate) struct SelectionOutlineCoverage(Arc<Mutex<Option<CoverageResult>>>);

impl SelectionOutlineCoverage {
    pub(super) fn ready_for(&self, request: &CoverageRequest) -> Option<(u64, GroupMask)> {
        self.0.lock().ok().and_then(|result| {
            result
                .as_ref()
                .filter(|result| result.epoch == request.epoch)
                .map(|result| (result.sequence, result.ready & request.all()))
        })
    }

    pub(super) fn publish(&self, request: &CoverageRequest, ready: GroupMask) {
        if let Ok(mut result) = self.0.lock() {
            // An obsolete render-world frame cannot replace a newer request.
            if result.as_ref().is_none_or(|old| old.epoch <= request.epoch) {
                let sequence = result
                    .as_ref()
                    .filter(|old| old.epoch == request.epoch)
                    .map_or(0, |old| old.sequence.saturating_add(1));
                *result = Some(CoverageResult {
                    epoch: request.epoch,
                    sequence,
                    ready: ready & request.all(),
                });
            }
        }
    }
}

/// Exact per-request slot assignments and application-side readiness.
/// Empty candidates invalidate a previous request instead of reusing it later.
#[derive(Debug, Default)]
pub(super) struct CoverageState {
    epoch: u64,
    pub request: Option<CoverageRequest>,
    pub accepted: GroupMask,
    last_sequence: Option<u64>,
    retry_delay: [u8; MAX_GROUPS],
    retry_remaining: [u8; MAX_GROUPS],
}

impl CoverageState {
    pub fn reconcile(
        &mut self,
        key: CoverageKey,
        mut candidates: Vec<SceneAnchor>,
        mailbox: Option<&SelectionOutlineCoverage>,
    ) {
        candidates.truncate(MAX_GROUPS);
        if candidates.is_empty() || mailbox.is_none() {
            self.request = None;
            self.accepted = 0;
            return;
        }
        if self
            .request
            .as_ref()
            .is_none_or(|request| request.key != key || request.groups != candidates)
        {
            let Some(epoch) = self.epoch.checked_add(1) else {
                self.request = None;
                self.accepted = 0;
                return;
            };
            self.epoch = epoch;
            self.accepted = 0;
            self.last_sequence = None;
            self.retry_delay = [0; MAX_GROUPS];
            self.retry_remaining = [0; MAX_GROUPS];
            self.request = Some(CoverageRequest {
                epoch: self.epoch,
                key,
                groups: candidates,
            });
        }
        let Some((sequence, ready)) = self
            .request
            .as_ref()
            .zip(mailbox)
            .and_then(|(request, mailbox)| mailbox.ready_for(request))
        else {
            self.accepted = 0;
            return;
        };
        if self.last_sequence == Some(sequence) {
            return;
        }
        self.last_sequence = Some(sequence);
        // Releasing forced tint may expose an original pipeline that is still
        // preparing. If that trial fails, retain tint while probing and back
        // off subsequent releases. Only distinct complete render frames count.
        for slot in 0..MAX_GROUPS {
            let bit = group_bit(slot);
            if ready & bit == 0 {
                if self.accepted & bit != 0 {
                    self.retry_delay[slot] = self.retry_delay[slot].saturating_mul(2).clamp(4, 64);
                    self.retry_remaining[slot] = self.retry_delay[slot];
                }
                self.accepted &= !bit;
            } else if self.retry_remaining[slot] != 0 {
                self.retry_remaining[slot] -= 1;
            } else {
                self.accepted |= bit;
            }
        }
    }

    pub fn accepts(&self, group: &SceneAnchor) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| request.bit_for(group) & self.accepted != 0)
    }
}

/// The sorted phase is unbatched; only these contiguous ranges participate in
/// a group's pass. Shared parent/child meshes participate in both passes.
pub(super) fn group_ranges(
    items: impl Iterator<Item = GroupMask>,
    bit: GroupMask,
) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for (index, groups) in items.enumerate() {
        if groups & bit == 0 {
            continue;
        }
        if let Some(last) = ranges.last_mut().filter(|last| last.end == index) {
            last.end += 1;
        } else {
            ranges.push(index..index + 1);
        }
    }
    ranges
}
