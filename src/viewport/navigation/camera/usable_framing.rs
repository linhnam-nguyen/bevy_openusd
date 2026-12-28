//! Chrome-aware usable-viewport projected-content camera framing solver.
//!
//! Computes coordinate-independent (`f64` relative to geometry centroid)
//! perspective and orthographic poses over per-mesh visible geometry corners so
//! asymmetric scenes and large-offset models center on their actual projected
//! silhouette inside the usable viewport with balanced breathing room.

use bevy::camera::{OrthographicProjection, PerspectiveProjection, Projection};
use bevy::math::DVec3;
use bevy::prelude::*;

use super::framing::{
    CameraBasis, FramingOutcome, camera_basis_from_arcball, f32_ulp_separation_hint,
    framing_for_scene_extent, ortho_base_dimensions, orthographic_scale_bounds,
    validate_actual_orthographic_candidate, validate_actual_perspective_candidate,
    validated_viewport_dims,
};
use super::navigation::MIN_NEAR_PLANE;
use super::{ArcballCamera, CameraNavigationConfig, MAX_CAMERA_DISTANCE, MIN_CAMERA_DISTANCE};
use crate::viewport::rendering::scene::extent::{
    SceneExtent, SceneFramingGeometry, SingleSidedPlanarMesh,
};

/// Dimensionless framing margin (`>= 1.0`) leaving balanced breathing room
/// inside the chrome-aware usable viewport for scene and selection framing.
const SCENE_FRAMING_MARGIN: f64 = 1.12;

/// Minimum cosine (`n . dir > 1e-3`, ~0.057 deg) required for a single-sided
/// backface-culled planar mesh to count as front-facing during initial scene
/// fit, excluding back-facing and strictly edge-on sheets.
const PLANAR_FRONT_FACING_COS_THRESHOLD: f64 = 1.0e-3;

/// Upper bound on perspective visibility fixed-point passes when checking
/// whether grazing/back-facing single-sided planar sheets become front-facing
/// from the fitted camera eye.
const MAX_PERSPECTIVE_VISIBILITY_PASSES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CenterAxis {
    X,
    Y,
}

/// Computes target `(nx0, nx1, ny0, ny1)` NDC bounds for the chrome-aware
/// usable viewport, respecting top toolbar, bottom footer, and side trigger
/// rails with proportional caps for compact or narrow viewports.
fn usable_viewport_ndc_bounds(viewport_size: Option<Vec2>, margin: f64) -> (f64, f64, f64, f64) {
    let safe_margin = if margin.is_finite() && margin >= 1.0 {
        margin
    } else {
        1.0
    };
    let (raw_nx0, raw_nx1, raw_ny0, raw_ny1) = match viewport_size {
        Some(size) if size.is_finite() && size.x > 0.0 && size.y > 0.0 => {
            let w = f64::from(size.x);
            let h = f64::from(size.y);
            let mut top_inset = (0.075 * h).clamp(50.0, 68.0);
            let mut bottom_inset = (0.090 * h).clamp(56.0, 82.0);
            let vertical_total = top_inset + bottom_inset;
            let max_vertical = 0.35 * h;
            if vertical_total > max_vertical {
                let scale = max_vertical / vertical_total;
                top_inset *= scale;
                bottom_inset *= scale;
            }
            let side_inset = (0.045 * w).clamp(40.0, 56.0).min(0.15 * w);
            (
                -1.0 + 2.0 * (side_inset / w),
                1.0 - 2.0 * (side_inset / w),
                -1.0 + 2.0 * (bottom_inset / h),
                1.0 - 2.0 * (top_inset / h),
            )
        }
        _ => (-0.91, 0.91, -0.82, 0.85),
    };
    let cx = 0.5 * (raw_nx0 + raw_nx1);
    let cy = 0.5 * (raw_ny0 + raw_ny1);
    let hx = 0.5 * (raw_nx1 - raw_nx0) / safe_margin;
    let hy = 0.5 * (raw_ny1 - raw_ny0) / safe_margin;
    (cx - hx, cx + hx, cy - hy, cy + hy)
}

