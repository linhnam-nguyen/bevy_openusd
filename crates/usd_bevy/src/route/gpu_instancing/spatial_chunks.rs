//! Spatial Morton chunk ordering, conservative `f64` chunk bounds, scale- and
//! translation-invariant spatial coherence healing (bounded outlier migration
//! and hysteretic Morton reclustering), coalesced dirty upload ranges, and
//! checked indirect draw arguments for [`super::UsdInstancedDraw`].

use std::collections::BTreeMap;
use std::mem;
use std::ops::Range;

use bevy::camera::primitives::Aabb;
use bevy::math::{DQuat, DVec3, Vec3, Vec4};
use bevy::platform::collections::{HashMap, HashSet};
use bevy::prelude::Component;
use bevy::render::render_resource::WgpuFeatures;
use bytemuck::{Pod, Zeroable};

use super::{GpuInstance, PackedRow};

const MORTON_AXIS_MAX: f64 = ((1u64 << 21) - 1) as f64;
const DEGENERATE_MEASURE_EPSILON: f64 = 1.0e-18;

/// Tolerance for recognizing rigid world translation or uniform scaling
/// without chunk bloat (zero migration / zero recluster fast path).
const RIGID_MOTION_SAH_TOLERANCE: f64 = 1.01;
const RIGID_MOTION_OVERLAP_TOLERANCE: f64 = 0.005;

/// Hysteresis band for entering and exiting spatial degradation state.
const COHERENCE_DEGRADE_SAH_ENTER_RATIO: f64 = 1.35;
const COHERENCE_DEGRADE_SAH_EXIT_RATIO: f64 = 1.15;
const COHERENCE_DEGRADE_OVERLAP_ENTER: f64 = 0.20;
const COHERENCE_DEGRADE_OVERLAP_EXIT: f64 = 0.08;

/// Relative half-extent expansion applied to each chunk's home box before
/// classifying a displaced row as a cross-chunk outlier.
const OUTLIER_HOME_EXPAND_FACTOR: f64 = 0.25;
/// Upper bound on displaced fraction eligible for Tier 1 bounded migration.
const TIER1_MAX_OUTLIER_FRACTION: f64 = 0.15;
const TIER1_MIN_OUTLIER_CAP: usize = 4;
const TIER1_MAX_OUTLIER_CAP: usize = 256;
/// Tier 1 commits only when total chunk surface area drops by at least 15%.
const TIER1_MIN_SA_IMPROVEMENT_FACTOR: f64 = 0.85;

/// Thresholds and anti-thrash cooldown for Tier 2 hysteretic Morton recluster.
const TIER2_SAH_ENTER_RATIO: f64 = 1.75;
const TIER2_OVERLAP_ENTER: f64 = 0.35;
/// Tier 2 commits only when candidate Morton ordering cuts surface area by >= 20%.
const TIER2_MIN_SA_IMPROVEMENT_FACTOR: f64 = 0.80;
/// Minimum transform updates required between committed Tier 2 reclusters.
const TIER2_RECLUSTER_COOLDOWN_UPDATES: u32 = 4;

/// 20-byte GPU indirect indexed draw command matching `wgpu::util::DrawIndexedIndirectArgs`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(super) struct IndexedDrawArgs {
    pub(super) index_count: u32,
    pub(super) instance_count: u32,
    pub(super) first_index: u32,
    pub(super) base_vertex: i32,
    pub(super) first_instance: u32,
}

const _: () = assert!(mem::size_of::<IndexedDrawArgs>() == 20);
const _: () = assert!(mem::align_of::<IndexedDrawArgs>() == 4);

/// High-precision instancer-space AABB used for scale- and translation-invariant
/// chunk coherence evaluation.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ChunkBox {
    min: DVec3,
    max: DVec3,
}

impl ChunkBox {
    #[must_use]
    fn surface_area(self) -> f64 {
        let d = (self.max - self.min).max(DVec3::ZERO);
        2.0 * (d.x * d.y + d.y * d.z + d.z * d.x)
    }

    #[must_use]
    fn perimeter(self) -> f64 {
        let d = (self.max - self.min).max(DVec3::ZERO);
        d.x + d.y + d.z
    }

