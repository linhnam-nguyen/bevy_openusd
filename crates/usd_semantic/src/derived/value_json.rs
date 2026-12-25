//! Exhaustive, deterministic JSON encoding for nested USD values and `ListOp`s
//! without `HashMap` iteration-order leakage.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

use openusd::sdf::{LayerOffset, ListOp, Payload, Reference, Specifier};
use openusd::vt::Value;
use serde::Serialize;

#[derive(Serialize)]
struct CanonicalListOpJson<T: Serialize> {
    explicit: bool,
    explicit_items: Vec<T>,
    prepended_items: Vec<T>,
    appended_items: Vec<T>,
    added_items: Vec<T>,
    deleted_items: Vec<T>,
    ordered_items: Vec<T>,
}

#[derive(Serialize)]
struct CanonicalLayerOffsetJson {
    offset: serde_json::Value,
    scale: serde_json::Value,
}

#[derive(Serialize)]
struct CanonicalReferenceJson {
    asset_path: String,
    prim_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    layer_offset: Option<CanonicalLayerOffsetJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_data: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct CanonicalPayloadJson {
    asset_path: String,
    prim_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    layer_offset: Option<CanonicalLayerOffsetJson>,
}

pub(super) fn specifier_str(specifier: Specifier) -> &'static str {
    match specifier {
        Specifier::Def => "def",
        Specifier::Over => "over",
        Specifier::Class => "class",
    }
}

pub(super) fn serialize_list_op<T, U>(op: &ListOp<T>, map_item: impl Fn(&T) -> U) -> String
where
    T: Clone + PartialEq + Hash,
    U: Serialize,
{
    serialize_json(&build_list_op_json(op, map_item))
}

pub(super) fn serialize_reference_list_op(op: &ListOp<Reference>) -> String {
    serialize_list_op(op, encode_reference)
}

pub(super) fn serialize_payload_list_op(op: &ListOp<Payload>) -> String {
    serialize_list_op(op, encode_payload)
}

pub(super) fn serialize_payload(payload: &Payload) -> String {
    serialize_json(&encode_payload(payload))
}

pub(super) fn serialize_layer_offsets(offsets: &[LayerOffset]) -> String {
    let encoded: Vec<CanonicalLayerOffsetJson> =
        offsets.iter().copied().map(encode_layer_offset).collect();
    serialize_json(&encoded)
}

pub(super) fn serialize_value_json(value: &Value) -> String {
    serialize_json_value(&encode_value_json(value))
}

pub(super) fn serialize_value_vec_json(values: &[Value]) -> String {
    serialize_json_value(&serde_json::Value::Array(
        values.iter().map(encode_value_json).collect(),
    ))
}

pub(super) fn serialize_dictionary_json(dict: &HashMap<String, Value>) -> String {
    serialize_json_value(&encode_dictionary_json(dict))
}

pub(super) fn serialize_variant_map_json(variants: &HashMap<String, String>) -> String {
    serialize_json_value(&encode_variant_map_json(variants))
}

pub(super) fn serialize_time_samples_json(samples: &[(f64, Value)]) -> String {
    serialize_json_value(&encode_time_samples_json(samples))
}

pub(super) fn serialize_json_value(value: &serde_json::Value) -> String {
    serde_json::to_string(value).expect("canonical JSON value serialization is infallible")
}

fn serialize_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("canonical JSON serialization is infallible")
}

fn encode_f64_json(value: f64) -> serde_json::Value {
    if value.is_nan() {
        serde_json::Value::String("$nan".to_owned())
    } else if value.is_infinite() {
        if value.is_sign_negative() {
            serde_json::Value::String("$-inf".to_owned())
        } else {
            serde_json::Value::String("$inf".to_owned())
        }
    } else {
        let normalized = if value == 0.0 { 0.0 } else { value };
        serde_json::json!(normalized)
    }
}

fn encode_layer_offset(offset: LayerOffset) -> CanonicalLayerOffsetJson {
    CanonicalLayerOffsetJson {
        offset: encode_f64_json(offset.offset),
        scale: encode_f64_json(offset.scale),
    }
}

fn encode_optional_layer_offset(offset: LayerOffset) -> Option<CanonicalLayerOffsetJson> {
    if offset.offset == 0.0 && offset.scale == 1.0 {
        None
    } else {
        Some(encode_layer_offset(offset))
    }
}

fn encode_reference(reference: &Reference) -> CanonicalReferenceJson {
    CanonicalReferenceJson {
        asset_path: reference.asset_path.clone(),
        prim_path: reference.prim_path.as_str().to_owned(),
        layer_offset: encode_optional_layer_offset(reference.layer_offset),
        custom_data: (!reference.custom_data.is_empty())
            .then(|| encode_dictionary_json(&reference.custom_data)),
    }
}

