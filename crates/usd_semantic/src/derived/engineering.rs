//! Pass 2: authored subtree ownership and verified engineering type attribution.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use openusd::sdf::{FieldKey, Path as SdfPath};
use openusd::usd::Stage;
use openusd::vt::Value;
use usd_model::{
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, EdgeProvenance, EngineeringEntityKey,
    EngineeringIdentityProvenance, EngineeringRecord, EngineeringRole, EngineeringTypeRecord,
    ExtractionDiagnostic, TechnicalSpecKey, TechnicalSpecKind, TypeAttributionStatus,
};

use crate::config::SemanticConfig;
use crate::derived::authored::{AuthoredExtraction, AuthoredIdentityOrigin};
use crate::derived::value::decode_text_value;
use crate::derived::{DerivedExtractionInput, PLACEHOLDER_DIGEST, ParticipatingLayers};

const SUBTREE_OWNERSHIP_RULE: &str = "authored_subtree_ownership";
const AUTHORED_TYPE_PRIM_RULE: &str = "authored_type_prim";
const AUTHORED_NEMETON_TYPE_ID_ATTRIBUTE: &str = "customData.nemeton.type_id";
const AUTHORED_NEMETON_TYPE_ID_RULE: &str = "authored_nemeton_type_id";
const CONFIG_TYPE_MAPPING_RULE: &str = "config_type_id_property";

pub(super) struct EngineeringExtraction {
    pub(super) engineering_entities: BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    pub(super) engineering_types: BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
}

pub(super) struct EngineeringPassContext<'a> {
    pub(super) stage: &'a Stage,
    pub(super) layers: &'a ParticipatingLayers,
    pub(super) traversed_paths: &'a [SdfPath],
    pub(super) authored: &'a AuthoredExtraction,
    pub(super) input: &'a DerivedExtractionInput<'a>,
    pub(super) config: &'a SemanticConfig,
}

struct TypeAttributionSink<'a> {
    engineering_entities: &'a mut BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    engineering_types: &'a mut BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
    dependencies: &'a mut Vec<DependencyEdge>,
    diagnostics: &'a mut Vec<ExtractionDiagnostic>,
}

struct MetadataTypeRule<'a> {
    type_id_attribute: &'a str,
    type_name_attribute: Option<&'a str>,
    rule: &'a str,
}