    fn union(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    #[must_use]
    fn intersection(self, other: Self) -> Option<Self> {
        let min = self.min.max(other.min);
        let max = self.max.min(other.max);
        (min.x < max.x && min.y < max.y && min.z < max.z).then_some(Self { min, max })
    }

    #[must_use]
    fn expanded(self, expand_factor: f64, sphere_radius: f64) -> Self {
        let half = (self.max - self.min).max(DVec3::ZERO) * 0.5;
        let mut pad = half * expand_factor + DVec3::splat(sphere_radius.max(0.0));
        if pad.max_element() <= 0.0 {
            pad = DVec3::splat(1.0e-9);
        }
        Self {
            min: self.min - pad,
            max: self.max + pad,
        }
    }

    #[must_use]
    fn contains_point(self, point: DVec3) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.y >= self.min.y
            && point.y <= self.max.y
            && point.z >= self.min.z
            && point.z <= self.max.z
    }

    #[must_use]
    fn distance_squared_to_point(self, point: DVec3) -> f64 {
        let clamped = point.clamp(self.min, self.max);
        point.distance_squared(clamped)
    }
}

/// Scale- and translation-invariant spatial coherence summary across chunks.
#[derive(Clone, Debug)]
struct SpatialMetrics {
    chunk_boxes: Vec<Option<ChunkBox>>,
    enabled_chunk_count: usize,
    total_surface_area: f64,
    union_surface_area: f64,
    total_perimeter: f64,
    sah_ratio: f64,
    overlap_ratio: f64,
}

impl SpatialMetrics {
    #[must_use]
    fn measure(&self) -> f64 {
        if self.union_surface_area > DEGENERATE_MEASURE_EPSILON {
            self.total_surface_area
        } else {
            self.total_perimeter
        }
    }
}

/// Outcome of spatial row ordering for one prototype group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::route) enum SpatialOrderOutcome {
    InitialOrStructural,
    Preserved,
    MigratedOutliers,
    Reclustered,
}

/// Compact per-prototype spatial coherence baseline and hysteresis state.
#[derive(Clone, Debug)]
pub(in crate::route) struct PrototypeCoherenceState {
    baseline_sah_ratio: f64,
    baseline_overlap_ratio: f64,
    home_bounds: Vec<Option<ChunkBox>>,
    updates_since_recluster: u32,
    degraded: bool,
}

impl PrototypeCoherenceState {
    #[must_use]
    pub(super) fn from_ordered_rows(rows: &[PackedRow], capacity: usize, sphere: Vec4) -> Self {
        let metrics = compute_spatial_metrics(rows, capacity.max(1), sphere);
        Self::from_metrics(&metrics, TIER2_RECLUSTER_COOLDOWN_UPDATES)
    }

    #[must_use]
    fn from_metrics(metrics: &SpatialMetrics, updates_since_recluster: u32) -> Self {
        Self {
            baseline_sah_ratio: metrics.sah_ratio,
            baseline_overlap_ratio: metrics.overlap_ratio,
            home_bounds: metrics.chunk_boxes.clone(),
            updates_since_recluster,
            degraded: false,
        }
    }
}

/// Per-prototype spatial coherence state persisted on a GPU-instanced
/// `PointInstancer` entity across full reconciliations and transform patches.
#[derive(Component, Clone, Debug, Default)]
pub(in crate::route) struct PrototypeSpatialState {
    prototypes: BTreeMap<usize, PrototypeCoherenceState>,
}

impl PrototypeSpatialState {
    #[must_use]
    pub(in crate::route) fn prototype(&self, prototype: usize) -> Option<&PrototypeCoherenceState> {
        self.prototypes.get(&prototype)
    }

    pub(in crate::route) fn set_prototype(
        &mut self,
        prototype: usize,
        state: PrototypeCoherenceState,
    ) {
        self.prototypes.insert(prototype, state);
    }
}

