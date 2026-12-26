//! Canonical meter normalization, coordinate guards, attribute decoding, and temporal slicing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    CanonicalValue, DerivedSemanticIndex, GeometryEquivalenceOutcome, StageUnitContext,
    TechnicalSpecKind, TechnicalSpecRecord, TypedAuthoredField,
};

use super::spatial::{Aabb3, Vec3};
use crate::schema_classifier::is_geometry_field;
pub(super) use crate::typed_engine::values::opt_canonical_value_eq;
use crate::typed_engine::values::{canonical_f64_eq, canonical_field_eq};

const MAX_EXACT_F64_INTEGER: f64 = 9_007_199_254_740_992.0; // 2^53

/// Validated stage unit conversion factors for baseline and target revisions.
#[derive(Clone, Copy, Debug)]
pub(super) struct UnitFactors {
    pub(super) baseline_meters_per_unit: f64,
    pub(super) target_meters_per_unit: f64,
    pub(super) units_equal: bool,
}

/// Extracted schema type and physical geometry attribute specs for one prim in one layer.
pub(super) struct PrimGeometrySnapshot<'a> {
    pub(super) schema_type: Option<&'a str>,
    attributes: BTreeMap<&'a str, &'a TechnicalSpecRecord>,
}

/// Canonical ordered time-code key normalizing `-0.0` to `0.0`.
#[derive(Clone, Copy, Debug)]
pub(super) struct CanonicalTimeKey(f64);

impl CanonicalTimeKey {
    fn try_new(raw: f64) -> Option<Self> {
        if !raw.is_finite() {
            return None;
        }
        Some(Self(normalize_zero(raw)))
    }
}

impl PartialEq for CanonicalTimeKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for CanonicalTimeKey {}

impl PartialOrd for CanonicalTimeKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CanonicalTimeKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// One evaluation slice over authored defaults or a synchronized time sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EvaluationSlice {
    Default,
    TimeSample(CanonicalTimeKey),
}

/// Read-only view of a prim's geometry attribute values at one [`EvaluationSlice`].
pub(super) struct SliceView<'a> {
    snapshot: &'a PrimGeometrySnapshot<'a>,
    slice: EvaluationSlice,
}

impl<'a> SliceView<'a> {
    #[must_use]
    pub(super) fn new(snapshot: &'a PrimGeometrySnapshot<'a>, slice: EvaluationSlice) -> Self {
        Self { snapshot, slice }
    }

    /// Resolves the authored value of `attr_name` at this evaluation slice.
    #[must_use]
    pub(super) fn attr_value(&self, attr_name: &str) -> Option<&'a CanonicalValue> {
        let spec = self.snapshot.attributes.get(attr_name)?;
        let field = spec.fields.get(attr_name)?;
        match self.slice {
            EvaluationSlice::Default => field.default_value.as_ref(),
            EvaluationSlice::TimeSample(target_time) => {
                if !field.time_samples.is_empty() {
                    field.time_samples.iter().find_map(|sample| {
                        let sample_key = CanonicalTimeKey::try_new(sample.time_code)?;
                        (sample_key == target_time).then_some(&sample.value)
                    })
                } else {
                    field.default_value.as_ref()
                }
            }
        }
    }
}

/// Validates stage unit scale and up-axis compatibility across baseline and target.
pub(super) fn validate_stage_units(
    baseline: &StageUnitContext,
    target: &StageUnitContext,
) -> Result<UnitFactors, GeometryEquivalenceOutcome> {
    if !baseline.meters_per_unit.is_finite() || baseline.meters_per_unit <= 0.0 {
        return Err(GeometryEquivalenceOutcome::Uncertain {
            reason: format!(
                "invalid baseline metersPerUnit value: {}",
                baseline.meters_per_unit
            ),
        });
    }
    if !target.meters_per_unit.is_finite() || target.meters_per_unit <= 0.0 {
        return Err(GeometryEquivalenceOutcome::Uncertain {
            reason: format!(
                "invalid target metersPerUnit value: {}",
                target.meters_per_unit
            ),
        });
    }
    if baseline.up_axis.is_empty() || target.up_axis.is_empty() {
        return Err(GeometryEquivalenceOutcome::Uncertain {
            reason: "stage upAxis metadata is empty".to_owned(),
        });
    }
    if baseline.up_axis != target.up_axis {
        return Err(GeometryEquivalenceOutcome::Uncertain {
            reason: format!(
                "stage upAxis differs between baseline '{}' and target '{}'",
                baseline.up_axis, target.up_axis
            ),
        });
    }

    Ok(UnitFactors {
        baseline_meters_per_unit: baseline.meters_per_unit,
        target_meters_per_unit: target.meters_per_unit,
        units_equal: canonical_f64_eq(baseline.meters_per_unit, target.meters_per_unit),
    })
}

