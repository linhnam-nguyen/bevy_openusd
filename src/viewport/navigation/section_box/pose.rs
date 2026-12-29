//! Pose authority for the renderer-only aggregate Section Box.

use bevy::prelude::{Transform, Vec3};

use super::face::MIN_SECTION_BOX_THICKNESS;
use super::{SectionBoxBounds, SectionBoxClipPlanes};

/// Coordinate-magnitude clearance factor in units of `f32::EPSILON`.
///
/// Clears worst-case `f32` vertex-transform, matrix-inverse cancellation, and
/// raster barycentric interpolation drift on coplanar outer faces across small
/// and large world coordinates.
const FIT_COORD_EPSILON_FACTOR: f32 = 32.0;

/// Relative half-extent outward margin applied when auto-fitting a clip box.
///
/// Keeps axis-aligned bounding faces strictly inside the unit clip cube
/// `[-0.5, 0.5]` without distorting box framing or pulling in neighboring slabs.
const FIT_RELATIVE_EXTENT_MARGIN: f32 = 5.0e-4;

/// Absolute minimum outward clearance (in world meters) for auto-fitted boxes.
///
/// Protects small components near the origin where coordinate-scale epsilon and
/// relative extent margins alone would fall below sub-millimeter raster jitter.
const FIT_MIN_CLEARANCE: f32 = 1.0e-4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SectionBoxPoseAuthority {
    #[default]
    AutoFit,
    UserAdjusted,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SectionBoxPose {
    pub(super) transform: Transform,
    pub(super) clip_planes: SectionBoxClipPlanes,
    pub(super) authority: SectionBoxPoseAuthority,
}

pub(super) fn next_bounds_context_generation(
    current_generation: u64,
    current_authority: SectionBoxPoseAuthority,
    current_bounds: Option<SectionBoxBounds>,
    next_visible: bool,
    force_auto_fit: bool,
    next_bounds: Option<SectionBoxBounds>,
) -> u64 {
    let new_auto_fit_context = next_visible
        && (force_auto_fit
            || (current_authority == SectionBoxPoseAuthority::AutoFit
                && current_bounds != next_bounds));
    if new_auto_fit_context {
        current_generation.saturating_add(1)
    } else {
        current_generation
    }
}

pub(super) fn next_section_box_pose(
    current_transform: Transform,
    current_clip_planes: SectionBoxClipPlanes,
    current_authority: SectionBoxPoseAuthority,
    visible: bool,
    bounds: Option<SectionBoxBounds>,
    force_auto_fit: bool,
) -> SectionBoxPose {
    let Some(bounds) = bounds.filter(|_| visible) else {
        return SectionBoxPose {
            transform: Transform::IDENTITY,
            clip_planes: SectionBoxClipPlanes::default(),
            authority: SectionBoxPoseAuthority::AutoFit,
        };
    };

    let authority = if force_auto_fit || current_authority == SectionBoxPoseAuthority::AutoFit {
        SectionBoxPoseAuthority::AutoFit
    } else {
        SectionBoxPoseAuthority::UserAdjusted
    };
    if authority == SectionBoxPoseAuthority::UserAdjusted {
        return SectionBoxPose {
            transform: current_transform,
            clip_planes: current_clip_planes,
            authority,
        };
    }

    let transform = fit_transform(bounds);
    SectionBoxPose {
        transform,
        clip_planes: SectionBoxClipPlanes::from_bounds(bounds),
        authority,
    }
}

/// Computes an auto-fitted clip box center and half-extents with scale-aware
/// outward clearance so outer geometry faces coplanar with the AABB stay
/// strictly inside the `[-0.5, 0.5]` unit clip cube under `f32` evaluation.
pub(super) fn fitted_box_center_and_half_extents(
    min: Vec3,
    max: Vec3,
    min_half_extent: f32,
) -> (Vec3, Vec3) {
    let center = min * 0.5 + max * 0.5;
    let raw_half = (max * 0.5 - min * 0.5).max(Vec3::ZERO);
    let coord_scale = min.abs().max(max.abs());
    let clearance = (coord_scale * (FIT_COORD_EPSILON_FACTOR * f32::EPSILON))
        .max(raw_half * FIT_RELATIVE_EXTENT_MARGIN)
        .max(Vec3::splat(FIT_MIN_CLEARANCE));
    let half_extents = (raw_half + clearance).max(Vec3::splat(min_half_extent));
    (center, half_extents)
}

pub(super) fn fit_transform(bounds: SectionBoxBounds) -> Transform {
    let (center, half_extents) =
        fitted_box_center_and_half_extents(bounds.min, bounds.max, MIN_SECTION_BOX_THICKNESS * 0.5);
    Transform {
        translation: center,
        scale: half_extents * 2.0,
        ..Transform::IDENTITY
    }
}