/// Orders a prototype's packed rows, preserving existing chunk membership when
/// spatially coherent, migrating sparse cross-chunk outliers in place (Tier 1),
/// or running a cooldown-gated hysteretic Morton recluster (Tier 2).
///
/// Falls back to a fresh Morton spatial order on initial builds or structural
/// `logical_id` set changes.
pub(in crate::route) fn order_rows_for_prototype(
    rows: &mut [PackedRow],
    previous_ids: Option<&[i64]>,
    capacity: usize,
    sphere: Vec4,
    previous_state: Option<&PrototypeCoherenceState>,
) -> (SpatialOrderOutcome, PrototypeCoherenceState) {
    let effective_capacity = capacity.max(1);
    if let Some(previous_ids) = previous_ids
        && try_preserve_row_order(rows, previous_ids)
    {
        return rebalance_ordered_rows(rows, effective_capacity, sphere, previous_state);
    }
    order_rows_spatially(rows);
    let state = PrototypeCoherenceState::from_ordered_rows(rows, effective_capacity, sphere);
    (SpatialOrderOutcome::InitialOrStructural, state)
}

/// Evaluates spatial coherence on rows already in their prior chunk permutation
/// and applies Tier 1 bounded outlier migration or Tier 2 hysteretic Morton
/// reclustering when justified.
///
/// Single-chunk prototypes (`rows.len() <= capacity`) always preserve exact
/// permutation so `InstanceChunk` IDs and coalesced dirty uploads stay intact.
pub(super) fn rebalance_ordered_rows(
    rows: &mut [PackedRow],
    capacity: usize,
    sphere: Vec4,
    previous_state: Option<&PrototypeCoherenceState>,
) -> (SpatialOrderOutcome, PrototypeCoherenceState) {
    let effective_capacity = capacity.max(1);
    if rows.len() <= effective_capacity {
        let state = previous_state.cloned().unwrap_or_else(|| {
            PrototypeCoherenceState::from_ordered_rows(rows, effective_capacity, sphere)
        });
        return (SpatialOrderOutcome::Preserved, state);
    }

    let current = compute_spatial_metrics(rows, effective_capacity, sphere);
    let Some(prev) = previous_state else {
        return (
            SpatialOrderOutcome::Preserved,
            PrototypeCoherenceState::from_metrics(&current, TIER2_RECLUSTER_COOLDOWN_UPDATES),
        );
    };
    if prev.home_bounds.len() != current.chunk_boxes.len() {
        return (
            SpatialOrderOutcome::Preserved,
            PrototypeCoherenceState::from_metrics(&current, TIER2_RECLUSTER_COOLDOWN_UPDATES),
        );
    }

    let next_updates = prev.updates_since_recluster.saturating_add(1);
    if current.enabled_chunk_count < 2 || current.measure() <= DEGENERATE_MEASURE_EPSILON {
        return (
            SpatialOrderOutcome::Preserved,
            PrototypeCoherenceState {
                updates_since_recluster: next_updates,
                ..prev.clone()
            },
        );
    }

    // Rigid world translation or uniform scaling preserves both normalized SAH
    // and pairwise overlap ratios; keep exact chunk membership and refresh
    // home bounds to follow the rigid transform.
    if current.sah_ratio <= prev.baseline_sah_ratio * RIGID_MOTION_SAH_TOLERANCE + 1.0e-6
        && current.overlap_ratio <= prev.baseline_overlap_ratio + RIGID_MOTION_OVERLAP_TOLERANCE
    {
        return (
            SpatialOrderOutcome::Preserved,
            PrototypeCoherenceState {
                baseline_sah_ratio: prev.baseline_sah_ratio,
                baseline_overlap_ratio: prev.baseline_overlap_ratio,
                home_bounds: current.chunk_boxes,
                updates_since_recluster: next_updates,
                degraded: false,
            },
        );
    }

    let mut degraded = prev.degraded;
    if current.sah_ratio > prev.baseline_sah_ratio * COHERENCE_DEGRADE_SAH_ENTER_RATIO
        || (current.overlap_ratio > prev.baseline_overlap_ratio + COHERENCE_DEGRADE_OVERLAP_ENTER
            && current.sah_ratio > prev.baseline_sah_ratio * COHERENCE_DEGRADE_SAH_EXIT_RATIO)
    {
        degraded = true;
    } else if current.sah_ratio <= prev.baseline_sah_ratio * COHERENCE_DEGRADE_SAH_EXIT_RATIO
        && current.overlap_ratio <= prev.baseline_overlap_ratio + COHERENCE_DEGRADE_OVERLAP_EXIT
    {
        degraded = false;
    }

    if !degraded {
        return (
            SpatialOrderOutcome::Preserved,
            PrototypeCoherenceState {
                updates_since_recluster: next_updates,
                degraded: false,
                ..prev.clone()
            },
        );
    }

    // Tier 1: bounded cross-chunk outlier migration keeps untouched chunks intact.
    if let Some((migrated, migrated_metrics)) = try_migrate_bounded_outliers(
        rows,
        effective_capacity,
        sphere,
        &prev.home_bounds,
        &current,
    ) {
        rows.copy_from_slice(&migrated);
        return (
            SpatialOrderOutcome::MigratedOutliers,
            PrototypeCoherenceState::from_metrics(&migrated_metrics, next_updates),
        );
    }

    // Tier 2: cooldown-gated hysteretic Morton recluster on a scratch copy,
    // committed only when total surface area improves by >= 20% (anti-thrash).
    let severe = current.sah_ratio > prev.baseline_sah_ratio * TIER2_SAH_ENTER_RATIO
        || current.overlap_ratio > prev.baseline_overlap_ratio + TIER2_OVERLAP_ENTER;
    if severe && prev.updates_since_recluster >= TIER2_RECLUSTER_COOLDOWN_UPDATES {
        let mut candidate = rows.to_vec();
        order_rows_spatially(&mut candidate);
        let candidate_metrics = compute_spatial_metrics(&candidate, effective_capacity, sphere);
        if candidate_metrics.measure() <= current.measure() * TIER2_MIN_SA_IMPROVEMENT_FACTOR {
            rows.copy_from_slice(&candidate);
            return (
                SpatialOrderOutcome::Reclustered,
                PrototypeCoherenceState::from_metrics(&candidate_metrics, 0),
            );
        }
    }

    (
        SpatialOrderOutcome::Preserved,
        PrototypeCoherenceState {
            updates_since_recluster: next_updates,
            degraded: true,
            ..prev.clone()
        },
    )
}

