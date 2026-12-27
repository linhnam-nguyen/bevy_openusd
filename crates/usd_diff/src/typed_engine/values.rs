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

/// Returns `true` when comparing two optional `customData` values shows a change
/// restricted exclusively to the top-level `"nemeton"` key while every unrelated
/// key/value pair is identical.
///
/// Fails closed (`false`) if either side is non-JSON or not a valid JSON object,
/// or if neither side contains `"nemeton"`.
#[must_use]
pub(crate) fn custom_data_diff_is_nemeton_only(
    old: Option<&CanonicalValue>,
    new: Option<&CanonicalValue>,
) -> bool {
    let Some((old_has_nemeton, old_unrelated)) = split_custom_data_unrelated(old) else {
        return false;
    };
    let Some((new_has_nemeton, new_unrelated)) = split_custom_data_unrelated(new) else {
        return false;
    };
    (old_has_nemeton || new_has_nemeton) && old_unrelated == new_unrelated
}

fn split_custom_data_unrelated(
    value: Option<&CanonicalValue>,
) -> Option<(bool, BTreeMap<String, String>)> {
    match value {
        None => Some((false, BTreeMap::new())),
        Some(CanonicalValue::Json(raw)) => {
            let mut entries = parse_json_object_top_level(raw)?;
            let had_nemeton = entries.remove("nemeton").is_some();
            Some((had_nemeton, entries))
        }
        Some(_) => None,
    }
}

fn parse_json_object_top_level(raw: &str) -> Option<BTreeMap<String, String>> {
    let bytes = raw.as_bytes();
    let mut pos = skip_json_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return None;
    }
    pos = skip_json_ws(bytes, pos + 1);

    let mut entries = BTreeMap::new();
    if bytes.get(pos) == Some(&b'}') {
        pos = skip_json_ws(bytes, pos + 1);
        return (pos == bytes.len()).then_some(entries);
    }

    loop {
        let (key, next_pos) = parse_json_string(raw, pos)?;
        pos = skip_json_ws(bytes, next_pos);
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_json_ws(bytes, pos + 1);
        let value_start = pos;
        let value_end = skip_json_value(bytes, pos)?;
        let value_slice = raw[value_start..value_end].trim().to_owned();
        entries.insert(key, value_slice);

        pos = skip_json_ws(bytes, value_end);
        match bytes.get(pos) {
            Some(&b',') => {
                pos = skip_json_ws(bytes, pos + 1);
            }
            Some(&b'}') => {
                pos = skip_json_ws(bytes, pos + 1);
                return (pos == bytes.len()).then_some(entries);
            }
            _ => return None,
        }
    }
}

fn skip_json_ws(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&b) = bytes.get(pos) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

fn parse_json_string(raw: &str, start: usize) -> Option<(String, usize)> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut pos = start + 1;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'"' {
            return Some((out, pos + 1));
        }
        if b == b'\\' {
            pos += 1;
            let esc = *bytes.get(pos)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex = raw.get(pos + 1..pos + 5)?;
                    let code = u32::from_str_radix(hex, 16).ok()?;
                    let ch = char::from_u32(code)?;
                    out.push(ch);
                    pos += 4;
                }
                _ => return None,
            }
            pos += 1;
        } else {
            let ch = raw[pos..].chars().next()?;
            out.push(ch);
            pos += ch.len_utf8();
        }
    }
    None
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    let first = *bytes.get(start)?;
    match first {
        b'"' => skip_json_string_bytes(bytes, start),
        b'{' | b'[' => {
            let mut stack = vec![first];
            let mut pos = start + 1;
            while pos < bytes.len() {
                match bytes[pos] {
                    b'"' => {
                        pos = skip_json_string_bytes(bytes, pos)?;
                    }
                    b'{' | b'[' => {
                        stack.push(bytes[pos]);
                        pos += 1;
                    }
                    b'}' => {
                        if stack.pop() != Some(b'{') {
                            return None;
                        }
                        pos += 1;
                        if stack.is_empty() {
                            return Some(pos);
                        }
                    }
                    b']' => {
                        if stack.pop() != Some(b'[') {
                            return None;
                        }
                        pos += 1;
                        if stack.is_empty() {
                            return Some(pos);
                        }
                    }
                    _ => pos += 1,
                }
            }
            None
        }
        _ => {
            let mut pos = start;
            while let Some(&b) = bytes.get(pos) {
                if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                pos += 1;
            }
            (pos > start).then_some(pos)
        }
    }
}

fn skip_json_string_bytes(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Some(pos + 1),
            b'\\' => {
                if pos + 1 >= bytes.len() {
                    return None;
                }
                pos += 2;
            }
            _ => pos += 1,
        }
    }
    None
}