/// Converts a nanometer tolerance into canonical meters.
#[must_use]
pub(super) fn tolerance_meters(tolerance_nanometers: u64) -> f64 {
    (tolerance_nanometers as f64) * 1e-9
}

/// Converts a proven deviation in meters to nanometers clamped to `tolerance_nanometers`.
#[must_use]
pub(super) fn meters_to_nanometers_clamped(meters: f64, tolerance_nanometers: u64) -> u64 {
    if !meters.is_finite() || meters <= 0.0 {
        return 0;
    }
    let rounded = (meters * 1e9).round();
    if !rounded.is_finite() || rounded <= 0.0 {
        return 0;
    }
    let raw = if rounded >= (u64::MAX as f64) {
        u64::MAX
    } else {
        rounded as u64
    };
    raw.min(tolerance_nanometers)
}

/// Converts an observed violation distance in meters to nanometers (at least `1` when positive).
#[must_use]
pub(super) fn meters_to_nanometers_changed(meters: f64) -> u64 {
    if !meters.is_finite() || meters <= 0.0 {
        return 0;
    }
    let rounded = (meters * 1e9).round();
    if !rounded.is_finite() || rounded >= (u64::MAX as f64) {
        return u64::MAX;
    }
    (rounded as u64).max(1)
}

/// Quantizes a 3D meter coordinate into a sortable exact key for Stage 3 signatures.
///
/// Uses `10 nm` bins when `tolerance_nanometers >= 100`, `1 nm` bins for `1..100`,
/// and exact normalized IEEE-754 bit order when `tolerance_nanometers == 0`.
#[must_use]
pub(super) fn quantize_point_meters(point: Vec3, tolerance_nanometers: u64) -> Option<[u64; 3]> {
    let qx = quantize_coord(point.x, tolerance_nanometers)?;
    let qy = quantize_coord(point.y, tolerance_nanometers)?;
    let qz = quantize_coord(point.z, tolerance_nanometers)?;
    Some([qx, qy, qz])
}

fn quantize_coord(coord: f64, tolerance_nanometers: u64) -> Option<u64> {
    if !coord.is_finite() {
        return None;
    }
    if tolerance_nanometers == 0 {
        return Some(f64_to_sortable_bits(coord));
    }
    let scale = if tolerance_nanometers >= 100 {
        1e8 // 10 nm bins
    } else {
        1e9 // 1 nm bins
    };
    let scaled = (coord * scale).round();
    if !scaled.is_finite() || scaled < (i64::MIN as f64) || scaled > (i64::MAX as f64) {
        return None;
    }
    let signed = scaled as i64;
    Some((signed as u64) ^ (1u64 << 63))
}

fn f64_to_sortable_bits(value: f64) -> u64 {
    let bits = normalize_zero(value).to_bits();
    if (bits >> 63) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    }
}

/// Collects the authored schema type and physical geometry attribute specs for a prim.
#[must_use]
pub(super) fn collect_prim_geometry_snapshot<'a>(
    index: &'a DerivedSemanticIndex,
    layer_id: &str,
    prim_path: &str,
) -> PrimGeometrySnapshot<'a> {
    let mut schema_type: Option<&'a str> = None;
    let mut raw_attributes: Vec<(&'a str, &'a TechnicalSpecRecord)> = Vec::new();

    for (spec_key, record) in &index.technical_specs {
        if spec_key.logical_layer_id() != layer_id || record.prim_path != prim_path {
            continue;
        }
        match spec_key.spec_kind() {
            TechnicalSpecKind::Prim => {
                if record.type_name.is_some() {
                    schema_type = record.type_name.as_deref();
                }
            }
            TechnicalSpecKind::Variant => {
                if schema_type.is_none() && record.type_name.is_some() {
                    schema_type = record.type_name.as_deref();
                }
            }
            TechnicalSpecKind::Attribute => {
                if let Some((_, prop_name)) = spec_key.spec_path().rsplit_once('.') {
                    raw_attributes.push((prop_name, record));
                }
            }
            TechnicalSpecKind::PseudoRoot
            | TechnicalSpecKind::Relationship
            | TechnicalSpecKind::VariantSet => {}
        }
    }

    let mut attributes = BTreeMap::new();
    for (prop_name, record) in raw_attributes {
        if is_geometry_field(schema_type, prop_name) {
            attributes.insert(prop_name, record);
        }
    }

    PrimGeometrySnapshot {
        schema_type,
        attributes,
    }
}