/// Refines the camera eye coordinate along one transverse axis inside its
/// feasible containment interval `[lo, hi]` so the actual projected NDC
/// midpoint matches `target_c` without violating any half-space constraint.
fn solve_perspective_center_axis(
    local_points: &[(f64, f64, f64)],
    z_c: f64,
    lo: f64,
    hi: f64,
    tan_half: f64,
    target_c: f64,
    axis: CenterAxis,
) -> f64 {
    let bound_lo = lo.min(hi);
    let bound_hi = lo.max(hi);
    if !bound_lo.is_finite() || !bound_hi.is_finite() {
        return 0.0;
    }
    let mut a = bound_lo;
    let mut b = bound_hi;
    let mut cur = 0.5 * (a + b);
    if (b - a) <= 1.0e-12 {
        return cur;
    }

    for _ in 0..8 {
        let mut ndc_min = f64::INFINITY;
        let mut depth_min = 1.0_f64;
        let mut ndc_max = f64::NEG_INFINITY;
        let mut depth_max = 1.0_f64;
        for &(x, y, z) in local_points {
            let coord = match axis {
                CenterAxis::X => x,
                CenterAxis::Y => y,
            };
            let depth = z - z_c;
            let ndc = (coord - cur) / (depth * tan_half);
            if ndc < ndc_min {
                ndc_min = ndc;
                depth_min = depth;
            }
            if ndc > ndc_max {
                ndc_max = ndc;
                depth_max = depth;
            }
        }
        let err = 0.5 * (ndc_min + ndc_max) - target_c;
        if !err.is_finite() || err.abs() <= 1.0e-5 || (b - a) <= 1.0e-12 {
            break;
        }
        // Projected NDC decreases strictly monotonically as the camera shifts positively.
        if err > 0.0 {
            a = cur;
        } else {
            b = cur;
        }
        let slope = -0.5 * (1.0 / (depth_min * tan_half) + 1.0 / (depth_max * tan_half));
        let newton = if slope.is_finite() && slope < 0.0 {
            cur - err / slope
        } else {
            f64::NAN
        };
        cur = if newton.is_finite() && newton > a && newton < b {
            newton
        } else {
            0.5 * (a + b)
        };
    }

    cur.clamp(bound_lo, bound_hi)
}

