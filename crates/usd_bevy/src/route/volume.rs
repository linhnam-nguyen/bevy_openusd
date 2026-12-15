//! Conservative world-space half-space classification shared by visibility and clipping.

use bevy::math::{Mat4, Vec3, Vec4};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeRelation {
    Inside,
    Intersecting,
    Outside,
}

/// Inward-facing planes retain points for which dot(normal, world_point) + d >= 0.
/// Invalid planes are not evidence of exclusion. The normalized form is also
/// suitable for a GPU sphere test using a world-space radius.
pub fn conservative_plane(plane: Vec4) -> Vec4 {
    let length = plane.truncate().length();
    if plane.is_finite() && length.is_finite() && length > f32::EPSILON {
        let normalized = plane / length;
        if normalized.is_finite() {
            return normalized;
        }
    }
    Vec4::W
}

/// Classify a local AABB after an affine transformation into world space.
/// The support radius along each plane is exact even under nonuniform scale
/// or shear. Outside is returned only when a valid plane excludes the box.
pub fn classify_box(
    planes: &[Vec4],
    world_from_local: Mat4,
    center: Vec3,
    half: Vec3,
) -> VolumeRelation {
    if !world_from_local.is_finite()
        || !center.is_finite()
        || !half.is_finite()
        || half.min_element() < 0.0
    {
        return VolumeRelation::Intersecting;
    }
    let world_center = world_from_local.transform_point3(center);
    let mut relation = VolumeRelation::Inside;
    for &plane in planes {
        if !plane.is_finite() || plane.truncate().length_squared() <= f32::EPSILON {
            relation = VolumeRelation::Intersecting;
            continue;
        }
        let n = plane.truncate();
        let extent = Vec3::new(
            n.dot(world_from_local.x_axis.truncate()).abs(),
            n.dot(world_from_local.y_axis.truncate()).abs(),
            n.dot(world_from_local.z_axis.truncate()).abs(),
        )
        .dot(half);
        let distance = n.dot(world_center) + plane.w;
        if !distance.is_finite() || !extent.is_finite() {
            relation = VolumeRelation::Intersecting;
            continue;
        }
        // Keep grazing geometry and absorb roundoff near the boundary.
        let tolerance =
            8.0 * f32::EPSILON * (n.abs().dot(world_center.abs()) + extent + plane.w.abs() + 1.0);
        if distance + extent < -tolerance {
            return VolumeRelation::Outside;
        }
        if distance - extent <= tolerance {
            relation = VolumeRelation::Intersecting;
        }
    }
    relation
}

#[cfg(test)]
#[path = "../../tests/unit/route/volume_tests.rs"]
mod tests;
