//! Spatial Morton chunk ordering, conservative `f64` chunk bounds, coalesced dirty
//! upload ranges, and checked indirect draw arguments for [`super::UsdInstancedDraw`].

use std::mem;
use std::ops::Range;

use bevy::camera::primitives::Aabb;
use bevy::math::{DQuat, DVec3, Vec3, Vec4};
use bevy::platform::collections::HashMap;
use bevy::render::render_resource::WgpuFeatures;
use bytemuck::{Pod, Zeroable};

use super::{GpuInstance, PackedRow};

const MORTON_AXIS_MAX: f64 = ((1u64 << 21) - 1) as f64;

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

/// Preserves the previous chunk row permutation when a prototype group's
/// `logical_id` set is unchanged so [`super::InstanceChunk`] IDs are reused
/// and coalesced dirty-range uploads fire in place; falls back to Morton
/// spatial ordering on initial builds or structural `logical_id` changes.
pub(in crate::route) fn order_rows_for_prototype(
    rows: &mut [PackedRow],
    previous_ids: Option<&[i64]>,
) {
    if let Some(previous_ids) = previous_ids
        && try_preserve_row_order(rows, previous_ids)
    {
        return;
    }
    order_rows_spatially(rows);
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
pub(super) fn order_rows_spatially(rows: &mut [PackedRow]) {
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
    let sphere_center = DVec3::new(
        f64::from(sphere.x),
        f64::from(sphere.y),
        f64::from(sphere.z),
    );
    let sphere_radius = f64::from(sphere.w);
    if !sphere_center.is_finite() || !sphere_radius.is_finite() || sphere_radius < 0.0 {
        return Aabb::from_min_max(Vec3::ZERO, Vec3::ZERO);
    }

    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    for (instance, &active) in instances.iter().zip(enabled) {
        if active == 0 {
            continue;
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
            continue;
        }
        let center = q * (sphere_center * scale) + translation;
        let radius = sphere_radius * scale.abs().max_element();
        if !center.is_finite() || !radius.is_finite() {
            continue;
        }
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
