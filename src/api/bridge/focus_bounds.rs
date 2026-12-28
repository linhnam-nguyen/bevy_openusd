//! Camera focus uses canonical USD geometry, never the currently resident
//! visual-Stage subtree. A native camera unload must not shrink FocusTarget.
//! This helper is read-only: no source layer, cache, or load rule is authored.

use std::collections::HashSet;

use bevy::math::{DMat4, DVec3};
use bevy::prelude::Vec3;
use openusd_schemas::geom::{BBoxCache, Purpose};

/// Source-complete world AABB bounds for a uniquely mapped canonical USD prim.
/// BBoxCache deliberately ignores authored extentsHint, since such hints do
/// not prove that an unloaded nested payload belongs inside the fitted region.
/// The Bevy Stage root applies the up-axis and metersPerUnit correction once.
fn canonical_bounds_for_prim(stage: &usd_bevy::LiveStage, path: &str) -> Option<(Vec3, Vec3)> {
    let prim = stage.stage.prim(path).ok()?;
    if !prim.is_defined().ok()? {
        return None;
    }
    let range = BBoxCache::new(None, Purpose::ORDERED)
        .with_extents_hint(false)
        .with_ignore_visibility(true)
        .world_bound(&prim)
        .ok()?
        .aligned_range();
    if range.is_empty() {
        return None;
    }
    let source_min: [f64; 3] = range.min().into();
    let source_max: [f64; 3] = range.max().into();
    if !source_min.into_iter().chain(source_max).all(f64::is_finite) {
        return None;
    }

    let root = stage.stage_root_transform();
    let root_mat = DMat4::from_scale_rotation_translation(
        root.scale.as_dvec3(),
        root.rotation.as_dquat(),
        root.translation.as_dvec3(),
    );
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    for corner in 0..8 {
        let point = DVec3::new(
            if corner & 1 == 0 {
                source_min[0]
            } else {
                source_max[0]
            },
            if corner & 2 == 0 {
                source_min[1]
            } else {
                source_max[1]
            },
            if corner & 4 == 0 {
                source_min[2]
            } else {
                source_max[2]
            },
        );
        let world = root_mat.transform_point3(point);
        if !world.is_finite() {
            return None;
        }
        min = min.min(world);
        max = max.max(world);
    }

    let min_f32 = min.as_vec3();
    let max_f32 = max.as_vec3();
    (min_f32.is_finite() && max_f32.is_finite() && min_f32.cmple(max_f32).all())
        .then_some((min_f32, max_f32))
}

/// Keep the same canonical bounds while a payload's projection catches up with
/// its native load set. Unaffected anchors and loaded occurrences retain their
/// existing entity bounds. An unloaded occurrence has no validated canonical pose.
pub(super) fn focus_bounds_for_payload(
    stage: &usd_bevy::LiveStage,
    path: &str,
    unique_prim: bool,
) -> Result<Option<(Vec3, Vec3)>, &'static str> {
    // Only a documentless Stage may keep the existing entity-only fit without
    // querying native visual ownership. A file-backed Stage whose discovery
    // fails cannot prove the current Bevy subtree is a complete focus target.
    let Some(owners) = stage
        .visual_loadable_paths_if_backed()
        .map_err(|_| "cannot verify visual payload owners for focus")?
    else {
        return Ok(None);
    };
    let mut overlapping = owners
        .into_iter()
        .filter(|owner| {
            path == "/"
                || owner == path
                || owner
                    .strip_prefix(path)
                    .is_some_and(|suffix| suffix.starts_with('/'))
                || path
                    .strip_prefix(owner.as_str())
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
        .peekable();
    if overlapping.peek().is_none() {
        return Ok(None);
    }
    if let Some(bounds) = unique_prim
        .then(|| canonical_bounds_for_prim(stage, path))
        .flatten()
    {
        return Ok(Some(bounds));
    }
    let loaded: HashSet<_> = stage
        .visual_loaded_paths()
        .map_err(|_| "cannot verify payload residency for focus")?
        .into_iter()
        .collect();
    if overlapping.any(|owner| !loaded.contains(&owner)) {
        return Err("cannot fit an unloaded payload without complete source bounds");
    }
    Ok(None)
}
