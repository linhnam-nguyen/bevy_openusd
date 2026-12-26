//! Canonical physical equivalence for analytic UsdGeom primitive schemas.

use usd_model::{GeometryEquivalenceMethod, GeometryEquivalenceOutcome};

use super::normalize::{
    SliceView, UnitFactors, decode_bool, decode_scalar_f64, decode_token,
    meters_to_nanometers_changed, meters_to_nanometers_clamped,
};
use super::spatial::{Aabb3, Vec3};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Axis {
    X,
    Y,
    Z,
}

struct PrimitiveEvalContext<'a> {
    baseline: &'a SliceView<'a>,
    target: &'a SliceView<'a>,
    units: &'a UnitFactors,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
}

/// Returns `true` when `schema_type` is one of the supported analytic primitive schemas.
#[must_use]
pub(super) fn is_analytic_primitive_schema(schema_type: &str) -> bool {
    matches!(
        schema_type,
        "Cube" | "Sphere" | "Cylinder" | "Cylinder_1" | "Cone" | "Capsule" | "Capsule_1" | "Plane"
    )
}

/// Evaluates canonical parameter equivalence for an analytic primitive at one slice,
/// returning the outcome together with the normalized target AABB when available.
#[must_use]
pub(super) fn evaluate_primitive_slice(
    schema_type: &str,
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
    units: &UnitFactors,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let base_double_sided = match read_double_sided(baseline) {
        Ok(flag) => flag,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_double_sided = match read_double_sided(target) {
        Ok(flag) => flag,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    if base_double_sided != target_double_sided {
        return (
            GeometryEquivalenceOutcome::Changed {
                reason: format!("{schema_type} doubleSided attribute changed"),
                observed_deviation_nanometers: None,
            },
            None,
        );
    }

    let base_orientation = match read_orientation(baseline) {
        Ok(orient) => orient,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_orientation = match read_orientation(target) {
        Ok(orient) => orient,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    if base_orientation != target_orientation {
        return (
            GeometryEquivalenceOutcome::Changed {
                reason: format!("{schema_type} orientation attribute changed"),
                observed_deviation_nanometers: None,
            },
            None,
        );
    }

    let ctx = PrimitiveEvalContext {
        baseline,
        target,
        units,
        tolerance_nanometers,
        tolerance_meters,
    };

    match schema_type {
        "Cube" => eval_cube(&ctx),
        "Sphere" => eval_sphere(&ctx),
        "Cylinder" => eval_axial_radius_height(schema_type, &ctx, 1.0, 2.0, false),
        "Cylinder_1" => eval_axial_dual_radius_height(schema_type, &ctx, 2.0, false),
        "Cone" => eval_axial_radius_height(schema_type, &ctx, 1.0, 2.0, false),
        "Capsule" => eval_axial_radius_height(schema_type, &ctx, 1.0, 1.0, true),
        "Capsule_1" => eval_axial_dual_radius_height(schema_type, &ctx, 1.0, true),
        "Plane" => eval_plane(&ctx),
        _ => (
            GeometryEquivalenceOutcome::Uncertain {
                reason: format!("unsupported analytic primitive schema '{schema_type}'"),
            },
            None,
        ),
    }
}

fn eval_cube(ctx: &PrimitiveEvalContext<'_>) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let base_size = match read_length_meters(
        ctx.baseline,
        "size",
        2.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_size =
        match read_length_meters(ctx.target, "size", 2.0, ctx.units.target_meters_per_unit) {
            Ok(v) => v,
            Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
        };

    let half = 0.5 * target_size;
    let target_aabb =
        Aabb3::from_min_max(Vec3::new(-half, -half, -half), Vec3::new(half, half, half));
    let delta = (base_size - target_size).abs();
    let outcome = compare_dimension_delta(
        "Cube",
        "size",
        delta,
        ctx.tolerance_nanometers,
        ctx.tolerance_meters,
    );
    (outcome, Some(target_aabb))
}

fn eval_sphere(ctx: &PrimitiveEvalContext<'_>) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let base_radius = match read_length_meters(
        ctx.baseline,
        "radius",
        1.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_radius =
        match read_length_meters(ctx.target, "radius", 1.0, ctx.units.target_meters_per_unit) {
            Ok(v) => v,
            Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
        };

    let target_aabb = Aabb3::from_min_max(
        Vec3::new(-target_radius, -target_radius, -target_radius),
        Vec3::new(target_radius, target_radius, target_radius),
    );
    let delta = (base_radius - target_radius).abs();
    let outcome = compare_dimension_delta(
        "Sphere",
        "radius",
        delta,
        ctx.tolerance_nanometers,
        ctx.tolerance_meters,
    );
    (outcome, Some(target_aabb))
}

fn eval_axial_radius_height(
    schema_type: &str,
    ctx: &PrimitiveEvalContext<'_>,
    default_radius: f64,
    default_height: f64,
    include_end_caps: bool,
) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let axis = match read_matching_axis(schema_type, ctx.baseline, ctx.target) {
        Ok(axis) => axis,
        Err(outcome) => return (outcome, None),
    };

    let base_radius = match read_length_meters(
        ctx.baseline,
        "radius",
        default_radius,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_radius = match read_length_meters(
        ctx.target,
        "radius",
        default_radius,
        ctx.units.target_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };

    let base_height = match read_length_meters(
        ctx.baseline,
        "height",
        default_height,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_height = match read_length_meters(
        ctx.target,
        "height",
        default_height,
        ctx.units.target_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };

    let axial_half = if include_end_caps {
        0.5 * target_height + target_radius
    } else {
        0.5 * target_height
    };
    let target_aabb = axial_aabb(axis, target_radius, -axial_half, axial_half);
    let dr = (base_radius - target_radius).abs();
    let dh = (base_height - target_height).abs();
    let max_delta = if include_end_caps {
        0.5 * dh + dr
    } else {
        dr.hypot(0.5 * dh)
    };
    let outcome = compare_dimension_delta(
        schema_type,
        "radius/height",
        max_delta,
        ctx.tolerance_nanometers,
        ctx.tolerance_meters,
    );
    (outcome, Some(target_aabb))
}

fn eval_axial_dual_radius_height(
    schema_type: &str,
    ctx: &PrimitiveEvalContext<'_>,
    default_height: f64,
    include_end_caps: bool,
) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let axis = match read_matching_axis(schema_type, ctx.baseline, ctx.target) {
        Ok(axis) => axis,
        Err(outcome) => return (outcome, None),
    };

    let base_top = match read_length_meters(
        ctx.baseline,
        "radiusTop",
        1.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_top = match read_length_meters(
        ctx.target,
        "radiusTop",
        1.0,
        ctx.units.target_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };

    let base_bottom = match read_length_meters(
        ctx.baseline,
        "radiusBottom",
        1.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_bottom = match read_length_meters(
        ctx.target,
        "radiusBottom",
        1.0,
        ctx.units.target_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };

    let base_height = match read_length_meters(
        ctx.baseline,
        "height",
        default_height,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_height = match read_length_meters(
        ctx.target,
        "height",
        default_height,
        ctx.units.target_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };

    let max_r = target_top.max(target_bottom);
    let (axial_min, axial_max) = if include_end_caps {
        (
            -(0.5 * target_height + target_bottom),
            0.5 * target_height + target_top,
        )
    } else {
        (-0.5 * target_height, 0.5 * target_height)
    };
    let target_aabb = axial_aabb(axis, max_r, axial_min, axial_max);
    let dr_max = (base_top - target_top)
        .abs()
        .max((base_bottom - target_bottom).abs());
    let dh = (base_height - target_height).abs();
    let max_delta = if include_end_caps {
        0.5 * dh + dr_max
    } else {
        dr_max.hypot(0.5 * dh)
    };
    let outcome = compare_dimension_delta(
        schema_type,
        "radiusTop/radiusBottom/height",
        max_delta,
        ctx.tolerance_nanometers,
        ctx.tolerance_meters,
    );
    (outcome, Some(target_aabb))
}

fn eval_plane(ctx: &PrimitiveEvalContext<'_>) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let axis = match read_matching_axis("Plane", ctx.baseline, ctx.target) {
        Ok(axis) => axis,
        Err(outcome) => return (outcome, None),
    };

    let base_width = match read_length_meters(
        ctx.baseline,
        "width",
        2.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_width =
        match read_length_meters(ctx.target, "width", 2.0, ctx.units.target_meters_per_unit) {
            Ok(v) => v,
            Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
        };

    let base_length = match read_length_meters(
        ctx.baseline,
        "length",
        2.0,
        ctx.units.baseline_meters_per_unit,
    ) {
        Ok(v) => v,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_length =
        match read_length_meters(ctx.target, "length", 2.0, ctx.units.target_meters_per_unit) {
            Ok(v) => v,
            Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
        };

    let half_w = 0.5 * target_width;
    let half_l = 0.5 * target_length;
    let target_aabb = match axis {
        Axis::Z => Aabb3::from_min_max(
            Vec3::new(-half_w, -half_l, 0.0),
            Vec3::new(half_w, half_l, 0.0),
        ),
        Axis::Y => Aabb3::from_min_max(
            Vec3::new(-half_w, 0.0, -half_l),
            Vec3::new(half_w, 0.0, half_l),
        ),
        Axis::X => Aabb3::from_min_max(
            Vec3::new(0.0, -half_w, -half_l),
            Vec3::new(0.0, half_w, half_l),
        ),
    };
    let max_delta = (base_width - target_width)
        .abs()
        .max((base_length - target_length).abs());
    let outcome = compare_dimension_delta(
        "Plane",
        "width/length",
        max_delta,
        ctx.tolerance_nanometers,
        ctx.tolerance_meters,
    );
    (outcome, Some(target_aabb))
}

fn compare_dimension_delta(
    schema_type: &str,
    param_label: &str,
    delta_meters: f64,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> GeometryEquivalenceOutcome {
    if delta_meters <= tolerance_meters {
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalPrimitiveParameters,
            max_observed_deviation_nanometers: meters_to_nanometers_clamped(
                delta_meters,
                tolerance_nanometers,
            ),
        }
    } else {
        GeometryEquivalenceOutcome::Changed {
            reason: format!("{schema_type} {param_label} dimension changed beyond tolerance"),
            observed_deviation_nanometers: Some(meters_to_nanometers_changed(delta_meters)),
        }
    }
}

fn axial_aabb(axis: Axis, radial: f64, axial_min: f64, axial_max: f64) -> Aabb3 {
    match axis {
        Axis::X => Aabb3::from_min_max(
            Vec3::new(axial_min, -radial, -radial),
            Vec3::new(axial_max, radial, radial),
        ),
        Axis::Y => Aabb3::from_min_max(
            Vec3::new(-radial, axial_min, -radial),
            Vec3::new(radial, axial_max, radial),
        ),
        Axis::Z => Aabb3::from_min_max(
            Vec3::new(-radial, -radial, axial_min),
            Vec3::new(radial, radial, axial_max),
        ),
    }
}

fn read_length_meters(
    view: &SliceView<'_>,
    attr_name: &str,
    default_units: f64,
    meters_per_unit: f64,
) -> Result<f64, String> {
    let raw = match view.attr_value(attr_name) {
        None => default_units,
        Some(value) => decode_scalar_f64(value)
            .ok_or_else(|| format!("primitive attribute '{attr_name}' is not a finite number"))?,
    };
    let meters = raw * meters_per_unit;
    if !meters.is_finite() || meters < 0.0 {
        return Err(format!(
            "primitive attribute '{attr_name}' produced invalid physical length {meters}"
        ));
    }
    Ok(meters)
}

fn read_double_sided(view: &SliceView<'_>) -> Result<bool, String> {
    match view.attr_value("doubleSided") {
        None => Ok(false),
        Some(value) => {
            decode_bool(value).ok_or_else(|| "doubleSided attribute is not a boolean".to_owned())
        }
    }
}

fn read_orientation(view: &SliceView<'_>) -> Result<&'static str, String> {
    match view.attr_value("orientation") {
        None => Ok("rightHanded"),
        Some(value) => match decode_token(value) {
            Some("rightHanded") => Ok("rightHanded"),
            Some("leftHanded") => Ok("leftHanded"),
            _ => Err("orientation attribute has unrecognized value".to_owned()),
        },
    }
}

fn read_matching_axis(
    schema_type: &str,
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
) -> Result<Axis, GeometryEquivalenceOutcome> {
    let base_axis =
        read_axis(baseline).map_err(|reason| GeometryEquivalenceOutcome::Uncertain { reason })?;
    let target_axis =
        read_axis(target).map_err(|reason| GeometryEquivalenceOutcome::Uncertain { reason })?;
    if base_axis != target_axis {
        return Err(GeometryEquivalenceOutcome::Changed {
            reason: format!("{schema_type} axis attribute changed"),
            observed_deviation_nanometers: None,
        });
    }
    Ok(target_axis)
}

fn read_axis(view: &SliceView<'_>) -> Result<Axis, String> {
    match view.attr_value("axis") {
        None => Ok(Axis::Z),
        Some(value) => match decode_token(value) {
            Some("X") => Ok(Axis::X),
            Some("Y") => Ok(Axis::Y),
            Some("Z") => Ok(Axis::Z),
            _ => Err("primitive axis attribute has unrecognized value".to_owned()),
        },
    }
}
