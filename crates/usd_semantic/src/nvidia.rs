//! Explicit mapping for observed NVIDIA Revit Connector USD properties.

use usd_model::{
    BimClassificationInfo, BimIdentity, BimPropertyDescriptor, BimPropertyScope, CanonicalValue,
    MeasurementMetadata, QuantitySpecId, SemanticProperty, UnitId,
};

use crate::units::UnitRegistry;

/// A source-observed relationship between a BIM value property and its unit
/// property. There is intentionally no default mapping: connector schemas are
/// version- and export-setting-sensitive and must be configured from evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaRevitMeasurementMapping {
    pub property_name: String,
    pub quantity: QuantitySpecId,
    pub source_unit_property_name: String,
}

impl NvidiaRevitMeasurementMapping {
    pub fn new(
        property_name: impl Into<String>,
        quantity: impl Into<String>,
        source_unit_property_name: impl Into<String>,
    ) -> Self {
        Self {
            property_name: property_name.into(),
            quantity: QuantitySpecId::new(quantity),
            source_unit_property_name: source_unit_property_name.into(),
        }
    }
}

/// Matches one observed exporter property by raw attribute name or authored
/// OpenUSD `displayName` metadata.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NvidiaRevitPropertyMatcher {
    pub raw_names: Vec<String>,
    pub display_names: Vec<String>,
}

impl NvidiaRevitPropertyMatcher {
    pub fn new(
        raw_names: impl IntoIterator<Item = impl Into<String>>,
        display_names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            raw_names: raw_names.into_iter().map(Into::into).collect(),
            display_names: display_names.into_iter().map(Into::into).collect(),
        }
    }

    fn find<'a>(&self, properties: &'a [SemanticProperty]) -> Option<(&'a str, String)> {
        properties.iter().find_map(|property| {
            let matches_name = self
                .raw_names
                .iter()
                .any(|candidate| property.name == *candidate)
                || property.display_name.as_deref().is_some_and(|display| {
                    let trimmed = display.trim();
                    self.display_names
                        .iter()
                        .any(|candidate| trimmed == candidate)
                });
            if !matches_name {
                return None;
            }
            let value = text_value(property)?.trim();
            (!value.is_empty()).then(|| (property.name.as_str(), value.to_owned()))
        })
    }

    fn write_hash(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&(self.raw_names.len() as u64).to_le_bytes());
        for name in &self.raw_names {
            write_string(bytes, name);
        }
        bytes.extend_from_slice(&(self.display_names.len() as u64).to_le_bytes());
        for name in &self.display_names {
            write_string(bytes, name);
        }
    }
}

/// Secondary exporter adapter evaluated only when primary NVIDIA Revit
/// Connector properties are absent on a prim.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NvidiaRevitFallbackAdapter {
    pub element_id: Option<NvidiaRevitPropertyMatcher>,
    pub identity_family_name: Option<NvidiaRevitPropertyMatcher>,
    pub category: Option<NvidiaRevitPropertyMatcher>,
    pub family_name: Option<NvidiaRevitPropertyMatcher>,
    pub type_name: Option<NvidiaRevitPropertyMatcher>,
}

impl NvidiaRevitFallbackAdapter {
    /// Observed HOOPS CAD Revit (`hoops_cad_converter`) property contract.
    pub fn hoops_cad_revit() -> Self {
        Self {
            element_id: Some(NvidiaRevitPropertyMatcher::new(
                ["omni:hoops:metadata:UNIQUE_ID"],
                ["omni:hoops:metadata:UNIQUE_ID"],
            )),
            identity_family_name: Some(NvidiaRevitPropertyMatcher::new(
                ["omni:hoops:metadata:Other:tn__FamilyName_mA"],
                ["omni:hoops:metadata:Other:Family Name"],
            )),
            category: Some(NvidiaRevitPropertyMatcher::new(
                ["omni:hoops:metadata:Other:Category"],
                ["omni:hoops:metadata:Other:Category"],
            )),
            family_name: Some(NvidiaRevitPropertyMatcher::new(
                ["omni:hoops:metadata:Other:tn__FamilyName_mA"],
                ["omni:hoops:metadata:Other:Family Name"],
            )),
            type_name: Some(NvidiaRevitPropertyMatcher::new(
                ["omni:hoops:metadata:tn__IdentityData_qC:tn__TypeName_i8"],
                ["omni:hoops:metadata:Identity Data:Type Name"],
            )),
        }
    }

