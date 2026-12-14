use super::super::GizmoMode;
use super::super::bounds::BoundsFace;
use super::super::math::{ray_to_plane_origin, segment_to_segment};
use ecolor::Color32;
use enumset::EnumSet;
use std::ops::{Add, RangeInclusive};

use super::super::shape::ShapeBuilder;
use super::super::{GizmoDirection, GizmoDrawData, config::PreparedGizmoConfig, gizmo::Ray};
use glam::{DMat3, DMat4, DQuat, DVec3};

use super::Picked;

const ARROW_FADE: RangeInclusive<f64> = 0.95..=0.99;
const PLANE_FADE: RangeInclusive<f64> = 0.70..=0.86;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) enum TransformKind {
    Axis,
    Plane,
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct PickResult {
    pub subgizmo_point: DVec3,
    pub picked: bool,
    pub t: f64,
}

impl Picked for PickResult {
    fn picked(&self) -> bool {
        self.picked
    }
}

struct ArrowParams {
    start: DVec3,
    end: DVec3,
    direction: DVec3,
    length: f64,
}

fn arrow_modes_overlapping(mode: GizmoMode, other_modes: EnumSet<GizmoMode>) -> bool {
    (mode == GizmoMode::TranslateX && other_modes.contains(GizmoMode::ScaleX))
        || (mode == GizmoMode::TranslateY && other_modes.contains(GizmoMode::ScaleY))
        || (mode == GizmoMode::TranslateZ && other_modes.contains(GizmoMode::ScaleZ))
        || (mode == GizmoMode::ScaleX && other_modes.contains(GizmoMode::TranslateX))
        || (mode == GizmoMode::ScaleY && other_modes.contains(GizmoMode::TranslateY))
        || (mode == GizmoMode::ScaleZ && other_modes.contains(GizmoMode::TranslateZ))
}

fn arrow_params(config: &PreparedGizmoConfig, direction: DVec3, mode: GizmoMode) -> ArrowParams {
    let width = (config.scale_factor * config.visuals.stroke_width) as f64;

    let (start, length) = if mode.is_translate() && arrow_modes_overlapping(mode, config.modes) {
        // Modes contain both translate and scale. Use a bit different translate arrow, so the modes do not overlap.
        let length = (config.scale_factor * config.visuals.gizmo_size) as f64;
        let start = direction * (length + (width * 3.0));

        let length = length * 0.2 + width;

        (start, length)
    } else {
        let start = direction * (width * 0.5 + inner_circle_radius(config));
        let mut length = (config.scale_factor * config.visuals.gizmo_size) as f64 - start.length();

        if config.modes.len() > 1 {
            length -= width * 2.0;
        }

        (start, length)
    };

    ArrowParams {
        start,
        end: start + direction * length,
        direction,
        length,
    }
}

fn arrow_visibility(config: &PreparedGizmoConfig, direction: DVec3) -> f64 {
    let dot = config.eye_to_model_dir.dot(direction).abs();
    (1.0 - (dot - *ARROW_FADE.start()) / (*ARROW_FADE.end() - *ARROW_FADE.start())).min(1.0)
}

pub(crate) fn pick_arrow(
    config: &PreparedGizmoConfig,
    ray: Ray,
    direction: GizmoDirection,
    mode: GizmoMode,
) -> PickResult {
    let ray_length = 1e+14;

    let direction = gizmo_normal(config, direction);

    let mut arrow_params = arrow_params(config, direction, mode);
    arrow_params.start += config.translation;
    arrow_params.end += config.translation;

    let (ray_t, subgizmo_t) = segment_to_segment(
        ray.origin,
        ray.origin + ray.direction * ray_length,
        arrow_params.start,
        arrow_params.end,
    );

    let ray_point = ray.origin + ray.direction * ray_length * ray_t;
    let subgizmo_point =
        arrow_params.start + arrow_params.direction * arrow_params.length * subgizmo_t;
    let dist = (ray_point - subgizmo_point).length();

    let visibility = arrow_visibility(config, direction);

    let picked = visibility > 0.0 && dist <= config.focus_distance as f64;

    PickResult {
        subgizmo_point,
        picked,
        t: ray_t,
    }
}

pub(crate) fn pick_plane(
    config: &PreparedGizmoConfig,
    ray: Ray,
    direction: GizmoDirection,
) -> PickResult {
    let origin = plane_global_origin(config, direction);

    let normal = gizmo_normal(config, direction);

    let (t, dist_from_origin) = ray_to_plane_origin(normal, origin, ray.origin, ray.direction);

    let ray_point = ray.origin + ray.direction * t;

    let visibility = plane_visibility(config, direction);

    let picked = visibility > 0.0 && dist_from_origin <= plane_size(config);

    PickResult {
        subgizmo_point: ray_point,
        picked,
        t,
    }
}

pub(crate) fn pick_circle(
    config: &PreparedGizmoConfig,
    ray: Ray,
    radius: f64,
    filled: bool,
) -> PickResult {
    let origin = config.translation;
    let normal = -config.view_forward();

    let (t, dist_from_gizmo_origin) =
        ray_to_plane_origin(normal, origin, ray.origin, ray.direction);

    let hit_pos = ray.origin + ray.direction * t;

    let picked = if filled {
        dist_from_gizmo_origin <= radius + config.focus_distance as f64
    } else {
        (dist_from_gizmo_origin - radius).abs() <= config.focus_distance as f64
    };

    PickResult {
        subgizmo_point: hit_pos,
        picked,
        t,
    }
}

pub(crate) fn pick_bounds_face(
    config: &PreparedGizmoConfig,
    ray: Ray,
    face: BoundsFace,
) -> PickResult {
    let center = bounds_face_center(config, face);
    if config.screen_space_handles {
        let Some((right, up, half)) = screen_face_handle(config, center) else {
            return PickResult {
                subgizmo_point: center,
                picked: false,
                t: 0.0,
            };
        };
        let normal = right.cross(up);
        let (t, _) = ray_to_plane_origin(normal, center, ray.origin, ray.direction);
        let hit = ray.origin + ray.direction * t;
        let delta = hit - center;
        return PickResult {
            subgizmo_point: hit,
            t,
            picked: t.is_finite()
                && t >= 0.0
                && delta.dot(right).abs() <= half
                && delta.dot(up).abs() <= half,
        };
    }
    let normal = bounds_face_normal(config, face);
    let (t, _) = ray_to_plane_origin(normal, center, ray.origin, ray.direction);
    let hit = ray.origin + ray.direction * t;
    let local_hit = config.rotation.inverse() * (hit - config.translation);
    let local_center = face.local_axis() * (face.sign() * face_extent(config, face));
    let (bitangent, tangent) = bounds_face_basis(face);
    let local_delta = local_hit - local_center;
    let handle_half_size = bounds_face_handle_size(config) * 0.5;
    let within_handle = local_delta.dot(bitangent).abs() <= handle_half_size
        && local_delta.dot(tangent).abs() <= handle_half_size;

    PickResult {
        subgizmo_point: hit,
        picked: within_handle && plane_visibility(config, face_direction(face)) > 0.0,
        t,
    }
}

pub(crate) fn draw_bounds_face(
    config: &PreparedGizmoConfig,
    face: BoundsFace,
    focused: bool,
) -> GizmoDrawData {
    let opacity = if config.screen_space_handles {
        // Billboard visibility is independent of box-center depth. Its true
        // world face normal remains the constraint for resizing.
        1.0
    } else {
        plane_visibility(config, face_direction(face))
    };
    if opacity <= 1e-4 {
        return GizmoDrawData::default();
    }

    let color = gizmo_color(config, focused, face_direction(face)).gamma_multiply(opacity as _);
    if config.screen_space_handles {
        let center = bounds_face_center(config, face);
        let Some((right, up, half)) = screen_face_handle(config, center) else {
            return GizmoDrawData::default();
        };
        let right = right * half;
        let up = up * half;
        return ShapeBuilder::new(
            config.view_projection,
            config.viewport,
            config.pixels_per_point,
        )
        .polygon(
            &[
                center - right - up,
                center + right - up,
                center + right + up,
                center - right + up,
            ],
            color,
            (config.visuals.stroke_width, color),
        )
        .into();
    }
    let transform = DMat4::from_rotation_translation(config.rotation, config.translation);
    let shape_builder = ShapeBuilder::new(
        config.view_projection * transform,
        config.viewport,
        config.pixels_per_point,
    );
    let center = face.local_axis() * (face.sign() * face_extent(config, face));
    let (bitangent, tangent) = bounds_face_basis(face);
    let half_size = bounds_face_handle_size(config) * 0.5;

    GizmoDrawData::default().add(
        shape_builder
            .polygon(
                &[
                    center - bitangent * half_size - tangent * half_size,
                    center + bitangent * half_size - tangent * half_size,
                    center + bitangent * half_size + tangent * half_size,
                    center - bitangent * half_size + tangent * half_size,
                ],
                color,
                (config.visuals.stroke_width, color),
            )
            .into(),
    )
}

/// One camera-facing pick/draw proxy at the actual face center. The real
/// face plane, box dimensions and drag normal remain independent of it.
fn screen_face_handle(config: &PreparedGizmoConfig, center: DVec3) -> Option<(DVec3, DVec3, f64)> {
    let half =
        config.world_units_per_pixel_at(center)? * f64::from(config.visuals.gizmo_size) * 0.5;
    let right = config.view_right().normalize_or_zero();
    let up = config.view_up().normalize_or_zero();
    (half.is_finite()
        && half > 0.0
        && right.is_finite()
        && up.is_finite()
        && right.length_squared() > 0.0
        && up.length_squared() > 0.0
        && right.dot(up).abs() < 1.0e-5)
        .then_some((right, up, half))
}

pub(crate) fn bounds_face_center(config: &PreparedGizmoConfig, face: BoundsFace) -> DVec3 {
    config.translation + bounds_face_normal(config, face) * face_extent(config, face)
}

pub(crate) fn bounds_face_normal(config: &PreparedGizmoConfig, face: BoundsFace) -> DVec3 {
    config.rotation * (face.local_axis() * face.sign())
}

fn face_extent(config: &PreparedGizmoConfig, face: BoundsFace) -> f64 {
    config.scale[face.axis_index()].abs() * 0.5
}

fn bounds_face_basis(face: BoundsFace) -> (DVec3, DVec3) {
    match face.axis_index() {
        0 => (DVec3::Y, DVec3::Z),
        1 => (DVec3::Z, DVec3::X),
        _ => (DVec3::X, DVec3::Y),
    }
}

/// Size of a face handle in the box's local 3D space.
///
/// Face handles intentionally do not use `scale_factor`: that value is
/// projection-dependent and makes the handle's world dimensions change as
/// the camera/view relationship changes. The baseline is captured from the
/// fitted bounds and retained while the bounds transform changes. A small
/// fraction of the box's narrowest local dimension keeps the handle usable
/// without making it shrink during a face drag.
pub(crate) fn bounds_face_handle_size(config: &PreparedGizmoConfig) -> f64 {
    let base_size = config.bounds_face_handle_base_size.unwrap_or_default();
    base_size * config.gizmo_size_scale.max(0.01) as f64
}

fn face_direction(face: BoundsFace) -> GizmoDirection {
    match face.axis_index() {
        0 => GizmoDirection::X,
        1 => GizmoDirection::Y,
        _ => GizmoDirection::Z,
    }
}

pub(crate) fn draw_arrow(
    config: &PreparedGizmoConfig,
    focused: bool,
    direction: GizmoDirection,
    mode: GizmoMode,
) -> GizmoDrawData {
    let opacity = arrow_visibility(config, gizmo_normal(config, direction));

    if opacity <= 1e-4 {
        return GizmoDrawData::default();
    }

    let color = gizmo_color(config, focused, direction).gamma_multiply(opacity as _);

    let transform = if config.local_space() {
        DMat4::from_rotation_translation(config.rotation, config.translation)
    } else {
        DMat4::from_translation(config.translation)
    };

    let shape_builder = ShapeBuilder::new(
        config.view_projection * transform,
        config.viewport,
        config.pixels_per_point,
    );

    let direction = gizmo_local_normal(config, direction);

    let arrow_params = arrow_params(config, direction, mode);

    let tip_stroke_width = 2.4 * config.visuals.stroke_width;
    let tip_length = (tip_stroke_width * config.scale_factor) as f64;

    let tip_start = arrow_params.end - arrow_params.direction * tip_length;

    let mut draw_data = GizmoDrawData::default();
    draw_data = draw_data.add(
        shape_builder
            .line_segment(
                arrow_params.start,
                tip_start,
                (config.visuals.stroke_width, color),
            )
            .into(),
    );

    if mode.is_scale() {
        draw_data = draw_data.add(
            shape_builder
                .line_segment(tip_start, arrow_params.end, (tip_stroke_width, color))
                .into(),
        );
    } else if mode.is_translate() {
        draw_data = draw_data.add(
            shape_builder
                .arrow(tip_start, arrow_params.end, (tip_stroke_width, color))
                .into(),
        );
    }

    draw_data
}

pub(crate) fn draw_plane(
    config: &PreparedGizmoConfig,
    focused: bool,
    direction: GizmoDirection,
) -> GizmoDrawData {
    let opacity = plane_visibility(config, direction);

    if opacity <= 1e-4 {
        return GizmoDrawData::default();
    }

    let color = gizmo_color(config, focused, direction).gamma_multiply(opacity as _);

    let transform = if config.local_space() {
        DMat4::from_rotation_translation(config.rotation, config.translation)
    } else {
        DMat4::from_translation(config.translation)
    };

    let shape_builder = ShapeBuilder::new(
        config.view_projection * transform,
        config.viewport,
        config.pixels_per_point,
    );

    let scale = plane_size(config) * 0.5;
    let a = plane_bitangent(direction) * scale;
    let b = plane_tangent(direction) * scale;
    let origin = plane_local_origin(config, direction);

    let mut draw_data = GizmoDrawData::default();
    draw_data = draw_data.add(
        shape_builder
            .polygon(
                &[
                    origin - b - a,
                    origin + b - a,
                    origin + b + a,
                    origin - b + a,
                ],
                color,
                (0.0, Color32::TRANSPARENT),
            )
            .into(),
    );
    draw_data
}

pub(crate) fn draw_circle(
    config: &PreparedGizmoConfig,
    color: Color32,
    radius: f64,
    filled: bool,
) -> GizmoDrawData {
    if color.a() == 0 {
        return GizmoDrawData::default();
    }

    let rotation = {
        let forward = config.view_forward();
        let right = config.view_right();
        let up = config.view_up();

        DQuat::from_mat3(&DMat3::from_cols(up, -forward, -right))
    };

    let transform = DMat4::from_rotation_translation(rotation, config.translation);

    let shape_builder = ShapeBuilder::new(
        config.view_projection * transform,
        config.viewport,
        config.pixels_per_point,
    );

    let mut draw_data = GizmoDrawData::default();
    if filled {
        draw_data = draw_data.add(
            shape_builder
                .filled_circle(radius, color, (0.0, Color32::TRANSPARENT))
                .into(),
        );
    } else {
        draw_data = draw_data.add(
            shape_builder
                .circle(radius, (config.visuals.stroke_width, color))
                .into(),
        );
    }
    draw_data
}

pub(crate) const fn plane_bitangent(direction: GizmoDirection) -> DVec3 {
    match direction {
        GizmoDirection::X => DVec3::Y,
        GizmoDirection::Y => DVec3::Z,
        GizmoDirection::Z => DVec3::X,
        GizmoDirection::View => DVec3::ZERO, // Unused
    }
}

pub(crate) const fn plane_tangent(direction: GizmoDirection) -> DVec3 {
    match direction {
        GizmoDirection::X => DVec3::Z,
        GizmoDirection::Y => DVec3::X,
        GizmoDirection::Z => DVec3::Y,
        GizmoDirection::View => DVec3::ZERO, // Unused
    }
}

pub(crate) fn plane_size(config: &PreparedGizmoConfig) -> f64 {
    (config.scale_factor * (config.visuals.gizmo_size * 0.1 + config.visuals.stroke_width * 2.0))
        as f64
}

pub(crate) fn plane_local_origin(config: &PreparedGizmoConfig, direction: GizmoDirection) -> DVec3 {
    let offset = config.scale_factor * config.visuals.gizmo_size * 0.5;

    let a = plane_bitangent(direction);
    let b = plane_tangent(direction);
    (a + b) * offset as f64
}

pub(crate) fn plane_global_origin(
    config: &PreparedGizmoConfig,
    direction: GizmoDirection,
) -> DVec3 {
    let mut origin = plane_local_origin(config, direction);
    if config.local_space() {
        origin = config.rotation * origin;
    }
    origin + config.translation
}

pub(crate) fn plane_visibility(config: &PreparedGizmoConfig, direction: GizmoDirection) -> f64 {
    let dot = config
        .eye_to_model_dir
        .dot(gizmo_normal(config, direction))
        .abs();
    (1.0 - ((1.0 - dot) - *PLANE_FADE.start()) / (*PLANE_FADE.end() - *PLANE_FADE.start())).min(1.0)
}

/// Radius to use for inner circle subgizmos
pub(crate) fn inner_circle_radius(config: &PreparedGizmoConfig) -> f64 {
    (config.scale_factor * config.visuals.gizmo_size) as f64 * 0.2
}

/// Radius to use for outer circle subgizmos
pub(crate) fn outer_circle_radius(config: &PreparedGizmoConfig) -> f64 {
    (config.scale_factor * (config.visuals.gizmo_size + config.visuals.stroke_width + 5.0)) as f64
}

pub(crate) fn gizmo_local_normal(config: &PreparedGizmoConfig, direction: GizmoDirection) -> DVec3 {
    match direction {
        GizmoDirection::X => DVec3::X,
        GizmoDirection::Y => DVec3::Y,
        GizmoDirection::Z => DVec3::Z,
        GizmoDirection::View => -config.view_forward(),
    }
}

pub(crate) fn gizmo_normal(config: &PreparedGizmoConfig, direction: GizmoDirection) -> DVec3 {
    let mut normal = gizmo_local_normal(config, direction);

    if config.local_space() && direction != GizmoDirection::View {
        normal = config.rotation * normal;
    }

    normal
}

pub(crate) fn gizmo_color(
    config: &PreparedGizmoConfig,
    focused: bool,
    direction: GizmoDirection,
) -> Color32 {
    let color = match direction {
        GizmoDirection::X => config.visuals.x_color,
        GizmoDirection::Y => config.visuals.y_color,
        GizmoDirection::Z => config.visuals.z_color,
        GizmoDirection::View => config.visuals.s_color,
    };

    let color = if focused {
        config.visuals.highlight_color.unwrap_or(color)
    } else {
        color
    };

    let alpha = if focused {
        config.visuals.highlight_alpha
    } else {
        config.visuals.inactive_alpha
    };

    color.linear_multiply(alpha)
}