pub(super) fn extract_engineering_records(
    ctx: &EngineeringPassContext<'_>,
    dependencies: &mut Vec<DependencyEdge>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<EngineeringExtraction> {
    let mut engineering_entities: BTreeMap<EngineeringEntityKey, EngineeringRecord> =
        BTreeMap::new();
    let mut engineering_types: BTreeMap<EngineeringEntityKey, EngineeringTypeRecord> =
        BTreeMap::new();
    let mut verified_type_by_origin: BTreeMap<(String, String), EngineeringEntityKey> =
        BTreeMap::new();

    for (key, origin) in &ctx.authored.verified_origins {
        match key.role() {
            EngineeringRole::Instance => {
                engineering_entities.insert(
                    key.clone(),
                    EngineeringRecord {
                        key: key.clone(),
                        display_name: origin.display_name.clone(),
                        provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                            layer_id: origin.layer_id.clone(),
                            prim_path: origin.prim_path.clone(),
                        },
                        type_key: None,
                        type_attribution: TypeAttributionStatus::Unknown {
                            reason: "unassigned".to_owned(),
                        },
                        owned_technical_specs: Vec::new(),
                        signature: PLACEHOLDER_DIGEST,
                    },
                );
            }
            EngineeringRole::Type => {
                verified_type_by_origin.insert(
                    (origin.layer_id.clone(), origin.prim_path.clone()),
                    key.clone(),
                );
                engineering_types.insert(
                    key.clone(),
                    EngineeringTypeRecord {
                        key: key.clone(),
                        type_name: origin.display_name.clone(),
                        attribution: TypeAttributionStatus::VerifiedAuthoredTypePrim {
                            layer_id: origin.layer_id.clone(),
                            prim_path: origin.prim_path.clone(),
                        },
                        instance_keys: Vec::new(),
                        owned_technical_specs: Vec::new(),
                        signature: PLACEHOLDER_DIGEST,
                    },
                );
            }
        }
    }

    assign_authored_subtree_ownership(
        ctx.authored,
        &mut engineering_entities,
        &mut engineering_types,
        dependencies,
    );

    let stack_index = build_composed_origin_index(ctx.stage, ctx.layers, ctx.traversed_paths)?;

    let instance_origins: Vec<(EngineeringEntityKey, AuthoredIdentityOrigin)> = ctx
        .authored
        .verified_origins
        .iter()
        .filter(|(key, _)| key.role() == EngineeringRole::Instance)
        .map(|(key, origin)| (key.clone(), origin.clone()))
        .collect();

    let mut sink = TypeAttributionSink {
        engineering_entities: &mut engineering_entities,
        engineering_types: &mut engineering_types,
        dependencies,
        diagnostics,
    };

    for (instance_key, origin) in instance_origins {
        let composed_paths = stack_index
            .composed_paths_by_origin
            .get(&(origin.layer_id.clone(), origin.prim_path.clone()))
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if let Some(record) = sink.engineering_entities.get_mut(&instance_key)
            && record.display_name.is_none()
            && let Some(profile) = ctx.input.profile
            && profile.supports_engineering_identity()
            && let Some(display_attr) = profile.profile().identity.display_name_attribute.as_deref()
        {
            record.display_name = read_attr_text(
                ctx.stage,
                ctx.layers,
                &origin.layer_id,
                &origin.prim_path,
                composed_paths,
                display_attr,
            )?;
        }

        if let Some((type_key, type_origin)) = resolve_authored_type_prim(
            ctx.layers,
            &origin,
            composed_paths,
            &stack_index.stack_origins_by_composed,
            &verified_type_by_origin,
            &ctx.authored.verified_origins,
        )? {
            let attribution = TypeAttributionStatus::VerifiedAuthoredTypePrim {
                layer_id: type_origin.layer_id.clone(),
                prim_path: type_origin.prim_path.clone(),
            };
            if let Some(record) = sink.engineering_entities.get_mut(&instance_key) {
                record.type_key = Some(type_key.clone());
                record.type_attribution = attribution;
            }
            if let Some(type_record) = sink.engineering_types.get_mut(&type_key) {
                type_record.instance_keys.push(instance_key.clone());
            }
            sink.dependencies.push(DependencyEdge {
                source: DependencyNodeRef::Engineering { key: type_key },
                target: DependencyNodeRef::Engineering { key: instance_key },
                kind: DependencyEdgeKind::TypeToInstance,
                provenance: EdgeProvenance::Derived {
                    rule: AUTHORED_TYPE_PRIM_RULE.to_owned(),
                },
            });
            continue;
        }

        if let Some(validated_profile) = ctx.input.profile
            && validated_profile.supports_engineering_identity()
            && let Some(type_mapping) = &validated_profile.profile().type_mapping
        {
            let rule_name = format!(
                "profile_type_mapping:{}",
                validated_profile.profile().profile_id
            );
            let rule = MetadataTypeRule {
                type_id_attribute: &type_mapping.type_id_attribute,
                type_name_attribute: type_mapping.type_name_attribute.as_deref(),
                rule: &rule_name,
            };
            attribute_from_metadata(
                ctx,
                &instance_key,
                &origin,
                composed_paths,
                &rule,
                &mut sink,
            )?;
            continue;
        }

        if let Some(authored_type_id) = origin.type_id.as_deref() {
            register_verified_metadata_type(
                &instance_key,
                &origin,
                authored_type_id,
                None,
                AUTHORED_NEMETON_TYPE_ID_ATTRIBUTE,
                AUTHORED_NEMETON_TYPE_ID_RULE,
                &mut sink,
            );
            continue;
        }

        if let Some(type_id_attr) = ctx.config.type_id_property.as_deref() {
            let rule = MetadataTypeRule {
                type_id_attribute: type_id_attr,
                type_name_attribute: None,
                rule: CONFIG_TYPE_MAPPING_RULE,
            };
            attribute_from_metadata(
                ctx,
                &instance_key,
                &origin,
                composed_paths,
                &rule,
                &mut sink,
            )?;
            continue;
        }

        mark_unknown_type(
            &instance_key,
            &origin.prim_path,
            "no verified engineering type attribution evidence available".to_owned(),
            &mut sink,
        );
    }

    for record in engineering_entities.values_mut() {
        record.owned_technical_specs.sort();
        record.owned_technical_specs.dedup();
    }
    for record in engineering_types.values_mut() {
        record.owned_technical_specs.sort();
        record.owned_technical_specs.dedup();
        record.instance_keys.sort();
        record.instance_keys.dedup();
    }

    Ok(EngineeringExtraction {
        engineering_entities,
        engineering_types,
    })
}