fn encode_payload(payload: &Payload) -> CanonicalPayloadJson {
    CanonicalPayloadJson {
        asset_path: payload.asset_path.clone(),
        prim_path: payload.prim_path.as_str().to_owned(),
        layer_offset: encode_optional_layer_offset(payload.layer_offset),
    }
}

fn build_list_op_json<T, U>(op: &ListOp<T>, map_item: impl Fn(&T) -> U) -> CanonicalListOpJson<U>
where
    T: Clone + PartialEq + Hash,
    U: Serialize,
{
    CanonicalListOpJson {
        explicit: op.is_explicit(),
        explicit_items: op.explicit_items().iter().map(&map_item).collect(),
        prepended_items: op.prepended_items().iter().map(&map_item).collect(),
        appended_items: op.appended_items().iter().map(&map_item).collect(),
        added_items: op.added_items().iter().map(&map_item).collect(),
        deleted_items: op.deleted_items().iter().map(&map_item).collect(),
        ordered_items: op.ordered_items().iter().map(&map_item).collect(),
    }
}

fn encode_list_op_json_value<T, U>(op: &ListOp<T>, map_item: impl Fn(&T) -> U) -> serde_json::Value
where
    T: Clone + PartialEq + Hash,
    U: Serialize,
{
    serde_json::to_value(build_list_op_json(op, map_item))
        .expect("canonical list-op JSON serialization is infallible")
}

fn encode_dictionary_json(dict: &HashMap<String, Value>) -> serde_json::Value {
    let sorted: BTreeMap<&String, serde_json::Value> = dict
        .iter()
        .map(|(key, val)| (key, encode_value_json(val)))
        .collect();
    let mut map = serde_json::Map::with_capacity(sorted.len());
    for (key, val) in sorted {
        map.insert(key.clone(), val);
    }
    serde_json::Value::Object(map)
}

fn encode_variant_map_json(variants: &HashMap<String, String>) -> serde_json::Value {
    let sorted: BTreeMap<&String, &String> = variants.iter().collect();
    let mut map = serde_json::Map::with_capacity(sorted.len());
    for (key, val) in sorted {
        map.insert(key.clone(), serde_json::Value::String(val.clone()));
    }
    serde_json::Value::Object(map)
}

fn encode_time_samples_json(samples: &[(f64, Value)]) -> serde_json::Value {
    let mut indices: Vec<usize> = (0..samples.len()).collect();
    indices.sort_by(|&left, &right| {
        let a = if samples[left].0 == 0.0 {
            0.0
        } else {
            samples[left].0
        };
        let b = if samples[right].0 == 0.0 {
            0.0
        } else {
            samples[right].0
        };
        a.total_cmp(&b)
    });
    serde_json::Value::Array(
        indices
            .into_iter()
            .map(|idx| {
                serde_json::Value::Array(vec![
                    encode_f64_json(samples[idx].0),
                    encode_value_json(&samples[idx].1),
                ])
            })
            .collect(),
    )
}

fn encode_f64_slice_json(values: impl IntoIterator<Item = f64>) -> serde_json::Value {
    serde_json::Value::Array(values.into_iter().map(encode_f64_json).collect())
}

