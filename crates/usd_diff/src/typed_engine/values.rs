//! Canonical typed value comparison, temporal sample diffing, and schema list parsing.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use usd_model::{
    CanonicalValue, StageUnitContext, TechnicalSpecRecord, TemporalChangeDetail, TemporalQualifier,
    TimedValueSample, TypedAuthoredField,
};

/// Canonical floating-point equality where `-0.0 == +0.0` and `NaN == NaN`.
#[must_use]
pub(crate) fn canonical_f64_eq(left: f64, right: f64) -> bool {
    if left.is_nan() && right.is_nan() {
        return true;
    }
    normalize_f64(left).to_bits() == normalize_f64(right).to_bits()
}

/// Canonical optional floating-point equality.
#[must_use]
pub(crate) fn opt_canonical_f64_eq(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => canonical_f64_eq(a, b),
        _ => false,
    }
}

/// Canonical equality for [`CanonicalValue`].
///
/// Strictly distinguishes variants (`Null` vs `Text("")` vs `NumberArray([])`)
/// while normalizing `-0.0 == +0.0` and `NaN == NaN`.
#[must_use]
fn canonical_value_eq(left: &CanonicalValue, right: &CanonicalValue) -> bool {
    match (left, right) {
        (CanonicalValue::Null, CanonicalValue::Null) => true,
        (CanonicalValue::Bool(a), CanonicalValue::Bool(b)) => a == b,
        (CanonicalValue::Integer(a), CanonicalValue::Integer(b)) => a == b,
        (CanonicalValue::Real(a), CanonicalValue::Real(b)) => canonical_f64_eq(*a, *b),
        (CanonicalValue::Text(a), CanonicalValue::Text(b)) => a == b,
        (CanonicalValue::TextArray(a), CanonicalValue::TextArray(b)) => a == b,
        (CanonicalValue::NumberArray(a), CanonicalValue::NumberArray(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(x, y)| canonical_f64_eq(*x, *y))
        }
        (CanonicalValue::Json(a), CanonicalValue::Json(b)) => a == b,
        _ => false,
    }
}

/// Canonical equality for optional [`CanonicalValue`]s, distinguishing `None` from `Some(Null)`.
#[must_use]
pub(crate) fn opt_canonical_value_eq(
    left: Option<&CanonicalValue>,
    right: Option<&CanonicalValue>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => canonical_value_eq(a, b),
        _ => false,
    }
}

/// Returns `true` when two [`StageUnitContext`] values are canonically equal.
#[must_use]
pub(crate) fn stage_units_equal(left: &StageUnitContext, right: &StageUnitContext) -> bool {
    canonical_f64_eq(left.meters_per_unit, right.meters_per_unit)
        && left.up_axis == right.up_axis
        && opt_canonical_f64_eq(left.time_codes_per_second, right.time_codes_per_second)
        && opt_canonical_f64_eq(left.frames_per_second, right.frames_per_second)
        && opt_canonical_f64_eq(left.start_time_code, right.start_time_code)
        && opt_canonical_f64_eq(left.end_time_code, right.end_time_code)
}

/// Returns `true` when two [`TypedAuthoredField`] records are canonically equal across
/// type, value, samples, ordered targets, measurement, display name, and custom flag.
#[must_use]
pub(crate) fn canonical_field_eq(left: &TypedAuthoredField, right: &TypedAuthoredField) -> bool {
    left.name == right.name
        && left.usd_type_name == right.usd_type_name
        && opt_canonical_value_eq(left.default_value.as_ref(), right.default_value.as_ref())
        && left.ordered_targets == right.ordered_targets
        && left.measurement == right.measurement
        && left.display_name == right.display_name
        && left.is_custom == right.is_custom
        && diff_time_samples(&left.time_samples, &right.time_samples).is_none()
}