/// Coordinate-independent perspective solver fitting arbitrary world points
/// inside target NDC bounds `(nx0, nx1, ny0, ny1)` while centering the actual
/// projected silhouette on the usable viewport center and placing `focus_f64`
/// on the camera optical axis at the geometry depth midpoint.
// Projection solver parameters kept explicit to avoid an intermediate struct.
#[allow(clippy::too_many_arguments)]
fn fit_points_perspective(
    points: &[DVec3],
    cam: &ArcballCamera,
    basis: CameraBasis,
    perspective: &PerspectiveProjection,
    viewport_dims: Option<(f64, f64)>,
    target_ndc: (f64, f64, f64, f64),
    config: &CameraNavigationConfig,
) -> FramingOutcome {
    if points.is_empty() {
        return FramingOutcome::Unrepresentable;
    }
    let vfov = f64::from(perspective.fov);
    if !vfov.is_finite() || vfov <= 0.0 || vfov >= std::f64::consts::PI {
        return FramingOutcome::Deferred;
    }
    let aspect = match viewport_dims {
        Some((w, h)) => w / h,
        None => f64::from(perspective.aspect_ratio),
    };
    if !aspect.is_finite() || aspect <= 0.0 {
        return FramingOutcome::Deferred;
    }
    let ty = (vfov * 0.5).tan();
    let tx = ty * aspect;
    if !ty.is_finite() || ty <= 0.0 || !tx.is_finite() || tx <= 0.0 {
        return FramingOutcome::Deferred;
    }
    let (nx0, nx1, ny0, ny1) = target_ndc;
    if !nx0.is_finite()
        || !nx1.is_finite()
        || !ny0.is_finite()
        || !ny1.is_finite()
        || nx1 <= nx0
        || ny1 <= ny0
    {
        return FramingOutcome::Deferred;
    }

    let mut p_min = DVec3::splat(f64::INFINITY);
    let mut p_max = DVec3::splat(f64::NEG_INFINITY);
    for &point in points {
        if !point.is_finite() {
            return FramingOutcome::Unrepresentable;
        }
        p_min = p_min.min(point);
        p_max = p_max.max(point);
    }
    let ref_pt = p_min * 0.5 + p_max * 0.5;
    if !ref_pt.is_finite() {
        return FramingOutcome::Unrepresentable;
    }

    let s_left = nx0 * tx;
    let s_right = nx1 * tx;
    let s_bot = ny0 * ty;
    let s_top = ny1 * ty;

    let mut local_points = Vec::with_capacity(points.len());
    let mut u_x = f64::NEG_INFINITY;
    let mut l_x = f64::INFINITY;
    let mut u_y = f64::NEG_INFINITY;
    let mut l_y = f64::INFINITY;
    let mut z_min = f64::INFINITY;
    let mut z_max = f64::NEG_INFINITY;

    for &point in points {
        let delta = point - ref_pt;
        let x = delta.dot(basis.right);
        let y = delta.dot(basis.up);
        let z = delta.dot(basis.forward);
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return FramingOutcome::Unrepresentable;
        }
        local_points.push((x, y, z));
        u_x = u_x.max(x - s_right * z);
        l_x = l_x.min(x - s_left * z);
        u_y = u_y.max(y - s_top * z);
        l_y = l_y.min(y - s_bot * z);
        z_min = z_min.min(z);
        z_max = z_max.max(z);
    }

    let z_pivot = 0.5 * (z_min + z_max);
    let z_c_x = (l_x - u_x) / (s_right - s_left);
    let z_c_y = (l_y - u_y) / (s_top - s_bot);
    let near_ratio =
        if config.near_focus_distance_ratio.is_finite() && config.near_focus_distance_ratio > 0.0 {
            config.near_focus_distance_ratio.min(0.25)
        } else {
            1.0e-3
        };
    let near_denom = 1.0 - near_ratio * 1.1;
    let z_c_near = if near_denom > 0.0 {
        (z_min - near_ratio * 1.1 * z_pivot) / near_denom
    } else {
        z_min - MIN_NEAR_PLANE * 2.0
    };
    let z_c = z_c_x
        .min(z_c_y)
        .min(z_pivot - MIN_CAMERA_DISTANCE)
        .min(z_min - MIN_NEAR_PLANE * 2.0)
        .min(z_c_near);

    let required_distance = z_pivot - z_c;
    if !z_c.is_finite()
        || !required_distance.is_finite()
        || required_distance <= 0.0
        || required_distance > MAX_CAMERA_DISTANCE
    {
        return FramingOutcome::Unrepresentable;
    }

    let target_cx = 0.5 * (nx0 + nx1);
    let target_cy = 0.5 * (ny0 + ny1);
    let x_c = solve_perspective_center_axis(
        &local_points,
        z_c,
        u_x + s_right * z_c,
        l_x + s_left * z_c,
        tx,
        target_cx,
        CenterAxis::X,
    );
    let y_c = solve_perspective_center_axis(
        &local_points,
        z_c,
        u_y + s_top * z_c,
        l_y + s_bot * z_c,
        ty,
        target_cy,
        CenterAxis::Y,
    );

    let focus_f64 = ref_pt + basis.right * x_c + basis.up * y_c + basis.forward * z_pivot;
    if !focus_f64.is_finite() {
        return FramingOutcome::Unrepresentable;
    }
    let mut max_radius = 0.0_f64;
    for &point in points {
        max_radius = max_radius.max((point - focus_f64).length());
    }

    let focus = focus_f64.as_vec3();
    let candidate_distance = required_distance.clamp(MIN_CAMERA_DISTANCE, MAX_CAMERA_DISTANCE);
    if let Some(fit) = validate_actual_perspective_candidate(
        points,
        max_radius,
        cam,
        focus_f64,
        candidate_distance,
        tx,
        ty,
        config,
    ) {
        return FramingOutcome::Fit(fit);
    }

    let quantized_retry = candidate_distance.max(f32_ulp_separation_hint(focus) * 2.0);
    if quantized_retry > candidate_distance
        && quantized_retry <= MAX_CAMERA_DISTANCE
        && let Some(fit) = validate_actual_perspective_candidate(
            points,
            max_radius,
            cam,
            focus_f64,
            quantized_retry,
            tx,
            ty,
            config,
        )
    {
        return FramingOutcome::Fit(fit);
    }

    FramingOutcome::Unrepresentable
}