fn assign_authored_subtree_ownership(
    authored: &AuthoredExtraction,
    engineering_entities: &mut BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    engineering_types: &mut BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
    dependencies: &mut Vec<DependencyEdge>,
) {
    let mut boundary_by_origin: BTreeMap<(String, String), Option<EngineeringEntityKey>> =
        BTreeMap::new();
    for (origin, key) in &authored.authored_identities_by_origin {
        if authored.colliding_keys.contains_key(key) {
            boundary_by_origin.insert(origin.clone(), None);
        } else {
            boundary_by_origin.insert(origin.clone(), Some(key.clone()));
        }
    }

    for (spec_key, spec_record) in &authored.technical_specs {
        if spec_key.spec_kind() == TechnicalSpecKind::PseudoRoot {
            continue;
        }
        let Ok(parsed_prim_path) = SdfPath::new(&spec_record.prim_path) else {
            continue;
        };

        let Some(owner_key) = find_nearest_layer_owner(
            spec_key.logical_layer_id(),
            &parsed_prim_path,
            &boundary_by_origin,
        ) else {
            continue;
        };

        attach_owned_spec(
            &owner_key,
            spec_key,
            engineering_entities,
            engineering_types,
            dependencies,
        );
    }
}

fn find_nearest_layer_owner(
    layer_id: &str,
    prim_path: &SdfPath,
    boundary_by_origin: &BTreeMap<(String, String), Option<EngineeringEntityKey>>,
) -> Option<EngineeringEntityKey> {
    let mut current = Some(prim_path.clone());
    while let Some(candidate) = current {
        if candidate.is_abs_root() {
            break;
        }
        let exact = candidate.as_str();
        if let Some(boundary) = boundary_by_origin.get(&(layer_id.to_owned(), exact.to_owned())) {
            return boundary.clone();
        }
        let stripped = candidate.strip_variant_selections();
        if stripped.as_str() != exact
            && !stripped.is_abs_root()
            && let Some(boundary) =
                boundary_by_origin.get(&(layer_id.to_owned(), stripped.as_str().to_owned()))
        {
            return boundary.clone();
        }
        current = candidate.parent();
    }
    None
}

fn attach_owned_spec(
    owner_key: &EngineeringEntityKey,
    spec_key: &TechnicalSpecKey,
    engineering_entities: &mut BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    engineering_types: &mut BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
    dependencies: &mut Vec<DependencyEdge>,
) {
    match owner_key.role() {
        EngineeringRole::Instance => {
            if let Some(record) = engineering_entities.get_mut(owner_key) {
                record.owned_technical_specs.push(spec_key.clone());
            }
        }
        EngineeringRole::Type => {
            if let Some(record) = engineering_types.get_mut(owner_key) {
                record.owned_technical_specs.push(spec_key.clone());
            }
        }
    }
    dependencies.push(DependencyEdge {
        source: DependencyNodeRef::Engineering {
            key: owner_key.clone(),
        },
        target: DependencyNodeRef::TechnicalSpec {
            key: spec_key.clone(),
        },
        kind: DependencyEdgeKind::EngineeringOwnsSpec,
        provenance: EdgeProvenance::Derived {
            rule: SUBTREE_OWNERSHIP_RULE.to_owned(),
        },
    });
}

struct ComposedOriginIndex {
    composed_paths_by_origin: BTreeMap<(String, String), Vec<SdfPath>>,
    stack_origins_by_composed: BTreeMap<String, Vec<(String, String)>>,
}