    fn write_hash(&self, bytes: &mut Vec<u8>) {
        for matcher in [
            self.element_id.as_ref(),
            self.identity_family_name.as_ref(),
            self.category.as_ref(),
            self.family_name.as_ref(),
            self.type_name.as_ref(),
        ] {
            if let Some(matcher) = matcher {
                bytes.push(1);
                matcher.write_hash(bytes);
            } else {
                bytes.push(0);
            }
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NvidiaRevitConfig {
    pub identity: NvidiaRevitIdentityConfig,
    pub classification: NvidiaRevitClassificationConfig,
    pub measurement_mappings: Vec<NvidiaRevitMeasurementMapping>,
    pub fallback_adapters: Vec<NvidiaRevitFallbackAdapter>,
}

/// Explicit source-property mapping for the source-neutral BIM identity.
/// There are no defaults because connector schemas vary by export settings.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NvidiaRevitIdentityConfig {
    pub element_id_property: Option<String>,
    pub family_name_property: Option<String>,
}

/// Explicit source-property mapping for normalized Revit classification.
/// Empty fields remain unavailable; no value is inferred from generic USD
/// kind, prim type, category, or family fields.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NvidiaRevitClassificationConfig {
    pub category_property: Option<String>,
    pub family_name_property: Option<String>,
    pub type_name_property: Option<String>,
}

impl NvidiaRevitConfig {
    pub(crate) fn write_hash(&self, bytes: &mut Vec<u8>) {
        write_optional_string(bytes, self.identity.element_id_property.as_deref());
        write_optional_string(bytes, self.identity.family_name_property.as_deref());
        write_optional_string(bytes, self.classification.category_property.as_deref());
        write_optional_string(bytes, self.classification.family_name_property.as_deref());
        write_optional_string(bytes, self.classification.type_name_property.as_deref());
        bytes.extend_from_slice(&(self.measurement_mappings.len() as u64).to_le_bytes());
        for mapping in &self.measurement_mappings {
            write_string(bytes, &mapping.property_name);
            write_string(bytes, mapping.quantity.as_str());
            write_string(bytes, &mapping.source_unit_property_name);
        }
        bytes.extend_from_slice(&(self.fallback_adapters.len() as u64).to_le_bytes());
        for adapter in &self.fallback_adapters {
            adapter.write_hash(bytes);
        }
    }
}

pub(crate) fn extract_bim_identity_with_config(
    properties: &[SemanticProperty],
    config: &NvidiaRevitConfig,
) -> BimIdentity {
    let primary = extract_bim_identity(properties, &config.identity);
    if primary.element_id.is_some() || primary.family_name.is_some() {
        return primary;
    }
    for adapter in &config.fallback_adapters {
        let element_id = adapter
            .element_id
            .as_ref()
            .and_then(|matcher| matcher.find(properties))
            .map(|(_, value)| value);
        let family_name = adapter
            .identity_family_name
            .as_ref()
            .and_then(|matcher| matcher.find(properties))
            .map(|(_, value)| value);
        if element_id.is_some() || family_name.is_some() {
            return BimIdentity {
                element_id,
                family_name,
            };
        }
    }
    primary
}

pub(crate) fn extract_bim_classification_with_config(
    properties: &[SemanticProperty],
    config: &NvidiaRevitConfig,
) -> BimClassificationInfo {
    let primary = extract_bim_classification(properties, &config.classification);
    if primary.category.is_some() || primary.family_name.is_some() || primary.type_name.is_some() {
        return primary;
    }
    for adapter in &config.fallback_adapters {
        let category = adapter
            .category
            .as_ref()
            .and_then(|matcher| matcher.find(properties));
        let family_name = adapter
            .family_name
            .as_ref()
            .and_then(|matcher| matcher.find(properties));
        let type_name = adapter
            .type_name
            .as_ref()
            .and_then(|matcher| matcher.find(properties));
        if category.is_some() || family_name.is_some() || type_name.is_some() {
            return BimClassificationInfo {
                category: category.as_ref().map(|(_, value)| value.clone()),
                family_name: family_name.as_ref().map(|(_, value)| value.clone()),
                type_name: type_name.as_ref().map(|(_, value)| value.clone()),
                category_property: category.map(|(key, _)| key.to_owned()),
                family_name_property: family_name.map(|(key, _)| key.to_owned()),
                type_name_property: type_name.map(|(key, _)| key.to_owned()),
            };
        }
    }
    primary
}

fn extract_bim_identity(
    properties: &[SemanticProperty],
    config: &NvidiaRevitIdentityConfig,
) -> BimIdentity {
    BimIdentity {
        element_id: configured_text(properties, config.element_id_property.as_deref()),
        family_name: configured_text(properties, config.family_name_property.as_deref()),
    }
}

fn extract_bim_classification(
    properties: &[SemanticProperty],
    config: &NvidiaRevitClassificationConfig,
) -> BimClassificationInfo {
    BimClassificationInfo {
        category: configured_text(properties, config.category_property.as_deref()),
        family_name: configured_text(properties, config.family_name_property.as_deref()),
        type_name: configured_text(properties, config.type_name_property.as_deref()),
        category_property: config.category_property.clone(),
        family_name_property: config.family_name_property.clone(),
        type_name_property: config.type_name_property.clone(),
    }
}

/// Projects an observed NVIDIA/Revit or HOOPS CAD raw property to
/// source-neutral UI metadata with an optional authored display name.
pub fn nvidia_revit_property_descriptor_with_display_name(
    name: &str,
    display_name: Option<&str>,
) -> BimPropertyDescriptor {
    let authored = display_name.map(str::trim).filter(|text| !text.is_empty());

    if let Some(suffix) = name.strip_prefix("BIM:Instance:") {
        let label = authored.unwrap_or(suffix);
        return BimPropertyDescriptor::new(name, label, BimPropertyScope::Instance)
            .with_group("Instance");
    }
    if let Some(suffix) = name.strip_prefix("BIM:Type:") {
        let label = authored.unwrap_or(suffix);
        return BimPropertyDescriptor::new(name, label, BimPropertyScope::Type).with_group("Type");
    }

    if let Some((group, label)) = parse_hoops_metadata_descriptor(name, authored) {
        return BimPropertyDescriptor::new(name, label, BimPropertyScope::Other).with_group(group);
    }

    if let Some(label) = parse_hoops_material_descriptor(name, authored) {
        return BimPropertyDescriptor::new(name, label, BimPropertyScope::Other)
            .with_group("Material");
    }

    BimPropertyDescriptor::new(name, authored.unwrap_or(name), BimPropertyScope::Other)
}

fn parse_hoops_metadata_descriptor(name: &str, authored: Option<&str>) -> Option<(String, String)> {
    const PREFIX: &str = "omni:hoops:metadata:";
    if let Some(source) = authored.and_then(|text| text.strip_prefix(PREFIX))
        && let Some(parsed) = split_hoops_metadata_suffix(source)
    {
        return Some(parsed);
    }
    let raw_suffix = name.strip_prefix(PREFIX)?;
    let (group, raw_label) = split_hoops_metadata_suffix(raw_suffix)?;
    let label = match authored {
        Some(text) if !text.starts_with(PREFIX) => text.to_owned(),
        _ => raw_label,
    };
    Some((group, label))
}

fn split_hoops_metadata_suffix(suffix: &str) -> Option<(String, String)> {
    let trimmed = suffix.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((group, leaf)) = trimmed.split_once(':') {
        let group = group.trim();
        let leaf = leaf.trim();
        if !group.is_empty() && !leaf.is_empty() {
            return Some((group.to_owned(), leaf.to_owned()));
        }
        return None;
    }
    Some(("Other".to_owned(), trimmed.to_owned()))
}

fn parse_hoops_material_descriptor(name: &str, authored: Option<&str>) -> Option<String> {
    const PREFIX: &str = "omni:hoops:material:";
    if let Some(leaf) = authored
        .and_then(|text| text.strip_prefix(PREFIX))
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(leaf.to_owned());
    }
    let raw_leaf = name.strip_prefix(PREFIX)?.trim();
    if let Some(text) = authored.filter(|text| !text.starts_with(PREFIX)) {
        return Some(text.to_owned());
    }
    (!raw_leaf.is_empty()).then(|| raw_leaf.to_owned())
}

