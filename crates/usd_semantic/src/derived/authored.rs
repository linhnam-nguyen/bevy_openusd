//! Pass 1: authored USD layer spec extraction, typed field normalization,
//! `customData.nemeton` identity validation, and measurement metadata attachment.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use openusd::sdf::{AbstractData, ChildrenKey, FieldKey, Path as SdfPath, SpecType, Specifier};
use openusd::vt::Value;
use usd_model::{
    DependencyEdge, EngineeringEntityKey, ExtractionDiagnostic, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, SemanticProperty, TechnicalSpecKey, TechnicalSpecKind,
    TechnicalSpecRecord, TimedValueSample, TypedAuthoredField,
};

use crate::config::SemanticConfig;
use crate::derived::authored_edges::emit_authored_edges;
use crate::derived::profile_reconcile::{
    read_authored_nemeton_for_prim, reconcile_layer_prims_with_profile,
};
use crate::derived::value::{
    convert_authored_value, decode_text_value, extract_container_targets,
    extract_ordered_path_targets,
};
use crate::derived::{DerivedExtractionInput, PLACEHOLDER_DIGEST, ParticipatingLayers};

#[derive(Clone, Debug)]
pub(super) struct AuthoredIdentityOrigin {
    pub(super) layer_id: String,
    pub(super) prim_path: String,
    pub(super) display_name: Option<String>,
    pub(super) type_id: Option<String>,
}

pub(super) struct AuthoredExtraction {
    pub(super) technical_specs: BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
    pub(super) authored_identities_by_origin: BTreeMap<(String, String), EngineeringEntityKey>,
    pub(super) verified_origins: BTreeMap<EngineeringEntityKey, AuthoredIdentityOrigin>,
    pub(super) colliding_keys: BTreeMap<EngineeringEntityKey, String>,
    pub(super) dependencies: Vec<DependencyEdge>,
    pub(super) diagnostics: Vec<ExtractionDiagnostic>,
    pub(super) migration_entries: Vec<ProfileMigrationEntry>,
}

#[derive(Default)]
pub(super) struct IdentityTracker {
    authored_by_origin: BTreeMap<(String, String), EngineeringEntityKey>,
    first_origins: BTreeMap<EngineeringEntityKey, AuthoredIdentityOrigin>,
    colliding_keys: BTreeMap<EngineeringEntityKey, String>,
}