fn build_composed_origin_index(
    stage: &Stage,
    layers: &ParticipatingLayers,
    traversed_paths: &[SdfPath],
) -> Result<ComposedOriginIndex> {
    let mut composed_paths_by_origin: BTreeMap<(String, String), Vec<SdfPath>> = BTreeMap::new();
    let mut stack_origins_by_composed: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    for path in traversed_paths {
        if path.is_abs_root() {
            continue;
        }
        let prim = stage
            .prim(path.clone())
            .with_context(|| format!("opening prim '{}' for origin indexing", path.as_str()))?;
        if prim.is_prototype()? || prim.is_in_prototype()? {
            continue;
        }
        let mut stack_origins = Vec::new();
        for site in prim
            .prim_stack()
            .with_context(|| format!("reading prim_stack for '{}'", path.as_str()))?
        {
            let Some(logical_id) = layers.logical_id_for(site.layer.identifier()) else {
                continue;
            };
            let exact_path = site.path.as_str().to_owned();
            let stripped_path = site.path.strip_variant_selections().as_str().to_owned();
            let exact_origin = (logical_id.to_owned(), exact_path.clone());
            composed_paths_by_origin
                .entry(exact_origin.clone())
                .or_default()
                .push(path.clone());
            stack_origins.push(exact_origin);
            if stripped_path != exact_path {
                let stripped_origin = (logical_id.to_owned(), stripped_path);
                composed_paths_by_origin
                    .entry(stripped_origin.clone())
                    .or_default()
                    .push(path.clone());
                stack_origins.push(stripped_origin);
            }
        }
        stack_origins_by_composed.insert(path.as_str().to_owned(), stack_origins);
    }

    Ok(ComposedOriginIndex {
        composed_paths_by_origin,
        stack_origins_by_composed,
    })
}

fn resolve_authored_type_prim<'a>(
    layers: &ParticipatingLayers,
    instance_origin: &AuthoredIdentityOrigin,
    composed_paths: &[SdfPath],
    stack_origins_by_composed: &BTreeMap<String, Vec<(String, String)>>,
    verified_type_by_origin: &BTreeMap<(String, String), EngineeringEntityKey>,
    verified_origins: &'a BTreeMap<EngineeringEntityKey, AuthoredIdentityOrigin>,
) -> Result<Option<(EngineeringEntityKey, &'a AuthoredIdentityOrigin)>> {
    for composed_path in composed_paths {
        if let Some(stack) = stack_origins_by_composed.get(composed_path.as_str()) {
            for site_origin in stack {
                if let Some(type_key) = verified_type_by_origin.get(site_origin)
                    && let Some(type_origin) = verified_origins.get(type_key)
                {
                    return Ok(Some((type_key.clone(), type_origin)));
                }
            }
        }
    }

    let Some(handle) = layers.handle_for_logical_id(&instance_origin.layer_id) else {
        return Ok(None);
    };
    let guard = handle.try_borrow().with_context(|| {
        format!(
            "borrowing layer '{}' for type prim arc lookup",
            instance_origin.layer_id
        )
    })?;
    let data = guard.data();
    let Ok(prim_path) = SdfPath::new(&instance_origin.prim_path) else {
        return Ok(None);
    };
    for field in [
        FieldKey::InheritPaths.as_str(),
        FieldKey::Specializes.as_str(),
    ] {
        let Some(raw) = data
            .try_field(&prim_path, field)
            .with_context(|| format!("reading {field} at '{}'", prim_path.as_str()))?
        else {
            continue;
        };
        if let Value::PathListOp(op) = raw.as_ref() {
            for target in op.flatten() {
                let candidate = (instance_origin.layer_id.clone(), target.as_str().to_owned());
                if let Some(type_key) = verified_type_by_origin.get(&candidate)
                    && let Some(type_origin) = verified_origins.get(type_key)
                {
                    return Ok(Some((type_key.clone(), type_origin)));
                }
            }
        }
    }

    Ok(None)
}

fn attribute_from_metadata(
    ctx: &EngineeringPassContext<'_>,
    instance_key: &EngineeringEntityKey,
    origin: &AuthoredIdentityOrigin,
    composed_paths: &[SdfPath],
    meta_rule: &MetadataTypeRule<'_>,
    sink: &mut TypeAttributionSink<'_>,
) -> Result<()> {
    let raw_type_id = read_attr_text(
        ctx.stage,
        ctx.layers,
        &origin.layer_id,
        &origin.prim_path,
        composed_paths,
        meta_rule.type_id_attribute,
    )?;

    let Some(type_id) = raw_type_id else {
        let reason = format!(
            "attribute '{}' is missing or unreadable on '{}'",
            meta_rule.type_id_attribute, origin.prim_path
        );
        mark_unknown_type(instance_key, &origin.prim_path, reason, sink);
        return Ok(());
    };

    let type_name = match meta_rule.type_name_attribute {
        Some(attr) => read_attr_text(
            ctx.stage,
            ctx.layers,
            &origin.layer_id,
            &origin.prim_path,
            composed_paths,
            attr,
        )?,
        None => None,
    };

    register_verified_metadata_type(
        instance_key,
        origin,
        type_id.as_str(),
        type_name,
        meta_rule.type_id_attribute,
        meta_rule.rule,
        sink,
    );

    Ok(())
}