/// Projects an observed NVIDIA/Revit raw property to source-neutral UI metadata.
pub fn nvidia_revit_property_descriptor(name: &str) -> BimPropertyDescriptor {
    nvidia_revit_property_descriptor_with_display_name(name, None)
}

pub(crate) fn attach_measurements(properties: &mut [SemanticProperty], config: &NvidiaRevitConfig) {
    let registry = UnitRegistry::global();
    for mapping in &config.measurement_mappings {
        let Some(property_index) = properties
            .iter()
            .position(|property| property.name == mapping.property_name)
        else {
            continue;
        };
        let Some(source_unit) = properties
            .iter()
            .find(|property| property.name == mapping.source_unit_property_name)
            .and_then(text_value)
            .map(UnitId::new)
        else {
            continue;
        };
        let Some(metadata) = registry.metadata_for(&mapping.quantity, &source_unit).ok() else {
            continue;
        };
        let Some(value) = normalize_value(
            &properties[property_index].value,
            registry,
            &source_unit,
            &metadata,
        ) else {
            continue;
        };
        properties[property_index].value = value;
        properties[property_index].measurement = Some(metadata);
    }
}

fn text_value(property: &SemanticProperty) -> Option<&str> {
    match &property.value {
        CanonicalValue::Text(value) => Some(value),
        _ => None,
    }
}

