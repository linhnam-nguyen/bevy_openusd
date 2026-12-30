//! Analytical cap-face ray picking using watertight behind-plane signed winding.
use super::embedded::{BvhNodeKind, as_double};
use super::source::{CapCandidates, Occurrence};
use super::topology::ClosedGeometry;
use bevy::math::{DVec2, DVec3};
use bevy::prelude::*;

/// Nearest analytical intersection with a solid section cap face.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CapRayHit {
    pub(crate) distance: f32,
    pub(crate) world_point: Vec3,
    pub(crate) normal: Vec3,
    pub(crate) pick_entity: Entity,
}

/// Casts `ray` against active capped occurrences whose `pick_entity` satisfies `admit`.
pub(crate) fn pick_section_caps_matching(
    candidates: &CapCandidates,
    ray: Ray3d,
    mut admit: impl FnMut(Entity) -> bool,
) -> Option<CapRayHit> {
    let mut best: Option<CapRayHit> = None;
    let mut best_distance = f64::INFINITY;
    for occurrence in &candidates.occurrences {
        if !admit(occurrence.pick_entity) {
            continue;
        }
        if let Some(hit) = pick_occurrence_cap(occurrence, ray, best_distance) {
            best_distance = f64::from(hit.distance);
            best = Some(hit);
        }
    }
    best
}

fn pick_occurrence_cap(
    occurrence: &Occurrence,
    ray: Ray3d,
    max_distance: f64,
) -> Option<CapRayHit> {
    if occurrence.cap_planes.is_empty() {
        return None;
    }
    let world_from_local = occurrence.world_from_local.as_dmat4();
    let det = world_from_local.determinant();
    if !world_from_local.is_finite() || !det.is_finite() || det.abs() < 1.0e-12 {
        return None;
    }
    let local_from_world = world_from_local.inverse();
    if !local_from_world.is_finite() {
        return None;
    }

    let ray_origin = ray.origin.as_dvec3();
    let ray_dir = ray.direction.as_vec3().as_dvec3();
    let local_min = occurrence.geometry.min.as_dvec3() - DVec3::splat(1.0e-4);
    let local_max = occurrence.geometry.max.as_dvec3() + DVec3::splat(1.0e-4);

    let mut best_t = max_distance;
    let mut best: Option<CapRayHit> = None;

    'planes: for &plane in &occurrence.cap_planes {
        let n_in = DVec3::new(f64::from(plane.x), f64::from(plane.y), f64::from(plane.z));
        let n_len = n_in.length();
        if !n_len.is_finite() || n_len < 1.0e-12 {
            continue;
        }
        // Only front-facing cut planes (ray entering the kept half-space) can be picked.
        let denom = n_in.dot(ray_dir);
        if denom <= 1.0e-9 * n_len {
            continue;
        }
        let t = -(n_in.dot(ray_origin) + f64::from(plane.w)) / denom;
        if !t.is_finite() || t <= 1.0e-6 || t >= best_t {
            continue;
        }
        let world_point = ray_origin + ray_dir * t;
        for &clip_plane in &occurrence.planes {
            let signed = f64::from(clip_plane.x) * world_point.x
                + f64::from(clip_plane.y) * world_point.y
                + f64::from(clip_plane.z) * world_point.z
                + f64::from(clip_plane.w);
            if signed < -1.0e-5 {
                continue 'planes;
            }
        }
        let local_point = local_from_world.transform_point3(world_point);
        if local_point.cmplt(local_min).any() || local_point.cmpgt(local_max).any() {
            continue;
        }
        let local_dir = local_from_world.transform_vector3(ray_dir);
        let local_dir_len = local_dir.length();
        if !local_dir_len.is_finite() || local_dir_len < 1.0e-12 {
            continue;
        }
        let w_axis = local_dir / local_dir_len;
        if behind_plane_signed_winding(&occurrence.geometry, local_point, w_axis) != 0 {
            best_t = t;
            best = Some(CapRayHit {
                distance: t as f32,
                world_point: world_point.as_vec3(),
                normal: (-n_in / n_len).as_vec3(),
                pick_entity: occurrence.pick_entity,
            });
        }
    }

    best
}