pub(super) fn extract_authored_layers(
    layers: &ParticipatingLayers,
    input: &DerivedExtractionInput<'_>,
    config: &SemanticConfig,
) -> Result<AuthoredExtraction> {
    let mut technical_specs: BTreeMap<TechnicalSpecKey, TechnicalSpecRecord> = BTreeMap::new();
    let mut identity_tracker = IdentityTracker::default();
    let mut dependencies: Vec<DependencyEdge> = Vec::new();
    let mut diagnostics: Vec<ExtractionDiagnostic> = Vec::new();
    let mut candidate_layer_migrations: Vec<(bool, Vec<ProfileMigrationEntry>)> = Vec::new();

    let active_profile = input
        .profile
        .filter(|profile| profile.supports_engineering_identity());

    for layer in layers.iter() {
        let guard = layer
            .handle
            .try_borrow()
            .with_context(|| format!("borrowing authored layer '{}'", layer.logical_id))?;
        let data = guard.data();
        let mut spec_paths = data.spec_paths();
        spec_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));

        let mut layer_attr_specs_by_prim: BTreeMap<String, Vec<(TechnicalSpecKey, String)>> =
            BTreeMap::new();
        let mut layer_prim_paths: Vec<SdfPath> = Vec::new();

        for path in &spec_paths {
            let Some(raw_spec_type) = data.spec_type(path) else {
                continue;
            };
            let Some(spec_kind) = map_spec_type(raw_spec_type) else {
                continue;
            };

            let spec_path_str = path.as_str().to_owned();
            let spec_key = TechnicalSpecKey::try_new(
                layer.logical_id.clone(),
                spec_path_str.clone(),
                spec_kind,
            )
            .with_context(|| {
                format!(
                    "building technical spec key for {}:{}",
                    layer.logical_id, spec_path_str
                )
            })?;

            let prim_path = if spec_kind == TechnicalSpecKind::PseudoRoot {
                "/".to_owned()
            } else {
                path.prim_path().as_str().to_owned()
            };

            let specifier = read_specifier(data, path)?;
            let type_name = read_token_or_string_field(data, path, FieldKey::TypeName.as_str())?;
            let kind = read_token_or_string_field(data, path, FieldKey::Kind.as_str())?;
            let authored_prim_children = read_authored_prim_children(data, path, spec_kind)?;

            let fields = match spec_kind {
                TechnicalSpecKind::Attribute => {
                    let attr_name = property_name_from_path(path);
                    layer_attr_specs_by_prim
                        .entry(prim_path.clone())
                        .or_default()
                        .push((spec_key.clone(), attr_name.clone()));
                    extract_attribute_fields(
                        &layer.logical_id,
                        path,
                        &attr_name,
                        type_name.clone(),
                        data,
                        &mut diagnostics,
                    )?
                }
                TechnicalSpecKind::Relationship => {
                    let rel_name = property_name_from_path(path);
                    extract_relationship_fields(
                        &layer.logical_id,
                        path,
                        &rel_name,
                        data,
                        &mut diagnostics,
                    )?
                }
                TechnicalSpecKind::PseudoRoot
                | TechnicalSpecKind::Prim
                | TechnicalSpecKind::Variant
                | TechnicalSpecKind::VariantSet => {
                    extract_container_fields(&layer.logical_id, path, data, &mut diagnostics)?
                }
            };

            if spec_kind == TechnicalSpecKind::Prim {
                if active_profile.is_some() {
                    layer_prim_paths.push(path.clone());
                } else {
                    inspect_nemeton_custom_data(
                        &layer.logical_id,
                        path,
                        data,
                        input,
                        &mut identity_tracker,
                        &mut diagnostics,
                    )?;
                }
            } else if spec_kind == TechnicalSpecKind::Variant {
                inspect_nemeton_custom_data(
                    &layer.logical_id,
                    path,
                    data,
                    input,
                    &mut identity_tracker,
                    &mut diagnostics,
                )?;
            }

            emit_authored_edges(
                &layer.logical_id,
                path,
                &spec_key,
                spec_kind,
                &fields,
                data,
                &mut dependencies,
            )?;

            technical_specs.insert(
                spec_key.clone(),
                TechnicalSpecRecord {
                    key: spec_key,
                    prim_path,
                    specifier,
                    type_name,
                    kind,
                    authored_prim_children,
                    fields,
                    signature: PLACEHOLDER_DIGEST,
                },
            );
        }

        if let Some(latest_profile) = active_profile {
            let (explicit_upgrade, layer_entries) = reconcile_layer_prims_with_profile(
                &layer.logical_id,
                &layer_prim_paths,
                data,
                input,
                latest_profile,
                &mut identity_tracker,
                &mut diagnostics,
            )?;
            candidate_layer_migrations.push((explicit_upgrade, layer_entries));
        }

        if !config.nvidia_revit.measurement_mappings.is_empty() {
            attach_authored_measurements(&layer_attr_specs_by_prim, config, &mut technical_specs);
        }
    }

    let colliding_keys = identity_tracker.colliding_keys;
    let verified_origins = identity_tracker
        .first_origins
        .into_iter()
        .filter(|(key, _)| !colliding_keys.contains_key(key))
        .collect();

    let mut migration_entries = Vec::new();
    for (explicit_upgrade, mut layer_entries) in candidate_layer_migrations {
        for entry in &mut layer_entries {
            if entry.status != ProfileMigrationMappingStatus::Unresolved
                && entry
                    .current_key
                    .as_ref()
                    .is_some_and(|key| colliding_keys.contains_key(key))
            {
                entry.status = ProfileMigrationMappingStatus::Unresolved;
                entry.reason =
                    "duplicate engineering identity collision under active profile".to_owned();
            }
        }
        let has_non_preserved = layer_entries
            .iter()
            .any(|entry| entry.status != ProfileMigrationMappingStatus::Preserved);
        if explicit_upgrade || has_non_preserved {
            migration_entries.extend(layer_entries);
        }
    }
    migration_entries.sort();
    migration_entries.dedup();

    Ok(AuthoredExtraction {
        technical_specs,
        authored_identities_by_origin: identity_tracker.authored_by_origin,
        verified_origins,
        colliding_keys,
        dependencies,
        diagnostics,
        migration_entries,
    })
}

pub(super) fn map_spec_type(spec_type: SpecType) -> Option<TechnicalSpecKind> {
    match spec_type {
        SpecType::PseudoRoot => Some(TechnicalSpecKind::PseudoRoot),
        SpecType::Prim => Some(TechnicalSpecKind::Prim),
        SpecType::Attribute => Some(TechnicalSpecKind::Attribute),
        SpecType::Relationship => Some(TechnicalSpecKind::Relationship),
        SpecType::Variant => Some(TechnicalSpecKind::Variant),
        SpecType::VariantSet => Some(TechnicalSpecKind::VariantSet),
        SpecType::Connection
        | SpecType::Expression
        | SpecType::Mapper
        | SpecType::MapperArg
        | SpecType::RelationshipTarget
        | SpecType::Unknown => None,
    }
}