#[derive(Clone, Copy, Debug)]
struct ActiveOutlier {
    chunk: usize,
    target_chunk: usize,
    flat_index: usize,
    logical_id: i64,
    pos: DVec3,
    dist_to_home_sq: f64,
}

fn try_migrate_bounded_outliers(
    rows: &[PackedRow],
    capacity: usize,
    sphere: Vec4,
    home_bounds: &[Option<ChunkBox>],
    current: &SpatialMetrics,
) -> Option<(Vec<PackedRow>, SpatialMetrics)> {
    let chunk_count = home_bounds.len();
    if chunk_count < 2 {
        return None;
    }

    let sphere_radius = f64::from(sphere.w).max(0.0);
    let expanded_homes: Vec<Option<ChunkBox>> = home_bounds
        .iter()
        .map(|chunk_box| chunk_box.map(|b| b.expanded(OUTLIER_HOME_EXPAND_FACTOR, sphere_radius)))
        .collect();

    let max_outliers = ((rows.len() as f64 * TIER1_MAX_OUTLIER_FRACTION).ceil() as usize)
        .clamp(TIER1_MIN_OUTLIER_CAP, TIER1_MAX_OUTLIER_CAP);
    let mut outliers = Vec::new();

    for (chunk_idx, chunk_rows) in rows.chunks(capacity).enumerate() {
        let (Some(home), Some(expanded_home)) = (home_bounds[chunk_idx], expanded_homes[chunk_idx])
        else {
            continue;
        };
        let chunk_base = chunk_idx * capacity;
        for (slot_idx, row) in chunk_rows.iter().enumerate() {
            if row.enabled == 0 {
                continue;
            }
            let Some((pos, _)) = row_world_sphere(row.transform, sphere) else {
                continue;
            };
            if expanded_home.contains_point(pos) {
                continue;
            }
            let dist_to_home_sq = home.distance_squared_to_point(pos);
            let mut best_target: Option<(usize, f64)> = None;
            for (other_idx, other_home) in home_bounds.iter().enumerate() {
                if other_idx == chunk_idx {
                    continue;
                }
                let Some(other_box) = other_home else {
                    continue;
                };
                let dist_sq = other_box.distance_squared_to_point(pos);
                if dist_sq < dist_to_home_sq
                    && best_target.is_none_or(|(best_idx, best_d)| {
                        dist_sq < best_d || (dist_sq == best_d && other_idx < best_idx)
                    })
                {
                    best_target = Some((other_idx, dist_sq));
                }
            }
            if let Some((target_chunk, _)) = best_target {
                outliers.push(ActiveOutlier {
                    chunk: chunk_idx,
                    target_chunk,
                    flat_index: chunk_base + slot_idx,
                    logical_id: row.logical_id,
                    pos,
                    dist_to_home_sq,
                });
                if outliers.len() > max_outliers {
                    return None;
                }
            }
        }
    }

    if outliers.is_empty() {
        return None;
    }

    // Sort deterministically: source chunk, target chunk, furthest displacement first, logical_id.
    outliers.sort_by(|left, right| {
        left.chunk
            .cmp(&right.chunk)
            .then_with(|| left.target_chunk.cmp(&right.target_chunk))
            .then_with(|| right.dist_to_home_sq.total_cmp(&left.dist_to_home_sq))
            .then_with(|| left.logical_id.cmp(&right.logical_id))
    });

    let mut candidate = rows.to_vec();
    let mut resolved = vec![false; outliers.len()];
    let mut swapped_slots: HashSet<usize> = HashSet::with_capacity(outliers.len() * 2);

    // Phase 1a: exact reciprocal outlier pairs (s -> t paired with t -> s).
    for i in 0..outliers.len() {
        if resolved[i] {
            continue;
        }
        let s = outliers[i].chunk;
        let t = outliers[i].target_chunk;
        if let Some(j) = ((i + 1)..outliers.len())
            .find(|&j| !resolved[j] && outliers[j].chunk == t && outliers[j].target_chunk == s)
        {
            candidate.swap(outliers[i].flat_index, outliers[j].flat_index);
            swapped_slots.insert(outliers[i].flat_index);
            swapped_slots.insert(outliers[j].flat_index);
            resolved[i] = true;
            resolved[j] = true;
        }
    }

    // Phase 1b: multi-chunk outlier cycles (s -> t -> ... -> s).
    for i in 0..outliers.len() {
        if resolved[i] {
            continue;
        }
        let s = outliers[i].chunk;
        let t = outliers[i].target_chunk;
        if s == t {
            resolved[i] = true;
            continue;
        }
        let mut best_partner: Option<(usize, f64)> = None;
        for (j, other) in outliers.iter().enumerate() {
            if j == i || resolved[j] || other.chunk != t {
                continue;
            }
            let score = home_bounds[s].map_or(f64::INFINITY, |home| {
                home.distance_squared_to_point(other.pos)
            });
            if best_partner.is_none_or(|(best_j, best_score)| {
                score < best_score
                    || (score == best_score && other.logical_id < outliers[best_j].logical_id)
            }) {
                best_partner = Some((j, score));
            }
        }
        if let Some((j, _)) = best_partner {
            let slot_a = outliers[i].flat_index;
            let slot_b = outliers[j].flat_index;
            candidate.swap(slot_a, slot_b);
            swapped_slots.insert(slot_a);
            swapped_slots.insert(slot_b);
            resolved[i] = true;
            outliers[j].chunk = s;
            outliers[j].flat_index = slot_a;
            if outliers[j].chunk == outliers[j].target_chunk {
                resolved[j] = true;
            }
        }
    }

    // Phase 1c: remaining non-reciprocal outliers swap with the nearest boundary
    // row in their target chunk toward the source chunk's home region.
    for i in 0..outliers.len() {
        if resolved[i] {
            continue;
        }
        let outlier = outliers[i];
        let Some(source_home) = home_bounds[outlier.chunk] else {
            continue;
        };
        let target_start = outlier.target_chunk * capacity;
        let target_end = (target_start + capacity).min(candidate.len());
        let mut best_boundary: Option<(usize, f64, i64)> = None;
        for (slot_idx, row) in candidate[target_start..target_end].iter().enumerate() {
            let flat_idx = target_start + slot_idx;
            if row.enabled == 0 || swapped_slots.contains(&flat_idx) {
                continue;
            }
            let Some((pos, _)) = row_world_sphere(row.transform, sphere) else {
                continue;
            };
            let dist_sq = source_home.distance_squared_to_point(pos);
            if dist_sq < outlier.dist_to_home_sq
                && best_boundary.is_none_or(|(_, best_d, best_id)| {
                    dist_sq < best_d || (dist_sq == best_d && row.logical_id < best_id)
                })
            {
                best_boundary = Some((flat_idx, dist_sq, row.logical_id));
            }
        }
        if let Some((boundary_slot, _, _)) = best_boundary {
            candidate.swap(outlier.flat_index, boundary_slot);
            swapped_slots.insert(outlier.flat_index);
            swapped_slots.insert(boundary_slot);
            resolved[i] = true;
        }
    }

    if swapped_slots.is_empty() {
        return None;
    }

    let candidate_metrics = compute_spatial_metrics(&candidate, capacity, sphere);
    if candidate_metrics.measure() <= current.measure() * TIER1_MIN_SA_IMPROVEMENT_FACTOR {
        Some((candidate, candidate_metrics))
    } else {
        None
    }
}