/// Runs schema, spline, interpolation, variability, connection, and Stage 1 exact-equal checks.
#[must_use]
pub(super) fn precheck_and_exact_equal(
    baseline: &PrimGeometrySnapshot<'_>,
    target: &PrimGeometrySnapshot<'_>,
    units: &UnitFactors,
) -> Option<GeometryEquivalenceOutcome> {
    if baseline.schema_type != target.schema_type {
        return Some(GeometryEquivalenceOutcome::Changed {
            reason: format!(
                "geometry prim schema changed from {:?} to {:?}",
                baseline.schema_type, target.schema_type
            ),
            observed_deviation_nanometers: None,
        });
    }

    let mut all_attrs: BTreeSet<&str> = BTreeSet::new();
    all_attrs.extend(baseline.attributes.keys().copied());
    all_attrs.extend(target.attributes.keys().copied());

    for &attr_name in &all_attrs {
        let base_spec = baseline.attributes.get(attr_name).copied();
        let target_spec = target.attributes.get(attr_name).copied();

        if has_meta_field(base_spec, "spline") || has_meta_field(target_spec, "spline") {
            return Some(GeometryEquivalenceOutcome::Uncertain {
                reason: format!("geometry attribute '{attr_name}' uses authored spline metadata"),
            });
        }

        if !opt_field_eq(
            get_meta_field(base_spec, "interpolation"),
            get_meta_field(target_spec, "interpolation"),
        ) {
            return Some(GeometryEquivalenceOutcome::Changed {
                reason: format!("geometry attribute '{attr_name}' interpolation metadata changed"),
                observed_deviation_nanometers: None,
            });
        }

        if !opt_field_eq(
            get_meta_field(base_spec, "variability"),
            get_meta_field(target_spec, "variability"),
        ) {
            return Some(GeometryEquivalenceOutcome::Changed {
                reason: format!("geometry attribute '{attr_name}' variability metadata changed"),
                observed_deviation_nanometers: None,
            });
        }

        let base_targets = base_spec
            .and_then(|spec| spec.fields.get(attr_name))
            .map_or(&[][..], |field| field.ordered_targets.as_slice());
        let target_targets = target_spec
            .and_then(|spec| spec.fields.get(attr_name))
            .map_or(&[][..], |field| field.ordered_targets.as_slice());
        if base_targets != target_targets {
            return Some(GeometryEquivalenceOutcome::Changed {
                reason: format!("geometry attribute '{attr_name}' connection targets changed"),
                observed_deviation_nanometers: None,
            });
        }
    }

    if units.units_equal
        && baseline.attributes.len() == target.attributes.len()
        && baseline
            .attributes
            .iter()
            .zip(target.attributes.iter())
            .all(|((k_a, spec_a), (k_b, spec_b))| k_a == k_b && spec_fields_equal(spec_a, spec_b))
    {
        return Some(GeometryEquivalenceOutcome::ExactEqual);
    }

    for &attr_name in &all_attrs {
        let has_connection = baseline
            .attributes
            .get(attr_name)
            .and_then(|spec| spec.fields.get(attr_name))
            .is_some_and(|field| !field.ordered_targets.is_empty())
            || target
                .attributes
                .get(attr_name)
                .and_then(|spec| spec.fields.get(attr_name))
                .is_some_and(|field| !field.ordered_targets.is_empty());
        if has_connection {
            return Some(GeometryEquivalenceOutcome::Uncertain {
                reason: format!("geometry attribute '{attr_name}' is driven by connectionPaths"),
            });
        }
    }

    None
}

