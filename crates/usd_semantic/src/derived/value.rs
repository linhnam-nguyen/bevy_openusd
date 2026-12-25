//! Deterministic conversion of OpenUSD `vt::Value` fields and target lists
//! into canonical semantic values and explicit unsupported-value diagnostics.

use openusd::sdf::{FieldKey, Payload, Reference};
use openusd::vt::Value;
use usd_model::{CanonicalValue, ExtractionDiagnostic};

use crate::derived::value_json::{
    serialize_dictionary_json, serialize_json_value, serialize_layer_offsets, serialize_list_op,
    serialize_payload, serialize_payload_list_op, serialize_reference_list_op,
    serialize_time_samples_json, serialize_value_json, serialize_value_vec_json,
    serialize_variant_map_json, specifier_str,
};
use crate::metadata::canonical_value;

pub(super) fn decode_text_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Token(token) => Some(token.as_str().to_owned()),
        Value::AssetPath(path) => Some(path.as_str().to_owned()),
        Value::UnregisteredValue(literal) => decode_unregistered_text(literal),
        _ => None,
    }
}

pub(super) fn decode_f64_value(value: &Value) -> Option<f64> {
    match value {
        Value::Double(number) => Some(*number),
        Value::Float(number) => Some(f64::from(*number)),
        Value::Half(number) => Some(f64::from(f32::from(*number))),
        Value::Int(number) => Some(f64::from(*number)),
        Value::Int64(number) => Some(*number as f64),
        Value::Uint(number) => Some(f64::from(*number)),
        Value::Uint64(number) => Some(*number as f64),
        Value::UnregisteredValue(literal) => literal.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn decode_unregistered_text(literal: &str) -> Option<String> {
    let trimmed = literal.trim();
    for quote in ["\"\"\"", "'''", "\"", "'"] {
        if trimmed.len() >= quote.len() * 2
            && trimmed.starts_with(quote)
            && trimmed.ends_with(quote)
        {
            return Some(trimmed[quote.len()..trimmed.len() - quote.len()].to_owned());
        }
    }
    if trimmed.is_empty()
        || trimmed == "None"
        || trimmed == "true"
        || trimmed == "false"
        || trimmed.starts_with('[')
        || trimmed.starts_with('(')
        || trimmed.starts_with('{')
        || trimmed.starts_with('@')
        || trimmed.parse::<f64>().is_ok()
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(super) fn extract_ordered_path_targets(value: &Value) -> Vec<String> {
    match value {
        Value::PathListOp(list_op) => list_op
            .flatten()
            .into_iter()
            .map(|target| target.as_str().to_owned())
            .collect(),
        Value::PathVec(paths) => paths
            .iter()
            .map(|target| target.as_str().to_owned())
            .collect(),
        Value::Path(target) => vec![target.as_str().to_owned()],
        _ => Vec::new(),
    }
}

pub(super) fn extract_container_targets(field_name: &str, value: &Value) -> Vec<String> {
    if field_name == FieldKey::SubLayers.as_str() {
        return match value {
            Value::StringVec(items) => items.clone(),
            Value::StringListOp(op) => op.flatten(),
            Value::AssetPathVec(items) => {
                items.iter().map(|item| item.as_str().to_owned()).collect()
            }
            _ => Vec::new(),
        };
    }
    if field_name == FieldKey::References.as_str() {
        return match value {
            Value::ReferenceListOp(op) => op
                .flatten()
                .into_iter()
                .map(|reference| format_reference_target(&reference))
                .collect(),
            _ => Vec::new(),
        };
    }
    if field_name == FieldKey::Payload.as_str() {
        return match value {
            Value::PayloadListOp(op) => op
                .flatten()
                .into_iter()
                .map(|payload| format_payload_target(&payload))
                .collect(),
            Value::Payload(payload) => vec![format_payload_target(payload)],
            _ => Vec::new(),
        };
    }
    if field_name == FieldKey::InheritPaths.as_str() || field_name == FieldKey::Specializes.as_str()
    {
        return extract_ordered_path_targets(value);
    }
    Vec::new()
}

pub(super) fn format_reference_target(reference: &Reference) -> String {
    if reference.asset_path.is_empty() {
        reference.prim_path.as_str().to_owned()
    } else if reference.prim_path.is_empty() {
        reference.asset_path.clone()
    } else {
        format!("{}<{}>", reference.asset_path, reference.prim_path.as_str())
    }
}

pub(super) fn format_payload_target(payload: &Payload) -> String {
    if payload.asset_path.is_empty() {
        payload.prim_path.as_str().to_owned()
    } else if payload.prim_path.is_empty() {
        payload.asset_path.clone()
    } else {
        format!("{}<{}>", payload.asset_path, payload.prim_path.as_str())
    }
}

pub(super) fn convert_authored_value(
    layer_id: &str,
    spec_path: &str,
    field: &str,
    value: Value,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> CanonicalValue {
    match value {
        Value::Opaque => record_unsupported(
            layer_id,
            spec_path,
            field,
            "opaque USD value cannot be represented directly".to_owned(),
            serialize_value_json(&Value::Opaque),
            diagnostics,
        ),
        Value::Value => record_unsupported(
            layer_id,
            spec_path,
            field,
            "untyped placeholder Value cannot be represented directly".to_owned(),
            serialize_value_json(&Value::Value),
            diagnostics,
        ),
        Value::ValueVec(values) => record_unsupported(
            layer_id,
            spec_path,
            field,
            format!(
                "heterogeneous ValueVec ({} elements) is unsupported",
                values.len()
            ),
            serialize_value_vec_json(&values),
            diagnostics,
        ),
        Value::PathExpression(expr) => record_unsupported(
            layer_id,
            spec_path,
            field,
            "PathExpression value is unsupported".to_owned(),
            serialize_json_value(&serde_json::Value::String(format!("{expr:?}"))),
            diagnostics,
        ),
        Value::PathExpressionVec(exprs) => record_unsupported(
            layer_id,
            spec_path,
            field,
            format!(
                "PathExpressionVec ({} elements) is unsupported",
                exprs.len()
            ),
            serialize_json_value(&serde_json::Value::Array(
                exprs
                    .iter()
                    .map(|expr| serde_json::Value::String(format!("{expr:?}")))
                    .collect(),
            )),
            diagnostics,
        ),
        Value::LayerOffsetVec(offsets) => record_unsupported(
            layer_id,
            spec_path,
            field,
            format!("LayerOffsetVec ({} elements) is unsupported", offsets.len()),
            serialize_layer_offsets(&offsets),
            diagnostics,
        ),
        Value::UnregisteredValueListOp(op) => record_unsupported(
            layer_id,
            spec_path,
            field,
            "UnregisteredValueListOp is unsupported".to_owned(),
            serialize_list_op(&op, Clone::clone),
            diagnostics,
        ),
        Value::TimeSamples(samples) => record_unsupported(
            layer_id,
            spec_path,
            field,
            format!("unexpected nested TimeSamples ({} samples)", samples.len()),
            serialize_time_samples_json(&samples),
            diagnostics,
        ),
        Value::Vec2hVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [f64::from(f32::from(v.x)), f64::from(f32::from(v.y))])
                .collect(),
        ),
        Value::Vec2fVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [f64::from(v.x), f64::from(v.y)])
                .collect(),
        ),
        Value::Vec2dVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().flat_map(|v| [v.x, v.y]).collect())
        }
        Value::Vec2iVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [f64::from(v.x), f64::from(v.y)])
                .collect(),
        ),
        Value::Vec3hVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(f32::from(v.x)),
                        f64::from(f32::from(v.y)),
                        f64::from(f32::from(v.z)),
                    ]
                })
                .collect(),
        ),
        Value::Vec3fVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [f64::from(v.x), f64::from(v.y), f64::from(v.z)])
                .collect(),
        ),
        Value::Vec3dVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().flat_map(|v| [v.x, v.y, v.z]).collect())
        }
        Value::Vec3iVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [f64::from(v.x), f64::from(v.y), f64::from(v.z)])
                .collect(),
        ),
        Value::Vec4hVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(f32::from(v.x)),
                        f64::from(f32::from(v.y)),
                        f64::from(f32::from(v.z)),
                        f64::from(f32::from(v.w)),
                    ]
                })
                .collect(),
        ),
        Value::Vec4fVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(v.x),
                        f64::from(v.y),
                        f64::from(v.z),
                        f64::from(v.w),
                    ]
                })
                .collect(),
        ),
        Value::Vec4dVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [v.x, v.y, v.z, v.w])
                .collect(),
        ),
        Value::Vec4iVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(v.x),
                        f64::from(v.y),
                        f64::from(v.z),
                        f64::from(v.w),
                    ]
                })
                .collect(),
        ),
        Value::QuathVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(f32::from(v.w)),
                        f64::from(f32::from(v.x)),
                        f64::from(f32::from(v.y)),
                        f64::from(f32::from(v.z)),
                    ]
                })
                .collect(),
        ),
        Value::QuatfVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| {
                    [
                        f64::from(v.w),
                        f64::from(v.x),
                        f64::from(v.y),
                        f64::from(v.z),
                    ]
                })
                .collect(),
        ),
        Value::QuatdVec(values) => CanonicalValue::NumberArray(
            values
                .into_iter()
                .flat_map(|v| [v.w, v.x, v.y, v.z])
                .collect(),
        ),
        Value::Matrix2d(m) => CanonicalValue::NumberArray(m.0.to_vec()),
        Value::Matrix3d(m) => CanonicalValue::NumberArray(m.0.to_vec()),
        Value::Matrix2dVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().flat_map(|m| m.0).collect())
        }
        Value::Matrix3dVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().flat_map(|m| m.0).collect())
        }
        Value::Matrix4dVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().flat_map(|m| m.0).collect())
        }
        Value::Specifier(specifier) => CanonicalValue::Text(specifier_str(specifier).to_owned()),
        Value::Permission(permission) => CanonicalValue::Text(format!("{permission:?}")),
        Value::Variability(variability) => CanonicalValue::Text(format!("{variability:?}")),
        Value::Path(path) => CanonicalValue::Text(path.as_str().to_owned()),
        Value::TokenListOp(op) => {
            CanonicalValue::Json(serialize_list_op(&op, |token| token.as_str().to_owned()))
        }
        Value::StringListOp(op) => CanonicalValue::Json(serialize_list_op(&op, Clone::clone)),
        Value::PathListOp(op) => {
            CanonicalValue::Json(serialize_list_op(&op, |path| path.as_str().to_owned()))
        }
        Value::IntListOp(op) => CanonicalValue::Json(serialize_list_op(&op, |v| *v)),
        Value::Int64ListOp(op) => CanonicalValue::Json(serialize_list_op(&op, |v| *v)),
        Value::UIntListOp(op) => CanonicalValue::Json(serialize_list_op(&op, |v| *v)),
        Value::UInt64ListOp(op) => CanonicalValue::Json(serialize_list_op(&op, |v| *v)),
        Value::ReferenceListOp(op) => CanonicalValue::Json(serialize_reference_list_op(&op)),
        Value::PayloadListOp(op) => CanonicalValue::Json(serialize_payload_list_op(&op)),
        Value::Payload(payload) => CanonicalValue::Json(serialize_payload(&payload)),
        Value::Relocates(relocates) => CanonicalValue::TextArray(
            relocates
                .into_iter()
                .map(|(src, dst)| format!("{}->{}", src.as_str(), dst.as_str()))
                .collect(),
        ),
        Value::VariantSelectionMap(map) => CanonicalValue::Json(serialize_variant_map_json(&map)),
        Value::Dictionary(dict) | Value::UnregisteredDictionary(dict) => {
            CanonicalValue::Json(serialize_dictionary_json(&dict))
        }
        Value::UnregisteredValue(literal) => {
            if let Some(decoded) = decode_unregistered_text(&literal) {
                CanonicalValue::Text(decoded)
            } else {
                CanonicalValue::Json(literal)
            }
        }
        Value::TimeCode(time_code) => CanonicalValue::Real(time_code.value()),
        Value::TimeCodeVec(values) => {
            CanonicalValue::NumberArray(values.into_iter().map(|t| t.value()).collect())
        }
        other => canonical_value(other),
    }
}

fn record_unsupported(
    layer_id: &str,
    spec_path: &str,
    field: &str,
    detail: String,
    fallback_json: String,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> CanonicalValue {
    diagnostics.push(ExtractionDiagnostic::UnsupportedFieldValue {
        layer_id: layer_id.to_owned(),
        spec_path: spec_path.to_owned(),
        field: field.to_owned(),
        detail,
    });
    CanonicalValue::Json(fallback_json)
}