/// Computes scale- and translation-invariant chunk bounds, normalized SAH ratio,
/// and pairwise chunk overlap ratio over enabled rows.
#[must_use]
fn compute_spatial_metrics(rows: &[PackedRow], capacity: usize, sphere: Vec4) -> SpatialMetrics {
    let effective_capacity = capacity.max(1);
    let mut chunk_boxes = Vec::with_capacity(rows.len().div_ceil(effective_capacity));
    let mut enabled_chunk_count = 0usize;
    let mut union_box: Option<ChunkBox> = None;
    let mut total_surface_area = 0.0f64;
    let mut total_perimeter = 0.0f64;

    for chunk_rows in rows.chunks(effective_capacity) {
        let mut min = DVec3::splat(f64::INFINITY);
        let mut max = DVec3::splat(f64::NEG_INFINITY);
        for row in chunk_rows {
            if row.enabled == 0 {
                continue;
            }
            let Some((center, radius)) = row_world_sphere(row.transform, sphere) else {
                continue;
            };
            let extent = DVec3::splat(radius);
            min = min.min(center - extent);
            max = max.max(center + extent);
        }
        if min.is_finite() && max.is_finite() {
            let chunk_box = ChunkBox { min, max };
            enabled_chunk_count += 1;
            total_surface_area += chunk_box.surface_area();
            total_perimeter += chunk_box.perimeter();
            match &mut union_box {
                Some(existing) => existing.union(chunk_box),
                None => union_box = Some(chunk_box),
            }
            chunk_boxes.push(Some(chunk_box));
        } else {
            chunk_boxes.push(None);
        }
    }

    let (union_surface_area, union_perimeter) =
        union_box.map_or((0.0, 0.0), |u| (u.surface_area(), u.perimeter()));
    let use_surface_area = union_surface_area > DEGENERATE_MEASURE_EPSILON;
    let sah_ratio = if use_surface_area {
        total_surface_area / union_surface_area
    } else if union_perimeter > DEGENERATE_MEASURE_EPSILON {
        total_perimeter / union_perimeter
    } else {
        1.0
    };

    // Sweep-and-prune pairwise overlap along X so overlap measurement remains
    // fast and exact even for high chunk counts.
    let mut sorted_boxes: Vec<ChunkBox> = chunk_boxes.iter().flatten().copied().collect();
    sorted_boxes.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
    let mut pair_overlap_measure = 0.0f64;
    for i in 0..sorted_boxes.len() {
        let left = sorted_boxes[i];
        for right in &sorted_boxes[(i + 1)..] {
            if right.min.x >= left.max.x {
                break;
            }
            if let Some(inter) = left.intersection(*right) {
                pair_overlap_measure += if use_surface_area {
                    inter.surface_area()
                } else {
                    inter.perimeter()
                };
            }
        }
    }

    let denom = if use_surface_area {
        total_surface_area
    } else {
        total_perimeter
    };
    let overlap_ratio = if denom > DEGENERATE_MEASURE_EPSILON {
        (2.0 * pair_overlap_measure) / denom
    } else {
        0.0
    };

    SpatialMetrics {
        chunk_boxes,
        enabled_chunk_count,
        total_surface_area,
        union_surface_area,
        total_perimeter,
        sah_ratio,
        overlap_ratio,
    }
}