/// Builds the synchronized list of default and time-sample slices to evaluate.
pub(super) fn build_evaluation_schedule(
    baseline: &PrimGeometrySnapshot<'_>,
    target: &PrimGeometrySnapshot<'_>,
    primary_required_attr: Option<&str>,
) -> Result<Vec<EvaluationSlice>, GeometryEquivalenceOutcome> {
    let mut all_attrs: BTreeSet<&str> = BTreeSet::new();
    all_attrs.extend(baseline.attributes.keys().copied());
    all_attrs.extend(target.attributes.keys().copied());

    let mut union_times: BTreeSet<CanonicalTimeKey> = BTreeSet::new();
    let mut timed_attrs: Vec<&str> = Vec::new();

    for &attr_name in &all_attrs {
        let base_times = collect_attr_time_keys(baseline, attr_name)?;
        let target_times = collect_attr_time_keys(target, attr_name)?;
        if base_times != target_times {
            return Err(GeometryEquivalenceOutcome::Changed {
                reason: format!(
                    "geometry attribute '{attr_name}' timeSamples time-code sets differ"
                ),
                observed_deviation_nanometers: None,
            });
        }
        if !base_times.is_empty() {
            timed_attrs.push(attr_name);
            union_times.extend(base_times);
        }
    }

    if union_times.is_empty() {
        return Ok(vec![EvaluationSlice::Default]);
    }

    for &attr_name in &timed_attrs {
        let times = collect_attr_time_keys(baseline, attr_name)?;
        if times.len() != union_times.len() {
            return Err(GeometryEquivalenceOutcome::Uncertain {
                reason: format!(
                    "geometry attribute '{attr_name}' has asynchronous timeSamples across attributes"
                ),
            });
        }
    }

    let mut slices: Vec<EvaluationSlice> = union_times
        .into_iter()
        .map(EvaluationSlice::TimeSample)
        .collect();

    match primary_required_attr {
        Some(required) => {
            let base_has_default = has_default_value(baseline, required);
            let target_has_default = has_default_value(target, required);
            if base_has_default != target_has_default {
                return Err(GeometryEquivalenceOutcome::Changed {
                    reason: format!(
                        "geometry attribute '{required}' default value presence changed"
                    ),
                    observed_deviation_nanometers: None,
                });
            }
            if base_has_default {
                slices.push(EvaluationSlice::Default);
            }
        }
        None => {
            let any_default = all_attrs
                .iter()
                .any(|&attr| has_default_value(baseline, attr) || has_default_value(target, attr));
            if any_default {
                slices.push(EvaluationSlice::Default);
            }
        }
    }

    Ok(slices)
}

/// Validates target `extent` against the actual normalized target AABB when proven equivalent.
#[must_use]
pub(super) fn verify_target_extent(
    target_view: &SliceView<'_>,
    target_meters_per_unit: f64,
    actual_target_aabb: Option<Aabb3>,
    tolerance_meters: f64,
    outcome: GeometryEquivalenceOutcome,
) -> GeometryEquivalenceOutcome {
    if !matches!(outcome, GeometryEquivalenceOutcome::ProvenEquivalent { .. }) {
        return outcome;
    }
    let Some(extent_value) = target_view.attr_value("extent") else {
        return outcome;
    };

    let extent_aabb = match decode_extent_meters(extent_value, target_meters_per_unit) {
        Ok(aabb) => aabb,
        Err(reason) => return GeometryEquivalenceOutcome::Uncertain { reason },
    };

    let Some(actual) = actual_target_aabb else {
        return GeometryEquivalenceOutcome::Changed {
            reason: "authored target extent disagrees with empty normalized geometry".to_owned(),
            observed_deviation_nanometers: None,
        };
    };

    let delta = extent_aabb.max_axis_delta(&actual);
    if delta > tolerance_meters {
        return GeometryEquivalenceOutcome::Changed {
            reason: "authored target extent disagrees with normalized geometry bounds".to_owned(),
            observed_deviation_nanometers: Some(meters_to_nanometers_changed(delta)),
        };
    }

    outcome
}