fn encode_value_json(value: &Value) -> serde_json::Value {
    match value {
        Value::None | Value::ValueBlock => serde_json::Value::Null,
        Value::Opaque => serde_json::json!({ "$usd": "opaque" }),
        Value::Value => serde_json::json!({ "$usd": "untyped_value" }),
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::BoolVec(items) => {
            serde_json::Value::Array(items.iter().copied().map(serde_json::Value::Bool).collect())
        }
        Value::Uchar(v) => serde_json::json!(v),
        Value::UcharVec(items) => serde_json::json!(items),
        Value::Int(v) => serde_json::json!(v),
        Value::IntVec(items) => serde_json::json!(items),
        Value::Uint(v) => serde_json::json!(v),
        Value::UintVec(items) => serde_json::json!(items),
        Value::Int64(v) => serde_json::json!(v),
        Value::Int64Vec(items) => serde_json::json!(items),
        Value::Uint64(v) => serde_json::json!(v),
        Value::Uint64Vec(items) => serde_json::json!(items),
        Value::Half(v) => encode_f64_json(f64::from(f32::from(*v))),
        Value::HalfVec(items) => {
            encode_f64_slice_json(items.iter().map(|v| f64::from(f32::from(*v))))
        }
        Value::Float(v) => encode_f64_json(f64::from(*v)),
        Value::FloatVec(items) => encode_f64_slice_json(items.iter().map(|v| f64::from(*v))),
        Value::Double(v) => encode_f64_json(*v),
        Value::DoubleVec(items) => encode_f64_slice_json(items.iter().copied()),
        Value::String(text) => serde_json::Value::String(text.clone()),
        Value::StringVec(items) => serde_json::json!(items),
        Value::Token(token) => serde_json::Value::String(token.as_str().to_owned()),
        Value::TokenVec(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|t| serde_json::Value::String(t.as_str().to_owned()))
                .collect(),
        ),
        Value::AssetPath(path) => serde_json::Value::String(path.as_str().to_owned()),
        Value::AssetPathVec(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|p| serde_json::Value::String(p.as_str().to_owned()))
                .collect(),
        ),
        Value::Path(path) => serde_json::Value::String(path.as_str().to_owned()),
        Value::PathVec(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|p| serde_json::Value::String(p.as_str().to_owned()))
                .collect(),
        ),
        Value::Quath(v) => encode_f64_slice_json([
            f64::from(f32::from(v.w)),
            f64::from(f32::from(v.x)),
            f64::from(f32::from(v.y)),
            f64::from(f32::from(v.z)),
        ]),
        Value::Quatf(v) => encode_f64_slice_json([
            f64::from(v.w),
            f64::from(v.x),
            f64::from(v.y),
            f64::from(v.z),
        ]),
        Value::Quatd(v) => encode_f64_slice_json([v.w, v.x, v.y, v.z]),
        Value::QuathVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| {
            [
                f64::from(f32::from(v.w)),
                f64::from(f32::from(v.x)),
                f64::from(f32::from(v.y)),
                f64::from(f32::from(v.z)),
            ]
        })),
        Value::QuatfVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| {
            [
                f64::from(v.w),
                f64::from(v.x),
                f64::from(v.y),
                f64::from(v.z),
            ]
        })),
        Value::QuatdVec(items) => {
            encode_f64_slice_json(items.iter().flat_map(|v| [v.w, v.x, v.y, v.z]))
        }
        Value::Vec2h(v) => {
            encode_f64_slice_json([f64::from(f32::from(v.x)), f64::from(f32::from(v.y))])
        }
        Value::Vec2f(v) => encode_f64_slice_json([f64::from(v.x), f64::from(v.y)]),
        Value::Vec2d(v) => encode_f64_slice_json([v.x, v.y]),
        Value::Vec2i(v) => serde_json::json!([v.x, v.y]),
        Value::Vec2hVec(items) => encode_f64_slice_json(
            items
                .iter()
                .flat_map(|v| [f64::from(f32::from(v.x)), f64::from(f32::from(v.y))]),
        ),
        Value::Vec2fVec(items) => {
            encode_f64_slice_json(items.iter().flat_map(|v| [f64::from(v.x), f64::from(v.y)]))
        }
        Value::Vec2dVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| [v.x, v.y])),
        Value::Vec2iVec(items) => serde_json::Value::Array(
            items
                .iter()
                .flat_map(|v| [serde_json::json!(v.x), serde_json::json!(v.y)])
                .collect(),
        ),
        Value::Vec3h(v) => encode_f64_slice_json([
            f64::from(f32::from(v.x)),
            f64::from(f32::from(v.y)),
            f64::from(f32::from(v.z)),
        ]),
        Value::Vec3f(v) => encode_f64_slice_json([f64::from(v.x), f64::from(v.y), f64::from(v.z)]),
        Value::Vec3d(v) => encode_f64_slice_json([v.x, v.y, v.z]),
        Value::Vec3i(v) => serde_json::json!([v.x, v.y, v.z]),
        Value::Vec3hVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| {
            [
                f64::from(f32::from(v.x)),
                f64::from(f32::from(v.y)),
                f64::from(f32::from(v.z)),
            ]
        })),
        Value::Vec3fVec(items) => encode_f64_slice_json(
            items
                .iter()
                .flat_map(|v| [f64::from(v.x), f64::from(v.y), f64::from(v.z)]),
        ),
        Value::Vec3dVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| [v.x, v.y, v.z])),
        Value::Vec3iVec(items) => serde_json::Value::Array(
            items
                .iter()
                .flat_map(|v| {
                    [
                        serde_json::json!(v.x),
                        serde_json::json!(v.y),
                        serde_json::json!(v.z),
                    ]
                })
                .collect(),
        ),
        Value::Vec4h(v) => encode_f64_slice_json([
            f64::from(f32::from(v.x)),
            f64::from(f32::from(v.y)),
            f64::from(f32::from(v.z)),
            f64::from(f32::from(v.w)),
        ]),
        Value::Vec4f(v) => encode_f64_slice_json([
            f64::from(v.x),
            f64::from(v.y),
            f64::from(v.z),
            f64::from(v.w),
        ]),
        Value::Vec4d(v) => encode_f64_slice_json([v.x, v.y, v.z, v.w]),
        Value::Vec4i(v) => serde_json::json!([v.x, v.y, v.z, v.w]),
        Value::Vec4hVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| {
            [
                f64::from(f32::from(v.x)),
                f64::from(f32::from(v.y)),
                f64::from(f32::from(v.z)),
                f64::from(f32::from(v.w)),
            ]
        })),
        Value::Vec4fVec(items) => encode_f64_slice_json(items.iter().flat_map(|v| {
            [
                f64::from(v.x),
                f64::from(v.y),
                f64::from(v.z),
                f64::from(v.w),
            ]
        })),
        Value::Vec4dVec(items) => {
            encode_f64_slice_json(items.iter().flat_map(|v| [v.x, v.y, v.z, v.w]))
        }
        Value::Vec4iVec(items) => serde_json::Value::Array(
            items
                .iter()
                .flat_map(|v| {
                    [
                        serde_json::json!(v.x),
                        serde_json::json!(v.y),
                        serde_json::json!(v.z),
                        serde_json::json!(v.w),
                    ]
                })
                .collect(),
        ),
        Value::Matrix2d(m) => encode_f64_slice_json(m.0),
        Value::Matrix3d(m) => encode_f64_slice_json(m.0),
        Value::Matrix4d(m) => encode_f64_slice_json(m.0),
        Value::Matrix2dVec(items) => encode_f64_slice_json(items.iter().flat_map(|m| m.0)),
        Value::Matrix3dVec(items) => encode_f64_slice_json(items.iter().flat_map(|m| m.0)),
        Value::Matrix4dVec(items) => encode_f64_slice_json(items.iter().flat_map(|m| m.0)),
        Value::Specifier(specifier) => {
            serde_json::Value::String(specifier_str(*specifier).to_owned())
        }
        Value::Permission(permission) => serde_json::Value::String(format!("{permission:?}")),
        Value::Variability(variability) => serde_json::Value::String(format!("{variability:?}")),
        Value::Dictionary(dict) | Value::UnregisteredDictionary(dict) => {
            encode_dictionary_json(dict)
        }
        Value::TokenListOp(op) => encode_list_op_json_value(op, |t| t.as_str().to_owned()),
        Value::StringListOp(op) => encode_list_op_json_value(op, Clone::clone),
        Value::PathListOp(op) => encode_list_op_json_value(op, |p| p.as_str().to_owned()),
        Value::ReferenceListOp(op) => encode_list_op_json_value(op, encode_reference),
        Value::IntListOp(op) => encode_list_op_json_value(op, |v| *v),
        Value::Int64ListOp(op) => encode_list_op_json_value(op, |v| *v),
        Value::UIntListOp(op) => encode_list_op_json_value(op, |v| *v),
        Value::UInt64ListOp(op) => encode_list_op_json_value(op, |v| *v),
        Value::PayloadListOp(op) => encode_list_op_json_value(op, encode_payload),
        Value::Payload(payload) => serde_json::to_value(encode_payload(payload))
            .expect("canonical payload JSON serialization is infallible"),
        Value::Relocates(relocates) => serde_json::Value::Array(
            relocates
                .iter()
                .map(|(src, dst)| serde_json::json!([src.as_str(), dst.as_str()]))
                .collect(),
        ),
        Value::VariantSelectionMap(map) => encode_variant_map_json(map),
        Value::TimeSamples(samples) => encode_time_samples_json(samples),
        Value::LayerOffsetVec(offsets) => {
            let encoded: Vec<CanonicalLayerOffsetJson> =
                offsets.iter().copied().map(encode_layer_offset).collect();
            serde_json::to_value(encoded).expect("layer offset JSON serialization is infallible")
        }
        Value::ValueVec(items) => {
            serde_json::Value::Array(items.iter().map(encode_value_json).collect())
        }
        Value::UnregisteredValue(literal) => serde_json::Value::String(literal.clone()),
        Value::UnregisteredValueListOp(op) => encode_list_op_json_value(op, Clone::clone),
        Value::TimeCode(time_code) => encode_f64_json(time_code.value()),
        Value::TimeCodeVec(items) => encode_f64_slice_json(items.iter().map(|t| t.value())),
        Value::PathExpression(expr) => serde_json::Value::String(format!("{expr:?}")),
        Value::PathExpressionVec(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|expr| serde_json::Value::String(format!("{expr:?}")))
                .collect(),
        ),
    }
}