fn row_world_sphere(instance: GpuInstance, sphere: Vec4) -> Option<(DVec3, f64)> {
    let sphere_center = DVec3::new(
        f64::from(sphere.x),
        f64::from(sphere.y),
        f64::from(sphere.z),
    );
    let sphere_radius = f64::from(sphere.w);
    if !sphere_center.is_finite() || !sphere_radius.is_finite() || sphere_radius < 0.0 {
        return None;
    }
    let rotation = instance.decoded_rotation();
    let q = DQuat::from_xyzw(
        f64::from(rotation.x),
        f64::from(rotation.y),
        f64::from(rotation.z),
        f64::from(rotation.w),
    )
    .normalize();
    let scale = DVec3::new(
        f64::from(instance.scale[0]),
        f64::from(instance.scale[1]),
        f64::from(instance.scale[2]),
    );
    let translation = DVec3::new(
        f64::from(instance.translation[0]),
        f64::from(instance.translation[1]),
        f64::from(instance.translation[2]),
    );
    if !q.is_finite() || !scale.is_finite() || !translation.is_finite() {
        return None;
    }
    let center = q * (sphere_center * scale) + translation;
    let radius = sphere_radius * scale.abs().max_element();
    (center.is_finite() && radius.is_finite()).then_some((center, radius))
}