fn register_verified_metadata_type(
    instance_key: &EngineeringEntityKey,
    origin: &AuthoredIdentityOrigin,
    type_id: &str,
    type_name: Option<String>,
    attribute_label: &str,
    rule: &str,
    sink: &mut TypeAttributionSink<'_>,
) {
    let type_key = match EngineeringEntityKey::try_new(
        instance_key.source_scope().clone(),
        instance_key.source_system(),
        EngineeringRole::Type,
        type_id,
    ) {
        Ok(key) => key,
        Err(err) => {
            let reason = format!(
                "attribute '{attribute_label}' on '{}' produced invalid type key: {err}",
                origin.prim_path
            );
            mark_unknown_type(instance_key, &origin.prim_path, reason, sink);
            return;
        }
    };

    let attribution = if let Some(existing) = sink.engineering_types.get_mut(&type_key) {
        if existing.type_name.is_none() {
            existing.type_name = type_name;
        }
        existing.instance_keys.push(instance_key.clone());
        existing.attribution.clone()
    } else {
        let metadata_attribution = TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: attribute_label.to_owned(),
        };
        sink.engineering_types.insert(
            type_key.clone(),
            EngineeringTypeRecord {
                key: type_key.clone(),
                type_name,
                attribution: metadata_attribution.clone(),
                instance_keys: vec![instance_key.clone()],
                owned_technical_specs: Vec::new(),
                signature: PLACEHOLDER_DIGEST,
            },
        );
        metadata_attribution
    };

    if let Some(record) = sink.engineering_entities.get_mut(instance_key) {
        record.type_key = Some(type_key.clone());
        record.type_attribution = attribution;
    }

    sink.dependencies.push(DependencyEdge {
        source: DependencyNodeRef::Engineering { key: type_key },
        target: DependencyNodeRef::Engineering {
            key: instance_key.clone(),
        },
        kind: DependencyEdgeKind::TypeToInstance,
        provenance: EdgeProvenance::Derived {
            rule: rule.to_owned(),
        },
    });
}

fn mark_unknown_type(
    instance_key: &EngineeringEntityKey,
    prim_path: &str,
    reason: String,
    sink: &mut TypeAttributionSink<'_>,
) {
    if let Some(record) = sink.engineering_entities.get_mut(instance_key) {
        record.type_key = None;
        record.type_attribution = TypeAttributionStatus::Unknown {
            reason: reason.clone(),
        };
    }
    sink.diagnostics
        .push(ExtractionDiagnostic::UnknownTypeAttribution {
            instance_key: instance_key.clone(),
            prim_path: prim_path.to_owned(),
            reason,
        });
}

fn read_attr_text(
    stage: &Stage,
    layers: &ParticipatingLayers,
    layer_id: &str,
    authored_prim_path: &str,
    composed_paths: &[SdfPath],
    attribute_name: &str,
) -> Result<Option<String>> {
    if let Some(handle) = layers.handle_for_logical_id(layer_id) {
        let guard = handle
            .try_borrow()
            .with_context(|| format!("borrowing layer '{layer_id}' for attribute read"))?;
        if let Ok(prim_path) = SdfPath::new(authored_prim_path)
            && let Ok(attr_path) = prim_path.append_property(attribute_name)
            && let Some(raw) = guard
                .data()
                .try_field(&attr_path, FieldKey::Default.as_str())
                .with_context(|| format!("reading '{attribute_name}' at '{authored_prim_path}'"))?
            && let Some(text) = decode_non_empty_text(&raw)
        {
            return Ok(Some(text));
        }
    }

    for composed_path in composed_paths {
        let prim = stage.prim(composed_path.clone()).with_context(|| {
            format!(
                "opening composed prim '{}' for attribute '{attribute_name}'",
                composed_path.as_str()
            )
        })?;
        if let Some(raw) = prim.attribute(attribute_name).get::<Value>()?
            && let Some(text) = decode_non_empty_text(&raw)
        {
            return Ok(Some(text));
        }
    }

    Ok(None)
}

fn decode_non_empty_text(value: &Value) -> Option<String> {
    decode_text_value(value)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}