/// Combines outcomes across time slices using strict worst-case precedence:
/// `Changed` > `Uncertain` > `ProvenEquivalent` > `ExactEqual`.
#[must_use]
pub(super) fn merge_outcomes(
    current: Option<GeometryEquivalenceOutcome>,
    next: GeometryEquivalenceOutcome,
) -> GeometryEquivalenceOutcome {
    let Some(existing) = current else {
        return next;
    };
    match (existing, next) {
        (
            GeometryEquivalenceOutcome::Changed {
                reason,
                observed_deviation_nanometers,
            },
            _,
        ) => GeometryEquivalenceOutcome::Changed {
            reason,
            observed_deviation_nanometers,
        },
        (
            _,
            GeometryEquivalenceOutcome::Changed {
                reason,
                observed_deviation_nanometers,
            },
        ) => GeometryEquivalenceOutcome::Changed {
            reason,
            observed_deviation_nanometers,
        },
        (GeometryEquivalenceOutcome::Uncertain { reason }, _)
        | (_, GeometryEquivalenceOutcome::Uncertain { reason }) => {
            GeometryEquivalenceOutcome::Uncertain { reason }
        }
        (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: method_a,
                max_observed_deviation_nanometers: dev_a,
            },
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: method_b,
                max_observed_deviation_nanometers: dev_b,
            },
        ) => GeometryEquivalenceOutcome::ProvenEquivalent {
            method: method_a.max(method_b),
            max_observed_deviation_nanometers: dev_a.max(dev_b),
        },
        (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method,
                max_observed_deviation_nanometers,
            },
            GeometryEquivalenceOutcome::ExactEqual,
        )
        | (
            GeometryEquivalenceOutcome::ExactEqual,
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method,
                max_observed_deviation_nanometers,
            },
        ) => GeometryEquivalenceOutcome::ProvenEquivalent {
            method,
            max_observed_deviation_nanometers,
        },
        (GeometryEquivalenceOutcome::ExactEqual, GeometryEquivalenceOutcome::ExactEqual) => {
            GeometryEquivalenceOutcome::ExactEqual
        }
    }
}

/// Decodes a finite scalar floating-point attribute value.
#[must_use]
pub(super) fn decode_scalar_f64(value: &CanonicalValue) -> Option<f64> {
    match value {
        CanonicalValue::Real(number) if number.is_finite() => Some(*number),
        CanonicalValue::Integer(number) => Some(*number as f64),
        _ => None,
    }
}

/// Decodes a boolean attribute value.
#[must_use]
pub(super) fn decode_bool(value: &CanonicalValue) -> Option<bool> {
    match value {
        CanonicalValue::Bool(flag) => Some(*flag),
        _ => None,
    }
}

/// Decodes a token or string attribute value.
#[must_use]
pub(super) fn decode_token(value: &CanonicalValue) -> Option<&str> {
    match value {
        CanonicalValue::Text(text) => Some(text.as_str()),
        _ => None,
    }
}

/// Decodes a flat `3 * N` point array and scales coordinates into canonical meters.
pub(super) fn decode_points_meters(
    value: &CanonicalValue,
    meters_per_unit: f64,
) -> Result<Vec<Vec3>, String> {
    let CanonicalValue::NumberArray(numbers) = value else {
        return Err("points attribute is not a numeric array".to_owned());
    };
    if !numbers.len().is_multiple_of(3) {
        return Err(format!(
            "points array length {} is not a multiple of 3",
            numbers.len()
        ));
    }
    let mut points = Vec::with_capacity(numbers.len() / 3);
    for chunk in numbers.chunks_exact(3) {
        let x = chunk[0] * meters_per_unit;
        let y = chunk[1] * meters_per_unit;
        let z = chunk[2] * meters_per_unit;
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return Err("points attribute contains non-finite coordinates".to_owned());
        }
        points.push(Vec3::new(x, y, z));
    }
    Ok(points)
}

/// Decodes an exact non-negative integer array (such as `faceVertexCounts` or indices).
pub(super) fn decode_exact_usize_array(
    value: &CanonicalValue,
    field_name: &str,
) -> Result<Vec<usize>, String> {
    let CanonicalValue::NumberArray(numbers) = value else {
        return Err(format!("{field_name} attribute is not a numeric array"));
    };
    let mut result = Vec::with_capacity(numbers.len());
    for &raw in numbers {
        if !raw.is_finite()
            || raw < 0.0
            || raw.fract() != 0.0
            || raw > MAX_EXACT_F64_INTEGER
            || raw > (usize::MAX as f64)
        {
            return Err(format!(
                "{field_name} contains non-integer or out-of-range value {raw}"
            ));
        }
        result.push(raw as usize);
    }
    Ok(result)
}