/// Coordinate-independent orthographic solver fitting arbitrary world points
/// inside target NDC bounds `(nx0, nx1, ny0, ny1)` while centering the
/// projected bounds on the usable viewport center and placing `focus_f64` on
/// the camera optical axis at the geometry depth midpoint.
// Projection solver parameters kept explicit to avoid an intermediate struct.
#[allow(clippy::too_many_arguments)]
fn fit_points_orthographic(
    points: &[DVec3],
    cam: &ArcballCamera,
    basis: CameraBasis,
    ortho: &OrthographicProjection,
    viewport_size: Option<Vec2>,
    viewport_dims: Option<(f64, f64)>,
    target_ndc: (f64, f64, f64, f64),
    config: &CameraNavigationConfig,
) -> FramingOutcome {
    if points.is_empty() {
        return FramingOutcome::Unrepresentable;
    }
    let Some((proj_w, proj_h)) = ortho_base_dimensions(ortho, viewport_dims) else {
        return FramingOutcome::Deferred;
    };
    let origin_x = f64::from(ortho.viewport_origin.x);
    let origin_y = f64::from(ortho.viewport_origin.y);
    if !origin_x.is_finite() || !origin_y.is_finite() {
        return FramingOutcome::Deferred;
    }
    let (nx0, nx1, ny0, ny1) = target_ndc;
    if !nx0.is_finite()
        || !nx1.is_finite()
        || !ny0.is_finite()
        || !ny1.is_finite()
        || nx1 <= nx0
        || ny1 <= ny0
    {
        return FramingOutcome::Deferred;
    }
    let target_hx = 0.5 * (nx1 - nx0);
    let target_hy = 0.5 * (ny1 - ny0);
    let target_cx = 0.5 * (nx0 + nx1);
    let target_cy = 0.5 * (ny0 + ny1);

    let mut p_min = DVec3::splat(f64::INFINITY);
    let mut p_max = DVec3::splat(f64::NEG_INFINITY);
    for &point in points {
        if !point.is_finite() {
            return FramingOutcome::Unrepresentable;
        }
        p_min = p_min.min(point);
        p_max = p_max.max(point);
    }
    let ref_pt = p_min * 0.5 + p_max * 0.5;
    if !ref_pt.is_finite() {
        return FramingOutcome::Unrepresentable;
    }

    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    let mut z_min = f64::INFINITY;
    let mut z_max = f64::NEG_INFINITY;

    for &point in points {
        let delta = point - ref_pt;
        let x = delta.dot(basis.right);
        let y = delta.dot(basis.up);
        let z = delta.dot(basis.forward);
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return FramingOutcome::Unrepresentable;
        }
        x_min = x_min.min(x);
        x_max = x_max.max(x);
        y_min = y_min.min(y);
        y_max = y_max.max(y);
        z_min = z_min.min(z);
        z_max = z_max.max(z);
    }

    let half_x = 0.5 * (x_max - x_min);
    let half_y = 0.5 * (y_max - y_min);
    let x_mid = 0.5 * (x_min + x_max);
    let y_mid = 0.5 * (y_min + y_max);
    let z_pivot = 0.5 * (z_min + z_max);
    let half_depth = 0.5 * (z_max - z_min);

    let Some((min_scale, max_scale)) = orthographic_scale_bounds(ortho, viewport_size) else {
        return FramingOutcome::Deferred;
    };
    let required_scale = (half_x / (target_hx * 0.5 * proj_w))
        .max(half_y / (target_hy * 0.5 * proj_h))
        .max(min_scale);
    let required_distance = (half_depth * 1.1 + MIN_NEAR_PLANE * 2.0)
        .max(half_depth * 2.0)
        .max(half_x.max(half_y) * 2.0)
        .max(MIN_CAMERA_DISTANCE);

    if !required_scale.is_finite()
        || required_scale <= 0.0
        || required_scale > max_scale
        || !required_distance.is_finite()
        || required_distance > MAX_CAMERA_DISTANCE
    {
        return FramingOutcome::Unrepresentable;
    }

    let desired_vx_mid = required_scale * proj_w * (0.5 - origin_x + 0.5 * target_cx);
    let desired_vy_mid = required_scale * proj_h * (0.5 - origin_y + 0.5 * target_cy);
    let x_c = x_mid - desired_vx_mid;
    let y_c = y_mid - desired_vy_mid;
    let focus_f64 = ref_pt + basis.right * x_c + basis.up * y_c + basis.forward * z_pivot;
    if !focus_f64.is_finite() {
        return FramingOutcome::Unrepresentable;
    }

    let mut max_radius = 0.0_f64;
    for &point in points {
        max_radius = max_radius.max((point - focus_f64).length());
    }

    let focus = focus_f64.as_vec3();
    if let Some(fit) = validate_actual_orthographic_candidate(
        points,
        max_radius,
        cam,
        focus_f64,
        required_distance,
        required_scale,
        ortho,
        viewport_size,
        config,
    ) {
        return FramingOutcome::Fit(fit);
    }

    let quantized_retry = required_distance.max(f32_ulp_separation_hint(focus) * 2.0);
    if quantized_retry > required_distance
        && quantized_retry <= MAX_CAMERA_DISTANCE
        && let Some(fit) = validate_actual_orthographic_candidate(
            points,
            max_radius,
            cam,
            focus_f64,
            quantized_retry,
            required_scale,
            ortho,
            viewport_size,
            config,
        )
    {
        return FramingOutcome::Fit(fit);
    }

    FramingOutcome::Unrepresentable
}