fn try_preserve_row_order(rows: &mut [PackedRow], previous_ids: &[i64]) -> bool {
    if rows.len() != previous_ids.len() {
        return false;
    }
    let mut by_id = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if by_id.insert(row.logical_id, index).is_some() {
            return false;
        }
    }
    let mut reordered = Vec::with_capacity(rows.len());
    for id in previous_ids {
        let Some(&index) = by_id.get(id) else {
            return false;
        };
        reordered.push(rows[index]);
    }
    rows.copy_from_slice(&reordered);
    true
}

/// Orders packed instance rows by a deterministic 3D Morton (Z-order) key derived from
/// their `f64` instancer-space translations, breaking ties by `logical_id`.
///
/// Grouping spatially adjacent instances into each fixed-capacity chunk yields tighter
/// per-chunk AABBs for camera frustum and directional shadow-cascade culling.
fn order_rows_spatially(rows: &mut [PackedRow]) {
    if rows.len() <= 1 {
        return;
    }

    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    for row in rows.iter() {
        let p = DVec3::new(
            f64::from(row.transform.translation[0]),
            f64::from(row.transform.translation[1]),
            f64::from(row.transform.translation[2]),
        );
        if p.is_finite() {
            min = min.min(p);
            max = max.max(p);
        }
    }

    if !min.is_finite() || !max.is_finite() {
        rows.sort_unstable_by_key(|row| row.logical_id);
        return;
    }

    let span = max - min;
    let max_extent = span.x.max(span.y).max(span.z);
    let inv_extent = if max_extent.is_finite() && max_extent > f64::EPSILON {
        MORTON_AXIS_MAX / max_extent
    } else {
        0.0
    };

    let mut order: Vec<(u64, i64, usize)> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let p = DVec3::new(
                f64::from(row.transform.translation[0]),
                f64::from(row.transform.translation[1]),
                f64::from(row.transform.translation[2]),
            );
            let code = if p.is_finite() {
                let norm =
                    ((p - min) * inv_extent).clamp(DVec3::ZERO, DVec3::splat(MORTON_AXIS_MAX));
                encode_morton_3d(norm.x as u64, norm.y as u64, norm.z as u64)
            } else {
                u64::MAX
            };
            (code, row.logical_id, index)
        })
        .collect();
    order.sort_unstable_by_key(|&(code, logical_id, _)| (code, logical_id));
    let reordered: Vec<PackedRow> = order.into_iter().map(|(_, _, index)| rows[index]).collect();
    rows.copy_from_slice(&reordered);
}

