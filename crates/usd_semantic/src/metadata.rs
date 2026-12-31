//! Semantic fields and canonical custom-property extraction.

use anyhow::Result;
use openusd::sdf::Path;
use openusd::usd::Stage;
use openusd::vt::Value;
use usd_model::{CanonicalValue, SemanticInfo, SemanticProperty};

use crate::config::SemanticConfig;

pub fn extract_metadata(
    stage: &Stage,
    path: &Path,
    config: &SemanticConfig,
) -> Result<(SemanticInfo, Vec<SemanticProperty>)> {
    let prim = stage.prim(path.clone())?;
    let type_name = prim.type_name()?.map(|value| value.as_str().to_owned());
    let category = prim.kind()?.map(|value| value.as_str().to_owned());
    let display_name = match config.display_name_property.as_deref() {
        Some(property) => configured_text_property(stage, path, Some(property))?,
        None => authored_display_name(stage, path)?,
    };

    let mut properties = if config.include_custom_properties {
        extract_custom_properties(stage, path)?
    } else {
        Vec::new()
    };
    crate::nvidia::attach_measurements(&mut properties, &config.nvidia_revit);
    properties.sort_by(|left, right| left.name.cmp(&right.name));

    let family = configured_text_from_properties(&properties, config.family_property.as_deref());
    let type_id = configured_text_from_properties(&properties, config.type_id_property.as_deref());
    let bim = crate::nvidia::extract_bim_identity_with_config(&properties, &config.nvidia_revit);
    let bim_classification =
        crate::nvidia::extract_bim_classification_with_config(&properties, &config.nvidia_revit);

    Ok((
        SemanticInfo {
            category,
            family,
            type_name,
            type_id,
            display_name,
            bim,
            bim_classification,
        },
        properties,
    ))
}

fn authored_display_name(stage: &Stage, path: &Path) -> Result<Option<String>> {
    let prim = stage.prim(path.clone())?;
    if let Some(value) = prim
        .attribute("ui:displayName")
        .get::<Value>()?
        .and_then(|value| decode_non_empty_metadata_text(&value))
    {
        return Ok(Some(value));
    }
    if let Some(value) = read_prim_stack_field_text(&prim, "ui:displayName")? {
        return Ok(Some(value));
    }
    if let Some(value) = prim
        .metadata::<Value>("displayName")?
        .and_then(|value| decode_non_empty_metadata_text(&value))
    {
        return Ok(Some(value));
    }
    if let Some(value) = read_prim_stack_field_text(&prim, "displayName")? {
        return Ok(Some(value));
    }
    if let Some(value) = prim
        .metadata::<Value>("uiHints")?
        .and_then(|value| decode_ui_hints_display_name(&value))
    {
        return Ok(Some(value));
    }
    read_prim_stack_ui_hints_display_name(&prim)
}