pub(super) fn frame_points_for_usable_viewport(
    points: &[DVec3],
    cam: &ArcballCamera,
    projection: &Projection,
    viewport_size: Option<Vec2>,
    config: &CameraNavigationConfig,
) -> FramingOutcome {
    let Ok(viewport_dims) = validated_viewport_dims(viewport_size) else {
        return FramingOutcome::Deferred;
    };
    let Some(basis) = camera_basis_from_arcball(cam) else {
        return FramingOutcome::Deferred;
    };
    let target_ndc = usable_viewport_ndc_bounds(viewport_size, SCENE_FRAMING_MARGIN);
    match projection {
        Projection::Perspective(perspective) => fit_points_perspective(
            points,
            cam,
            basis,
            perspective,
            viewport_dims,
            target_ndc,
            config,
        ),
        Projection::Orthographic(ortho) => fit_points_orthographic(
            points,
            cam,
            basis,
            ortho,
            viewport_size,
            viewport_dims,
            target_ndc,
            config,
        ),
        Projection::Custom(_) => FramingOutcome::Deferred,
    }
}

/// Computes chrome-aware usable-viewport initial scene framing while excluding
/// degenerate zero-area meshes and single-sided backface-culled planar meshes
/// that are back-facing or strictly edge-on to the initial camera.
///
/// Explicit `Frame All` continues to call [`framing_for_scene_extent`] over all
/// visible geometry. If filtering excludes every visible mesh, this function
/// falls back cleanly to [`framing_for_scene_extent`].
pub(super) fn framing_for_initial_scene_fit(
    extent: &SceneExtent,
    framing_geometry: Option<&SceneFramingGeometry>,
    cam: &ArcballCamera,
    projection: &Projection,
    viewport_size: Option<Vec2>,
    config: &CameraNavigationConfig,
) -> FramingOutcome {
    let bounds = extent.framing_bounds();
    let non_degenerate = bounds.is_some_and(|(min, max)| {
        min.is_finite()
            && max.is_finite()
            && min.cmple(max).all()
            && (max.as_dvec3() - min.as_dvec3()).length_squared() > 0.0
    });
    let Some(geometry) = framing_geometry else {
        return framing_for_scene_extent(extent, None, cam, projection, viewport_size, config);
    };
    if !non_degenerate
        || extent.visible_geometry_bounds().is_none()
        || geometry.is_empty()
        || geometry.mesh_count() != extent.visible_geometry_count
        || !geometry.has_initial_fit_exclusions()
    {
        return framing_for_scene_extent(
            extent,
            Some(geometry),
            cam,
            projection,
            viewport_size,
            config,
        );
    }

    let Some(basis) = camera_basis_from_arcball(cam) else {
        return FramingOutcome::Deferred;
    };
    let view_to_camera = -basis.forward;

    let mut initial_points: Vec<DVec3> = geometry
        .always_visible_points()
        .iter()
        .filter(|point| point.is_finite())
        .map(|point| point.as_dvec3())
        .collect();
    let mut candidate_grazing_or_back: Vec<&SingleSidedPlanarMesh> = Vec::new();
    for planar in geometry.single_sided_planar() {
        if planar.front_normal().as_dvec3().dot(view_to_camera) > PLANAR_FRONT_FACING_COS_THRESHOLD
        {
            initial_points.extend(
                planar
                    .corners()
                    .iter()
                    .filter(|point| point.is_finite())
                    .map(|point| point.as_dvec3()),
            );
        } else {
            candidate_grazing_or_back.push(planar);
        }
    }

    if initial_points.is_empty() {
        return framing_for_scene_extent(
            extent,
            Some(geometry),
            cam,
            projection,
            viewport_size,
            config,
        );
    }

    match projection {
        Projection::Orthographic(_) => frame_points_for_usable_viewport(
            &initial_points,
            cam,
            projection,
            viewport_size,
            config,
        ),
        Projection::Perspective(_) => {
            let mut pass = 0usize;
            loop {
                let outcome = frame_points_for_usable_viewport(
                    &initial_points,
                    cam,
                    projection,
                    viewport_size,
                    config,
                );
                let FramingOutcome::Fit(fit) = outcome else {
                    return outcome;
                };
                pass += 1;
                if candidate_grazing_or_back.is_empty() || pass >= MAX_PERSPECTIVE_VISIBILITY_PASSES
                {
                    return FramingOutcome::Fit(fit);
                }
                let eye = fit.focus_f64 - basis.forward * f64::from(fit.distance);
                let mut promoted_any = false;
                candidate_grazing_or_back.retain(|planar| {
                    let to_eye = eye - planar.plane_point().as_dvec3();
                    let dist = to_eye.length();
                    let front_facing = dist > 0.0
                        && planar.front_normal().as_dvec3().dot(to_eye)
                            > PLANAR_FRONT_FACING_COS_THRESHOLD * dist;
                    if front_facing {
                        initial_points.extend(
                            planar
                                .corners()
                                .iter()
                                .filter(|point| point.is_finite())
                                .map(|point| point.as_dvec3()),
                        );
                        promoted_any = true;
                        false
                    } else {
                        true
                    }
                });
                if !promoted_any {
                    return FramingOutcome::Fit(fit);
                }
            }
        }
        Projection::Custom(_) => FramingOutcome::Deferred,
    }
}