/// Computes a conservative instancer-space [`Aabb`] over all enabled instances in `f64`,
/// padding for `f32` GPU vertex-transform rounding and rounding bounds outward to `f32`.
#[must_use]
pub(super) fn conservative_chunk_bounds(
    instances: &[GpuInstance],
    enabled: &[u32],
    sphere: Vec4,
) -> Aabb {
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    for (instance, &active) in instances.iter().zip(enabled) {
        if active == 0 {
            continue;
        }
        let Some((center, radius)) = row_world_sphere(*instance, sphere) else {
            continue;
        };
        let pad =
            (center.abs() + DVec3::splat(radius) + DVec3::ONE) * (4.0 * f64::from(f32::EPSILON));
        let extent = DVec3::splat(radius) + pad;
        min = min.min(center - extent);
        max = max.max(center + extent);
    }

    if !min.is_finite() || !max.is_finite() {
        return Aabb::from_min_max(Vec3::ZERO, Vec3::ZERO);
    }

    let min_f32 = Vec3::new(
        round_down_f32(min.x),
        round_down_f32(min.y),
        round_down_f32(min.z),
    );
    let max_f32 = Vec3::new(
        round_up_f32(max.x),
        round_up_f32(max.y),
        round_up_f32(max.z),
    );
    if min_f32.is_finite() && max_f32.is_finite() {
        Aabb::from_min_max(min_f32, max_f32)
    } else {
        Aabb::from_min_max(Vec3::ZERO, Vec3::ZERO)
    }
}

/// Coalesces dirty element spans separated by at most `max_gap_elements` unchanged items.
///
/// Falls back safely to `0..new.len()` if slice lengths differ instead of indexing out of bounds.
#[must_use]
pub(super) fn coalesced_dirty_ranges<T: PartialEq>(
    old: &[T],
    new: &[T],
    max_gap_elements: usize,
) -> Vec<Range<usize>> {
    if new.is_empty() {
        return Vec::new();
    }
    if old.len() != new.len() {
        return vec![0..new.len()];
    }

    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut current: Option<Range<usize>> = None;
    for index in 0..new.len() {
        if old[index] == new[index] {
            continue;
        }
        match &mut current {
            Some(range) if index.saturating_sub(range.end) <= max_gap_elements => {
                range.end = index + 1;
            }
            Some(range) => {
                ranges.push(range.clone());
                *range = index..(index + 1);
            }
            None => {
                current = Some(index..(index + 1));
            }
        }
    }
    if let Some(range) = current {
        ranges.push(range);
    }
    ranges
}

/// Validates and constructs a 20-byte [`IndexedDrawArgs`] against device features and integer limits.
#[must_use]
pub(super) fn checked_indirect_args(
    index_count: u32,
    instance_count: u32,
    first_index: u32,
    base_vertex: u32,
    first_instance: u32,
    features: WgpuFeatures,
) -> Option<IndexedDrawArgs> {
    if index_count == 0 || first_index.checked_add(index_count).is_none() {
        return None;
    }
    let base_vertex = i32::try_from(base_vertex).ok()?;
    if first_instance != 0 && !features.contains(WgpuFeatures::INDIRECT_FIRST_INSTANCE) {
        return None;
    }
    Some(IndexedDrawArgs {
        index_count,
        instance_count,
        first_index,
        base_vertex,
        first_instance,
    })
}

fn encode_morton_3d(x: u64, y: u64, z: u64) -> u64 {
    split_by_3(x) | (split_by_3(y) << 1) | (split_by_3(z) << 2)
}

fn split_by_3(value: u64) -> u64 {
    let mut x = value & 0x1f_ffff;
    x = (x | (x << 32)) & 0x001f_0000_0000_ffff;
    x = (x | (x << 16)) & 0x001f_0000_ff00_00ff;
    x = (x | (x << 8)) & 0x100f_00f0_0f00_f00f;
    x = (x | (x << 4)) & 0x10c3_0c30_c30c_30c3;
    (x | (x << 2)) & 0x1249_2492_4924_9249
}

fn round_down_f32(value: f64) -> f32 {
    let cast = value as f32;
    if cast.is_finite() && f64::from(cast) > value {
        cast.next_down()
    } else {
        cast
    }
}

fn round_up_f32(value: f64) -> f32 {
    let cast = value as f32;
    if cast.is_finite() && f64::from(cast) < value {
        cast.next_up()
    } else {
        cast
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/route/spatial_chunks_tests.rs"]
mod tests;