fn read_prim_stack_field_text(prim: &openusd::usd::Prim, field: &str) -> Result<Option<String>> {
    for site in prim.prim_stack()? {
        let Some(spec) = site.layer.prim(site.path.clone())? else {
            continue;
        };
        let Some(value) = spec.field(field)? else {
            continue;
        };
        if let Some(text) = decode_non_empty_metadata_text(&value) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn read_prim_stack_ui_hints_display_name(prim: &openusd::usd::Prim) -> Result<Option<String>> {
    for site in prim.prim_stack()? {
        let Some(spec) = site.layer.prim(site.path.clone())? else {
            continue;
        };
        let Some(value) = spec.field("uiHints")? else {
            continue;
        };
        if let Some(text) = decode_ui_hints_display_name(&value) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn decode_ui_hints_display_name(value: &Value) -> Option<String> {
    match value {
        Value::Dictionary(entries) => entries
            .get("displayName")
            .and_then(decode_non_empty_metadata_text),
        _ => None,
    }
}

fn decode_non_empty_metadata_text(value: &Value) -> Option<String> {
    let decoded = match value {
        Value::String(text) => Some(text.clone()),
        Value::Token(token) => Some(token.as_str().to_owned()),
        Value::UnregisteredValue(literal) => decode_unregistered_string_literal(literal),
        _ => None,
    }?;
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_unregistered_string_literal(literal: &str) -> Option<String> {
    let trimmed = literal.trim();
    for quote in ["\"\"\"", "'''", "\"", "'"] {
        if trimmed.len() >= quote.len() * 2
            && trimmed.starts_with(quote)
            && trimmed.ends_with(quote)
        {
            let body = &trimmed[quote.len()..trimmed.len() - quote.len()];
            return Some(unescape_usda_string(body));
        }
    }
    if trimmed == "None"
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
    Some(literal.to_owned())
}

fn unescape_usda_string(body: &str) -> String {
    if !body.contains('\\') {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(escaped) = chars.next() else {
            break;
        };
        match escaped {
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{b}'),
            'x' => {
                let mut code = 0u32;
                let mut digits = 0;
                while digits < 2 {
                    let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else {
                        break;
                    };
                    chars.next();
                    code = code * 16 + digit;
                    digits += 1;
                }
                if digits > 0
                    && let Some(decoded) = char::from_u32(code)
                {
                    out.push(decoded);
                }
            }
            '0'..='7' => {
                let mut code = escaped.to_digit(8).unwrap_or_default();
                for _ in 1..3 {
                    let Some(digit) = chars.peek().and_then(|c| c.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    code = code * 8 + digit;
                }
                if let Some(decoded) = char::from_u32(code) {
                    out.push(decoded);
                }
            }
            other => out.push(other),
        }
    }
    out
}

const INTERNAL_ORIGINAL_PLACEMENT_ATTR: &str = "usdhub:originalPlacement";

fn extract_custom_properties(stage: &Stage, path: &Path) -> Result<Vec<SemanticProperty>> {
    let prim = stage.prim(path.clone())?;
    let mut properties = Vec::new();
    for attribute in prim.attributes()? {
        if !attribute.is_custom()? {
            continue;
        }
        let Some(value) = attribute.get::<Value>()? else {
            continue;
        };
        let name = attribute
            .path()
            .as_str()
            .split_once('.')
            .map(|(_, property)| property.to_owned())
            .unwrap_or_else(|| attribute.path().as_str().to_owned());
        if name == INTERNAL_ORIGINAL_PLACEMENT_ATTR {
            continue;
        }
        let display_name = attribute
            .metadata::<String>("displayName")
            .ok()
            .flatten()
            .or_else(|| {
                attribute
                    .metadata::<Value>("displayName")
                    .ok()
                    .flatten()
                    .and_then(text_value)
            })
            .and_then(|name| {
                let trimmed = name.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
        properties.push(SemanticProperty {
            name,
            value: canonical_value(value),
            measurement: None,
            display_name,
        });
    }
    Ok(properties)
}

fn configured_text_property(
    stage: &Stage,
    path: &Path,
    property: Option<&str>,
) -> Result<Option<String>> {
    let Some(property) = property else {
        return Ok(None);
    };
    let value = stage
        .prim(path.clone())?
        .attribute(property)
        .get::<Value>()?;
    Ok(value.and_then(text_value))
}

fn configured_text_from_properties(
    properties: &[SemanticProperty],
    property: Option<&str>,
) -> Option<String> {
    let property = property?;
    properties
        .iter()
        .find(|candidate| candidate.name == property)
        .and_then(|candidate| match &candidate.value {
            CanonicalValue::Text(value) => Some(value.clone()),
            _ => None,
        })
}

fn text_value(value: Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value),
        Value::Token(value) => Some(value.as_str().to_owned()),
        Value::AssetPath(value) => Some(value.as_str().to_owned()),
        _ => None,
    }
}

/// Convert an OpenUSD value into the transport-neutral semantic value used by
/// snapshots, diffing, and authoritative compare-and-set checks.
pub fn canonical_value(value: Value) -> CanonicalValue {
    match value {
        Value::None | Value::ValueBlock => CanonicalValue::Null,
        Value::Bool(value) => CanonicalValue::Bool(value),
        Value::Uchar(value) => CanonicalValue::Integer(i64::from(value)),
        Value::Int(value) => CanonicalValue::Integer(i64::from(value)),
        Value::Uint(value) => CanonicalValue::Integer(i64::from(value)),
        Value::Int64(value) => CanonicalValue::Integer(value),
        Value::Uint64(value) => match i64::try_from(value) {
            Ok(value) => CanonicalValue::Integer(value),
            Err(_) => CanonicalValue::Json(value.to_string()),
        },
        Value::Half(value) => CanonicalValue::Real(f64::from(f32::from(value))),
        Value::Float(value) => CanonicalValue::Real(f64::from(value)),
        Value::Double(value) => CanonicalValue::Real(value),
        Value::String(value) => CanonicalValue::Text(value),
        Value::Token(value) => CanonicalValue::Text(value.as_str().to_owned()),
        Value::AssetPath(value) => CanonicalValue::Text(value.as_str().to_owned()),
        Value::StringVec(values) => CanonicalValue::TextArray(values),
        Value::TokenVec(values) => CanonicalValue::TextArray(
            values
                .into_iter()
                .map(|value| value.as_str().to_owned())
                .collect(),
        ),
        Value::AssetPathVec(values) => CanonicalValue::TextArray(
            values
                .into_iter()
                .map(|value| value.as_str().to_owned())
                .collect(),
        ),
        Value::PathVec(values) => CanonicalValue::TextArray(
            values
                .into_iter()
                .map(|value| value.as_str().to_owned())
                .collect(),
        ),
        Value::BoolVec(values) => CanonicalValue::Json(format!("{values:?}")),
        Value::UcharVec(values) => number_array(values.into_iter().map(f64::from)),
        Value::IntVec(values) => number_array(values.into_iter().map(f64::from)),
        Value::UintVec(values) => number_array(values.into_iter().map(f64::from)),
        Value::Int64Vec(values) => number_array(values.into_iter().map(|value| value as f64)),
        Value::Uint64Vec(values) => number_array(values.into_iter().map(|value| value as f64)),
        Value::HalfVec(values) => {
            number_array(values.into_iter().map(|value| f64::from(f32::from(value))))
        }
        Value::FloatVec(values) => number_array(values.into_iter().map(f64::from)),
        Value::DoubleVec(values) => CanonicalValue::NumberArray(values),
        Value::Vec2h(value) => number_array(
            [value.x, value.y]
                .into_iter()
                .map(|value| f64::from(f32::from(value))),
        ),
        Value::Vec2f(value) => number_array([value.x, value.y].into_iter().map(f64::from)),
        Value::Vec2d(value) => number_array([value.x, value.y]),
        Value::Vec2i(value) => number_array([value.x, value.y].into_iter().map(f64::from)),
        Value::Vec3h(value) => number_array(
            [value.x, value.y, value.z]
                .into_iter()
                .map(|value| f64::from(f32::from(value))),
        ),
        Value::Vec3f(value) => number_array([value.x, value.y, value.z].into_iter().map(f64::from)),
        Value::Vec3d(value) => number_array([value.x, value.y, value.z]),
        Value::Vec3i(value) => number_array([value.x, value.y, value.z].into_iter().map(f64::from)),
        Value::Vec4h(value) => number_array(
            [value.x, value.y, value.z, value.w]
                .into_iter()
                .map(|value| f64::from(f32::from(value))),
        ),
        Value::Vec4f(value) => number_array(
            [value.x, value.y, value.z, value.w]
                .into_iter()
                .map(f64::from),
        ),
        Value::Vec4d(value) => number_array([value.x, value.y, value.z, value.w]),
        Value::Vec4i(value) => number_array(
            [value.x, value.y, value.z, value.w]
                .into_iter()
                .map(f64::from),
        ),
        Value::Quath(value) => number_array(
            [value.w, value.x, value.y, value.z]
                .into_iter()
                .map(|value| f64::from(f32::from(value))),
        ),
        Value::Quatf(value) => number_array(
            [value.w, value.x, value.y, value.z]
                .into_iter()
                .map(f64::from),
        ),
        Value::Quatd(value) => number_array([value.w, value.x, value.y, value.z]),
        Value::Matrix4d(value) => CanonicalValue::NumberArray(value.0.to_vec()),
        Value::Dictionary(value) => CanonicalValue::Json(stable_dictionary(&value)),
        other => CanonicalValue::Json(format!("{other:?}")),
    }
}

fn number_array(values: impl IntoIterator<Item = f64>) -> CanonicalValue {
    CanonicalValue::NumberArray(values.into_iter().collect())
}

fn stable_dictionary(values: &std::collections::HashMap<String, Value>) -> String {
    let mut entries: Vec<_> = values.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    let mut output = String::from("{");
    for (index, (name, value)) in entries.into_iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(name);
        output.push('=');
        output.push_str(&stable_value(value));
    }
    output.push('}');
    output
}

fn stable_value(value: &Value) -> String {
    match value {
        Value::Dictionary(values) => stable_dictionary(values),
        _ => format!("{value:?}"),
    }
}