/// Decodes a finite numeric array (such as `widths`).
pub(super) fn decode_f64_array(
    value: &CanonicalValue,
    field_name: &str,
) -> Result<Vec<f64>, String> {
    let CanonicalValue::NumberArray(numbers) = value else {
        return Err(format!("{field_name} attribute is not a numeric array"));
    };
    for &number in numbers {
        if !number.is_finite() {
            return Err(format!("{field_name} contains non-finite value"));
        }
    }
    Ok(numbers.clone())
}

/// Decodes a 6-element `[min_x, min_y, min_z, max_x, max_y, max_z]` `extent` into meters.
fn decode_extent_meters(value: &CanonicalValue, meters_per_unit: f64) -> Result<Aabb3, String> {
    let CanonicalValue::NumberArray(numbers) = value else {
        return Err("extent attribute is not a numeric array".to_owned());
    };
    if numbers.len() != 6 {
        return Err(format!("extent array length {} is not 6", numbers.len()));
    }
    let min = Vec3::new(
        numbers[0] * meters_per_unit,
        numbers[1] * meters_per_unit,
        numbers[2] * meters_per_unit,
    );
    let max = Vec3::new(
        numbers[3] * meters_per_unit,
        numbers[4] * meters_per_unit,
        numbers[5] * meters_per_unit,
    );
    if !min.x.is_finite()
        || !min.y.is_finite()
        || !min.z.is_finite()
        || !max.x.is_finite()
        || !max.y.is_finite()
        || !max.z.is_finite()
    {
        return Err("extent contains non-finite bounds".to_owned());
    }
    if min.x > max.x || min.y > max.y || min.z > max.z {
        return Err("extent minimum exceeds maximum".to_owned());
    }
    Ok(Aabb3::from_min_max(min, max))
}

fn has_meta_field(spec: Option<&TechnicalSpecRecord>, meta_name: &str) -> bool {
    spec.is_some_and(|record| record.fields.contains_key(meta_name))
}

fn get_meta_field<'a>(
    spec: Option<&'a TechnicalSpecRecord>,
    meta_name: &str,
) -> Option<&'a TypedAuthoredField> {
    spec.and_then(|record| record.fields.get(meta_name))
}

fn has_default_value(snapshot: &PrimGeometrySnapshot<'_>, attr_name: &str) -> bool {
    snapshot
        .attributes
        .get(attr_name)
        .and_then(|spec| spec.fields.get(attr_name))
        .is_some_and(|field| field.default_value.is_some())
}

fn collect_attr_time_keys(
    snapshot: &PrimGeometrySnapshot<'_>,
    attr_name: &str,
) -> Result<BTreeSet<CanonicalTimeKey>, GeometryEquivalenceOutcome> {
    let mut keys = BTreeSet::new();
    let Some(field) = snapshot
        .attributes
        .get(attr_name)
        .and_then(|spec| spec.fields.get(attr_name))
    else {
        return Ok(keys);
    };
    for sample in &field.time_samples {
        let Some(key) = CanonicalTimeKey::try_new(sample.time_code) else {
            return Err(GeometryEquivalenceOutcome::Uncertain {
                reason: format!(
                    "geometry attribute '{attr_name}' contains non-finite timeSample code"
                ),
            });
        };
        keys.insert(key);
    }
    Ok(keys)
}

fn spec_fields_equal(left: &TechnicalSpecRecord, right: &TechnicalSpecRecord) -> bool {
    left.fields.len() == right.fields.len()
        && left
            .fields
            .iter()
            .zip(right.fields.iter())
            .all(|((k_a, f_a), (k_b, f_b))| k_a == k_b && canonical_field_eq(f_a, f_b))
}

fn opt_field_eq(left: Option<&TypedAuthoredField>, right: Option<&TypedAuthoredField>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => canonical_field_eq(a, b),
        _ => false,
    }
}

fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}