pub(super) fn property_name_from_path(path: &SdfPath) -> String {
    path.split_property()
        .map(|(_, property)| property.to_owned())
        .unwrap_or_else(|| path.as_str().to_owned())
}

pub(super) fn read_specifier(data: &dyn AbstractData, path: &SdfPath) -> Result<Option<String>> {
    let Some(value) = data
        .try_field(path, FieldKey::Specifier.as_str())
        .with_context(|| format!("reading specifier at '{}'", path.as_str()))?
    else {
        return Ok(None);
    };
    Ok(match value.as_ref() {
        Value::Specifier(Specifier::Def) => Some("def".to_owned()),
        Value::Specifier(Specifier::Over) => Some("over".to_owned()),
        Value::Specifier(Specifier::Class) => Some("class".to_owned()),
        other => decode_text_value(other),
    })
}

pub(super) fn read_token_or_string_field(
    data: &dyn AbstractData,
    path: &SdfPath,
    field: &str,
) -> Result<Option<String>> {
    let Some(value) = data
        .try_field(path, field)
        .with_context(|| format!("reading field '{field}' at '{}'", path.as_str()))?
    else {
        return Ok(None);
    };
    Ok(decode_text_value(&value)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty()))
}

pub(super) fn read_authored_prim_children(
    data: &dyn AbstractData,
    path: &SdfPath,
    spec_kind: TechnicalSpecKind,
) -> Result<Vec<String>> {
    if !matches!(
        spec_kind,
        TechnicalSpecKind::PseudoRoot | TechnicalSpecKind::Prim | TechnicalSpecKind::Variant
    ) {
        return Ok(Vec::new());
    }
    let Some(value) = data
        .try_field(path, ChildrenKey::PrimChildren.as_str())
        .with_context(|| format!("reading primChildren at '{}'", path.as_str()))?
    else {
        return Ok(Vec::new());
    };
    Ok(match value.as_ref() {
        Value::TokenVec(tokens) => tokens
            .iter()
            .map(|token| token.as_str().to_owned())
            .collect(),
        Value::StringVec(names) => names.clone(),
        _ => Vec::new(),
    })
}

fn read_bool_field(data: &dyn AbstractData, path: &SdfPath, field: &str) -> Result<bool> {
    Ok(matches!(
        data.try_field(path, field)
            .with_context(|| format!("reading boolean field '{field}' at '{}'", path.as_str()))?
            .as_deref(),
        Some(Value::Bool(true))
    ))
}