/// Computes watertight signed ray-triangle crossing winding strictly behind
/// `origin` (`s > 0`) along unit direction `w_axis` using symbolic `(eps, eps^2)`
/// edge tie-breaking so shared edges and vertices never crack or double-count.
fn behind_plane_signed_winding(geometry: &ClosedGeometry, origin: DVec3, w_axis: DVec3) -> i32 {
    if geometry.bvh.is_empty() {
        return 0;
    }
    let helper = if w_axis.x.abs() <= w_axis.y.abs() && w_axis.x.abs() <= w_axis.z.abs() {
        DVec3::X
    } else if w_axis.y.abs() <= w_axis.z.abs() {
        DVec3::Y
    } else {
        DVec3::Z
    };
    let u_axis = helper.cross(w_axis).normalize();
    let v_axis = w_axis.cross(u_axis);

    let mut winding = 0i32;
    let mut stack = Vec::with_capacity(64);
    stack.push(0usize);
    while let Some(node_idx) = stack.pop() {
        let node = &geometry.bvh.nodes[node_idx];
        if !ray_intersects_aabb(origin, w_axis, node.min, node.max) {
            continue;
        }
        match node.kind {
            BvhNodeKind::Internal { left, right } => {
                stack.push(left);
                stack.push(right);
            }
            BvhNodeKind::Leaf { start, len } => {
                for &face_idx in &geometry.bvh.order[start..start + len] {
                    let base = face_idx * 3;
                    let a_rel = as_double(geometry.vertices[base]) - origin;
                    let b_rel = as_double(geometry.vertices[base + 1]) - origin;
                    let c_rel = as_double(geometry.vertices[base + 2]) - origin;

                    let az = a_rel.dot(w_axis);
                    let bz = b_rel.dot(w_axis);
                    let cz = c_rel.dot(w_axis);
                    if az <= 0.0 && bz <= 0.0 && cz <= 0.0 {
                        continue;
                    }

                    let a2 = DVec2::new(a_rel.dot(u_axis), a_rel.dot(v_axis));
                    let b2 = DVec2::new(b_rel.dot(u_axis), b_rel.dot(v_axis));
                    let c2 = DVec2::new(c_rel.dot(u_axis), c_rel.dot(v_axis));

                    let e_ab = a2.x * b2.y - a2.y * b2.x;
                    let e_bc = b2.x * c2.y - b2.y * c2.x;
                    let e_ca = c2.x * a2.y - c2.y * a2.x;
                    let area2 = e_ab + e_bc + e_ca;
                    if area2 == 0.0 {
                        continue;
                    }

                    let p_ab = edge_positive(a2, b2, e_ab);
                    let p_bc = edge_positive(b2, c2, e_bc);
                    let p_ca = edge_positive(c2, a2, e_ca);
                    if area2 > 0.0 {
                        if p_ab && p_bc && p_ca {
                            let s = (e_bc * az + e_ca * bz + e_ab * cz) / area2;
                            if s > 0.0 {
                                winding += 1;
                            }
                        }
                    } else if !p_ab && !p_bc && !p_ca {
                        let s = (e_bc * az + e_ca * bz + e_ab * cz) / area2;
                        if s > 0.0 {
                            winding -= 1;
                        }
                    }
                }
            }
        }
    }
    winding
}

#[inline]
fn edge_positive(p: DVec2, q: DVec2, det: f64) -> bool {
    if det != 0.0 {
        det > 0.0
    } else if p.y != q.y {
        p.y > q.y
    } else {
        q.x > p.x
    }
}

fn ray_intersects_aabb(origin: DVec3, dir: DVec3, min: DVec3, max: DVec3) -> bool {
    let pad = 1.0e-7;
    let b_min = min - DVec3::splat(pad);
    let b_max = max + DVec3::splat(pad);
    let mut t_min = 0.0_f64;
    let mut t_max = f64::INFINITY;
    for axis in 0..3 {
        let o = origin[axis];
        let d = dir[axis];
        if d.abs() < 1.0e-18 {
            if o < b_min[axis] || o > b_max[axis] {
                return false;
            }
        } else {
            let inv = 1.0 / d;
            let mut t0 = (b_min[axis] - o) * inv;
            let mut t1 = (b_max[axis] - o) * inv;
            if t0 > t1 {
                std::mem::swap(&mut t0, &mut t1);
            }
            t_min = t_min.max(t0);
            t_max = t_max.min(t1);
            if t_max < t_min {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/viewport/section_box/cap_picking_tests.rs"]
mod tests;
