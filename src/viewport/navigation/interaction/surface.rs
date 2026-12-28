//! Renderer-only geometric face sample and free-camera alignment.

use std::sync::Arc;

use bevy::prelude::*;

use crate::viewport::navigation::camera::{
    ArcballCamera, MAX_CAMERA_DISTANCE, MIN_CAMERA_DISTANCE,
};
use crate::viewport::navigation::selection::rectangle_frame::FrameStamp;

#[derive(Clone)]
pub(crate) struct QualifiedSurface {
    pub(crate) frame: Arc<FrameStamp>,
    pub(crate) point: Vec3,
    pub(crate) normal: Vec3,
}

/// Compute the geometric normal from world-space triangle edges (equivalent
/// to inverse-transpose normal transport up to winding). Never use smoothed
/// vertex shading normals or a bounding-box face.
pub(crate) fn face_normal(triangle: [Vec3; 3]) -> Option<Vec3> {
    let [a, b, c] = triangle;
    let cross = (b - a).cross(c - a);
    cross.try_normalize().filter(|normal| normal.is_finite())
}

/// Preserve the current projection and the pre-alignment apparent scale at
/// the clicked point. The free rig's established CAD pole convention owns roll.
pub(crate) fn aligned_rig(
    current: &ArcballCamera,
    transform: &Transform,
    projection: &Projection,
    point: Vec3,
    normal: Vec3,
) -> Option<ArcballCamera> {
    if !point.is_finite() || !transform.translation.is_finite() || !transform.rotation.is_finite() {
        return None;
    }
    let mut direction = normal.try_normalize()?;
    if !direction.is_finite() {
        return None;
    }
    let toward_eye = transform.translation - point;
    if direction.dot(toward_eye) < 0.0 {
        direction = -direction;
    }
    let depth = (point - transform.translation).dot(transform.forward().as_vec3());
    if !depth.is_finite() || depth <= 0.0 {
        return None;
    }
    let distance = match projection {
        Projection::Perspective(lens) if lens.fov.is_finite() && lens.fov > 0.0 => depth,
        Projection::Orthographic(lens) if lens.scale.is_finite() && lens.scale > 0.0 => {
            current.distance
        }
        _ => return None,
    };
    if !distance.is_finite()
        || !(MIN_CAMERA_DISTANCE..=MAX_CAMERA_DISTANCE).contains(&f64::from(distance))
    {
        return None;
    }
    let eye = point + direction * distance;
    if !eye.is_finite()
        || (eye - point)
            .try_normalize()
            .is_none_or(|actual| actual.dot(direction) < 0.9999)
    {
        return None;
    }
    let mut rig = current.clone();
    rig.set_focus_dvec3(point.as_dvec3());
    rig.distance = distance;
    rig.zoom_target = f64::from(distance);
    let horizontal = direction.x.hypot(direction.z);
    rig.yaw = if horizontal <= 1e-6 {
        0.0
    } else {
        direction.x.atan2(direction.z)
    };
    rig.elevation = direction.y.atan2(horizontal);
    Some(rig)
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/surface_alignment_tests.rs"]
mod tests;