pub(super) fn extract_attribute_fields(
    layer_id: &str,
    path: &SdfPath,
    attr_name: &str,
    usd_type_name: Option<String>,
    data: &dyn AbstractData,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<BTreeMap<String, TypedAuthoredField>> {
    let spec_path = path.as_str();
    let default_value = data
        .try_field(path, FieldKey::Default.as_str())
        .with_context(|| format!("reading default value at '{spec_path}'"))?
        .map(|raw| {
            convert_authored_value(
                layer_id,
                spec_path,
                FieldKey::Default.as_str(),
                raw.into_owned(),
                diagnostics,
            )
        });

    let mut time_samples = Vec::new();
    if let Some(raw_samples) = data
        .try_field(path, FieldKey::TimeSamples.as_str())
        .with_context(|| format!("reading timeSamples at '{spec_path}'"))?
    {
        match raw_samples.into_owned() {
            Value::TimeSamples(samples) => {
                time_samples.reserve(samples.len());
                for (time_code, sample_val) in samples {
                    let converted = convert_authored_value(
                        layer_id,
                        spec_path,
                        FieldKey::TimeSamples.as_str(),
                        sample_val,
                        diagnostics,
                    );
                    time_samples.push(TimedValueSample {
                        time_code,
                        value: converted,
                    });
                }
                time_samples.sort_by(TimedValueSample::cmp_time_code);
            }
            other => {
                diagnostics.push(ExtractionDiagnostic::UnsupportedFieldValue {
                    layer_id: layer_id.to_owned(),
                    spec_path: spec_path.to_owned(),
                    field: FieldKey::TimeSamples.as_str().to_owned(),
                    detail: format!(
                        "unexpected non-TimeSamples value: {}",
                        crate::derived::value_json::serialize_value_json(&other)
                    ),
                });
            }
        }
    }

    let ordered_targets = data
        .try_field(path, FieldKey::ConnectionPaths.as_str())
        .with_context(|| format!("reading connectionPaths at '{spec_path}'"))?
        .map_or_else(Vec::new, |raw| extract_ordered_path_targets(raw.as_ref()));

    let display_name = read_token_or_string_field(data, path, FieldKey::DisplayName.as_str())?;
    let is_custom = read_bool_field(data, path, FieldKey::Custom.as_str())?;

    let mut fields = BTreeMap::new();
    fields.insert(
        attr_name.to_owned(),
        TypedAuthoredField {
            name: attr_name.to_owned(),
            usd_type_name,
            default_value,
            time_samples,
            ordered_targets,
            measurement: None,
            display_name,
            is_custom,
        },
    );

    capture_extra_property_metadata(layer_id, path, data, &mut fields, diagnostics)?;
    Ok(fields)
}

fn extract_relationship_fields(
    layer_id: &str,
    path: &SdfPath,
    rel_name: &str,
    data: &dyn AbstractData,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<BTreeMap<String, TypedAuthoredField>> {
    let spec_path = path.as_str();
    let ordered_targets = data
        .try_field(path, FieldKey::TargetPaths.as_str())
        .with_context(|| format!("reading targetPaths at '{spec_path}'"))?
        .map_or_else(Vec::new, |raw| extract_ordered_path_targets(raw.as_ref()));

    let display_name = read_token_or_string_field(data, path, FieldKey::DisplayName.as_str())?;
    let is_custom = read_bool_field(data, path, FieldKey::Custom.as_str())?;

    let mut fields = BTreeMap::new();
    fields.insert(
        rel_name.to_owned(),
        TypedAuthoredField {
            name: rel_name.to_owned(),
            usd_type_name: None,
            default_value: None,
            time_samples: Vec::new(),
            ordered_targets,
            measurement: None,
            display_name,
            is_custom,
        },
    );

    capture_extra_property_metadata(layer_id, path, data, &mut fields, diagnostics)?;
    Ok(fields)
}

fn capture_extra_property_metadata(
    layer_id: &str,
    path: &SdfPath,
    data: &dyn AbstractData,
    fields: &mut BTreeMap<String, TypedAuthoredField>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<()> {
    let Some(mut field_names) = data.list_fields(path) else {
        return Ok(());
    };
    field_names.sort();

    for field_name in field_names {
        if is_structural_or_handled_property_field(&field_name) {
            continue;
        }
        let Some(raw) = data
            .try_field(path, &field_name)
            .with_context(|| format!("reading metadata '{field_name}' at '{}'", path.as_str()))?
        else {
            continue;
        };
        let converted = convert_authored_value(
            layer_id,
            path.as_str(),
            &field_name,
            raw.into_owned(),
            diagnostics,
        );
        let key = if fields.contains_key(&field_name) {
            format!("metadata:{field_name}")
        } else {
            field_name.clone()
        };
        fields.insert(
            key,
            TypedAuthoredField {
                name: field_name,
                usd_type_name: None,
                default_value: Some(converted),
                time_samples: Vec::new(),
                ordered_targets: Vec::new(),
                measurement: None,
                display_name: None,
                is_custom: false,
            },
        );
    }
    Ok(())
}

fn extract_container_fields(
    layer_id: &str,
    path: &SdfPath,
    data: &dyn AbstractData,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<BTreeMap<String, TypedAuthoredField>> {
    let mut fields = BTreeMap::new();
    let Some(mut field_names) = data.list_fields(path) else {
        return Ok(fields);
    };
    field_names.sort();

    for field_name in field_names {
        if is_structural_or_top_level_container_field(&field_name) {
            continue;
        }
        let Some(raw) = data
            .try_field(path, &field_name)
            .with_context(|| format!("reading field '{field_name}' at '{}'", path.as_str()))?
        else {
            continue;
        };
        let raw_owned = raw.into_owned();
        let ordered_targets = extract_container_targets(&field_name, &raw_owned);
        let default_value = Some(convert_authored_value(
            layer_id,
            path.as_str(),
            &field_name,
            raw_owned,
            diagnostics,
        ));
        fields.insert(
            field_name.clone(),
            TypedAuthoredField {
                name: field_name,
                usd_type_name: None,
                default_value,
                time_samples: Vec::new(),
                ordered_targets,
                measurement: None,
                display_name: None,
                is_custom: false,
            },
        );
    }

    Ok(fields)
}

fn is_structural_or_handled_property_field(name: &str) -> bool {
    name == FieldKey::TypeName.as_str()
        || name == FieldKey::Default.as_str()
        || name == FieldKey::TimeSamples.as_str()
        || name == FieldKey::TargetPaths.as_str()
        || name == FieldKey::ConnectionPaths.as_str()
        || name == FieldKey::DisplayName.as_str()
        || name == FieldKey::Custom.as_str()
        || name == ChildrenKey::ConnectionChildren.as_str()
        || name == ChildrenKey::RelationshipTargetChildren.as_str()
}

fn is_structural_or_top_level_container_field(name: &str) -> bool {
    name == FieldKey::Specifier.as_str()
        || name == FieldKey::TypeName.as_str()
        || name == FieldKey::Kind.as_str()
        || name == ChildrenKey::PrimChildren.as_str()
        || name == ChildrenKey::PropertyChildren.as_str()
        || name == ChildrenKey::VariantChildren.as_str()
        || name == ChildrenKey::VariantSetChildren.as_str()
}

pub(super) fn register_identity(
    layer_id: &str,
    prim_path: &str,
    eng_key: EngineeringEntityKey,
    display_name: Option<String>,
    type_id: Option<String>,
    tracker: &mut IdentityTracker,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) {
    tracker
        .authored_by_origin
        .insert((layer_id.to_owned(), prim_path.to_owned()), eng_key.clone());

    if let Some(first) = tracker.first_origins.get(&eng_key) {
        if first.layer_id != layer_id || first.prim_path != prim_path {
            diagnostics.push(ExtractionDiagnostic::DuplicateEngineeringIdentity {
                key: eng_key.clone(),
                first_layer: first.layer_id.clone(),
                first_prim_path: first.prim_path.clone(),
                duplicate_layer: layer_id.to_owned(),
                duplicate_prim_path: prim_path.to_owned(),
            });
            tracker.colliding_keys.entry(eng_key).or_insert_with(|| {
                format!(
                    "duplicate authored engineering identity claimed at {}:{} and {}:{}",
                    first.layer_id, first.prim_path, layer_id, prim_path
                )
            });
        }
    } else {
        tracker.first_origins.insert(
            eng_key,
            AuthoredIdentityOrigin {
                layer_id: layer_id.to_owned(),
                prim_path: prim_path.to_owned(),
                display_name,
                type_id,
            },
        );
    }
}

fn inspect_nemeton_custom_data(
    layer_id: &str,
    path: &SdfPath,
    data: &dyn AbstractData,
    input: &DerivedExtractionInput<'_>,
    tracker: &mut IdentityTracker,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<()> {
    let Some(authored) = read_authored_nemeton_for_prim(layer_id, path, data, input, diagnostics)?
    else {
        return Ok(());
    };
    register_identity(
        layer_id,
        path.as_str(),
        authored.key,
        authored.display_name,
        authored.type_id,
        tracker,
        diagnostics,
    );
    Ok(())
}

fn attach_authored_measurements(
    attr_specs_by_prim: &BTreeMap<String, Vec<(TechnicalSpecKey, String)>>,
    config: &SemanticConfig,
    technical_specs: &mut BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
) {
    for attr_specs in attr_specs_by_prim.values() {
        let mut probe_properties: Vec<SemanticProperty> = Vec::with_capacity(attr_specs.len());
        let mut spec_keys: Vec<(TechnicalSpecKey, String)> = Vec::with_capacity(attr_specs.len());

        for (spec_key, attr_name) in attr_specs {
            let Some(record) = technical_specs.get(spec_key) else {
                continue;
            };
            let Some(field) = record.fields.get(attr_name) else {
                continue;
            };
            let Some(value) = field.default_value.clone().or_else(|| {
                field
                    .time_samples
                    .first()
                    .map(|sample| sample.value.clone())
            }) else {
                continue;
            };
            probe_properties.push(SemanticProperty {
                name: attr_name.clone(),
                value,
                measurement: None,
                display_name: field.display_name.clone(),
            });
            spec_keys.push((spec_key.clone(), attr_name.clone()));
        }

        crate::nvidia::attach_measurements(&mut probe_properties, &config.nvidia_revit);

        for ((spec_key, attr_name), property) in spec_keys.into_iter().zip(probe_properties) {
            if let Some(measurement) = property.measurement
                && let Some(record) = technical_specs.get_mut(&spec_key)
                && let Some(field) = record.fields.get_mut(&attr_name)
            {
                field.measurement = Some(measurement);
            }
        }
    }
}