/// Computes an exact per-time-code diff between two authored sample sequences.
///
/// Returns `None` when both sequences represent identical time codes and values
/// after canonical float normalization.
#[must_use]
pub(crate) fn diff_time_samples(
    old: &[TimedValueSample],
    new: &[TimedValueSample],
) -> Option<TemporalChangeDetail> {
    let old_map = index_time_samples(old);
    let new_map = index_time_samples(new);

    let mut added_time_codes = Vec::new();
    let mut removed_time_codes = Vec::new();
    let mut modified_time_codes = Vec::new();

    for (key, old_value) in &old_map {
        match new_map.get(key) {
            None => removed_time_codes.push(key.value()),
            Some(new_value) => {
                if !canonical_value_eq(old_value, new_value) {
                    modified_time_codes.push(key.value());
                }
            }
        }
    }

    for key in new_map.keys() {
        if !old_map.contains_key(key) {
            added_time_codes.push(key.value());
        }
    }

    let mut qualifiers = Vec::new();
    if !added_time_codes.is_empty() {
        qualifiers.push(TemporalQualifier::TimeSamplesAdded);
    }
    if !removed_time_codes.is_empty() {
        qualifiers.push(TemporalQualifier::TimeSamplesRemoved);
    }
    if !modified_time_codes.is_empty() {
        qualifiers.push(TemporalQualifier::TimeSamplesModified);
    }

    if qualifiers.is_empty() {
        return None;
    }

    Some(TemporalChangeDetail {
        qualifiers,
        added_time_codes,
        removed_time_codes,
        modified_time_codes,
        old_interpolation: None,
        new_interpolation: None,
    })
}

/// Extracts applied API schema names from a container spec's `apiSchemas` field.
#[must_use]
pub(crate) fn extract_api_schemas(spec: &TechnicalSpecRecord) -> Vec<String> {
    let Some(field) = spec.fields.get("apiSchemas") else {
        return Vec::new();
    };
    match field.default_value.as_ref() {
        Some(CanonicalValue::TextArray(items)) => items.clone(),
        Some(CanonicalValue::Text(single)) => vec![single.clone()],
        Some(CanonicalValue::Json(raw)) => parse_api_schemas_json(raw),
        _ => Vec::new(),
    }
}

/// Extracts a textual representation of a metadata value such as `interpolation`.
#[must_use]
pub(crate) fn extract_text_value(value: Option<&CanonicalValue>) -> Option<String> {
    match value {
        Some(CanonicalValue::Text(text)) => Some(text.clone()),
        Some(CanonicalValue::Json(raw)) => Some(raw.clone()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct CanonicalTimeCode(f64);

impl CanonicalTimeCode {
    fn new(raw: f64) -> Self {
        Self(normalize_f64(raw))
    }

    fn value(self) -> f64 {
        self.0
    }
}

impl PartialEq for CanonicalTimeCode {
    fn eq(&self, other: &Self) -> bool {
        canonical_f64_eq(self.0, other.0)
    }
}

impl Eq for CanonicalTimeCode {}

impl PartialOrd for CanonicalTimeCode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CanonicalTimeCode {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.0.is_nan() && other.0.is_nan() {
            return Ordering::Equal;
        }
        self.0.total_cmp(&other.0)
    }
}

fn normalize_f64(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else if value.is_nan() {
        f64::NAN
    } else {
        value
    }
}

fn index_time_samples(
    samples: &[TimedValueSample],
) -> BTreeMap<CanonicalTimeCode, &CanonicalValue> {
    let mut map = BTreeMap::new();
    for sample in samples {
        map.insert(CanonicalTimeCode::new(sample.time_code), &sample.value);
    }
    map
}

fn parse_api_schemas_json(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        return parse_json_string_array(trimmed);
    }

    const INCLUDED_KEYS: [&str; 5] = [
        "explicit_items",
        "prepended_items",
        "appended_items",
        "added_items",
        "ordered_items",
    ];

    let mut schemas = Vec::new();
    for key in INCLUDED_KEYS {
        let needle = format!("\"{key}\"");
        let Some(key_pos) = trimmed.find(&needle) else {
            continue;
        };
        let after_key = &trimmed[key_pos + needle.len()..];
        let Some(colon_pos) = after_key.find(':') else {
            continue;
        };
        let after_colon = after_key[colon_pos + 1..].trim_start();
        if after_colon.starts_with('[') {
            for item in parse_json_string_array(after_colon) {
                if !schemas.contains(&item) {
                    schemas.push(item);
                }
            }
        }
    }
    schemas
}

fn parse_json_string_array(input: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut chars = input.chars().peekable();
    if chars.next() != Some('[') {
        return result;
    }

    while let Some(ch) = chars.next() {
        match ch {
            ']' => break,
            '"' => {
                let mut current = String::new();
                while let Some(inner) = chars.next() {
                    match inner {
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                current.push(escaped);
                            }
                        }
                        '"' => break,
                        other => current.push(other),
                    }
                }
                if !current.is_empty() {
                    result.push(current);
                }
            }
            _ => {}
        }
    }
    result
}