fn configured_text(properties: &[SemanticProperty], property: Option<&str>) -> Option<String> {
    let property = property?;
    properties
        .iter()
        .find(|candidate| candidate.name == property)
        .and_then(text_value)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn normalize_value(
    value: &CanonicalValue,
    registry: &UnitRegistry,
    source_unit: &UnitId,
    metadata: &MeasurementMetadata,
) -> Option<CanonicalValue> {
    match value {
        CanonicalValue::Integer(value) => registry
            .convert(*value as f64, source_unit, &metadata.canonical_unit)
            .ok()
            .map(CanonicalValue::Real),
        CanonicalValue::Real(value) => registry
            .convert(*value, source_unit, &metadata.canonical_unit)
            .ok()
            .map(CanonicalValue::Real),
        CanonicalValue::NumberArray(values) => values
            .iter()
            .map(|value| registry.convert(*value, source_unit, &metadata.canonical_unit))
            .collect::<Result<Vec<_>, _>>()
            .ok()
            .map(CanonicalValue::NumberArray),
        _ => None,
    }
}

fn write_string(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

fn write_optional_string(bytes: &mut Vec<u8>, value: Option<&str>) {
    if let Some(value) = value {
        bytes.push(1);
        write_string(bytes, value);
    } else {
        bytes.push(0);
    }
}

#[cfg(test)]
#[path = "../tests/unit/nvidia_tests.rs"]
mod tests;
