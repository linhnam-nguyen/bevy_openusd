//! Per-layer authored normalization and engineering identity enrichment planning.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;

use openusd::sdf::{
    AbstractData, Data, FieldKey, ListOpType, Path as SdfPath, PathComponent, SpecType, Specifier,
};
use openusd::vt::{Dictionary, Value, ValueKind};
use usd_model::{EngineeringEntityKey, EngineeringRole, EntityKey, SourceDocumentScope};

use crate::profile::enrichment::confinement::OwnedLayerTarget;
use crate::profile::enrichment::normalize::{
    NormalizationContext, NormalizationDiagnostic, NormalizedParentRecord, plan_layer_normalization,
};
use crate::profile::enrichment::verify::{CustomDataEdit, ExpectedEnrichedPrim, LayerPlan};
use crate::profile::enrichment::{
    DerivedTypeRecord, EnrichedPrimRecord, EnrichmentDiagnostic, EnrichmentError,
    NEMETON_CUSTOM_DATA_KEY,
};
use crate::profile::schema::{
    EngineeringProfile, ExistingNamespacePolicy, ProfileSpecifier, ProfileValueType,
};

#[derive(Default)]
pub(super) struct EnrichmentAccumulator {
    pub(super) seen_instance_keys: BTreeMap<EntityKey, (String, String)>,
    pub(super) derived_types: BTreeMap<EntityKey, DerivedTypeRecord>,
    pub(super) blocking_conflicts: Vec<EnrichmentDiagnostic>,
    pub(super) unqualified_diagnostics: Vec<EnrichmentDiagnostic>,
    pub(super) enriched_prims: Vec<EnrichedPrimRecord>,
    pub(super) normalized_parents: Vec<NormalizedParentRecord>,
    pub(super) normalization_diagnostics: Vec<NormalizationDiagnostic>,
    pub(super) generic_prim_count: usize,
    pub(super) already_enriched_count: usize,
}

pub(super) fn plan_layer_canonicalization(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    profile: &EngineeringProfile,
    permit_safe_sibling_sort: bool,
    source_scope: &SourceDocumentScope,
    acc: &mut EnrichmentAccumulator,
) -> Result<LayerPlan, EnrichmentError> {
    let mut all_specs = data.spec_paths();
    all_specs.sort();

    let prim_paths: Vec<SdfPath> = all_specs
        .iter()
        .filter(|path| data.spec_type(path) == Some(SpecType::Prim))
        .cloned()
        .collect();

    let class_subtrees = collect_class_subtrees(target, data, &prim_paths)?;
    let prototype_prefixes = if profile.exclusions.exclude_prototype_subtrees {
        collect_internal_prototype_prefixes(target, data, &prim_paths)?
    } else {
        BTreeSet::new()
    };

    let normalization_context = NormalizationContext {
        profile,
        permit_safe_sibling_sort,
        class_subtrees: &class_subtrees,
        prototype_prefixes: &prototype_prefixes,
    };
    let norm_plan = plan_layer_normalization(target, data, &all_specs, &normalization_context)?;
    acc.normalized_parents.extend(norm_plan.normalized_parents);
    acc.normalization_diagnostics
        .extend(norm_plan.normalization_diagnostics);

    let mut identified_in_layer: BTreeSet<SdfPath> = BTreeSet::new();
    let mut planned_custom_data_edits: Vec<(SdfPath, CustomDataEdit)> = Vec::new();
    let mut expected_prims: Vec<ExpectedEnrichedPrim> = Vec::new();

    for prim_path in &prim_paths {
        let prim_str = prim_path.as_str();
        let specifier = read_prim_specifier(target, data, prim_path)?;
        if specifier == Some(Specifier::Class) || has_ancestor_in_set(prim_path, &class_subtrees) {
            acc.generic_prim_count += 1;
            continue;
        }
        if is_excluded_prim(prim_path, profile, &prototype_prefixes) {
            acc.generic_prim_count += 1;
            continue;
        }
        if !matches_boundary(target, data, prim_path, specifier, profile)? {
            acc.generic_prim_count += 1;
            continue;
        }
        if !profile.boundary.allow_nested_identified_prims
            && has_ancestor_in_set(prim_path, &identified_in_layer)
        {
            acc.generic_prim_count += 1;
            continue;
        }

        let id_attr = &profile.identity.instance_id_attribute;
        let id_attr_path = prim_path.append_property(id_attr.as_str()).map_err(|err| {
            EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("invalid identity attribute path for {prim_str}: {err}"),
            }
        })?;
        if data.spec_type(&id_attr_path) != Some(SpecType::Attribute) {
            acc.generic_prim_count += 1;
            continue;
        }

        let raw_id = match read_identity_value(
            target,
            data,
            &id_attr_path,
            &profile.identity.allowed_value_types,
        )? {
            Ok(value) => value,
            Err(reason) => {
                acc.unqualified_diagnostics.push(
                    EnrichmentDiagnostic::UnqualifiedIdentityAttribute {
                        layer: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        attribute: id_attr.clone(),
                        reason,
                    },
                );
                acc.generic_prim_count += 1;
                continue;
            }
        };

        let eng_key = match EngineeringEntityKey::try_new(
            source_scope.clone(),
            profile.source_system.as_str(),
            EngineeringRole::Instance,
            raw_id.as_str(),
        ) {
            Ok(key) => key,
            Err(err) => {
                acc.unqualified_diagnostics.push(
                    EnrichmentDiagnostic::UnqualifiedIdentityAttribute {
                        layer: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        attribute: id_attr.clone(),
                        reason: err.to_string(),
                    },
                );
                acc.generic_prim_count += 1;
                continue;
            }
        };

        let entity_key = eng_key.to_entity_key();
        if let Some((first_layer, first_prim_path)) = acc.seen_instance_keys.get(&entity_key) {
            acc.blocking_conflicts
                .push(EnrichmentDiagnostic::DuplicateIdentity {
                    key: entity_key,
                    first_layer: first_layer.clone(),
                    first_prim_path: first_prim_path.clone(),
                    duplicate_layer: target.rel_posix.clone(),
                    duplicate_prim_path: prim_str.to_owned(),
                });
            continue;
        }
        acc.seen_instance_keys.insert(
            entity_key.clone(),
            (target.rel_posix.clone(), prim_str.to_owned()),
        );
        identified_in_layer.insert(prim_path.clone());

        let display_name = read_optional_display_name(
            target,
            data,
            prim_path,
            profile.identity.display_name_attribute.as_deref(),
            &mut acc.unqualified_diagnostics,
        )?;

        let type_entity_key = record_optional_derived_type(
            target,
            data,
            prim_path,
            profile,
            source_scope,
            &entity_key,
            &mut acc.derived_types,
        )?;

        let nemeton = build_nemeton_dictionary(&eng_key, display_name.as_deref());

        let existing_custom_data = data
            .try_field(prim_path, FieldKey::CustomData.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read customData on {prim_str}: {err}"),
            })?;

        let (already_enriched, unrelated) = match existing_custom_data.as_deref() {
            None => {
                let mut merged = Dictionary::new();
                merged.insert(
                    NEMETON_CUSTOM_DATA_KEY.to_owned(),
                    Value::Dictionary(nemeton.clone()),
                );
                planned_custom_data_edits.push((prim_path.clone(), CustomDataEdit::Set(merged)));
                (false, HashMap::new())
            }
            Some(Value::Dictionary(existing_dict)) => {
                let unrelated: HashMap<String, Value> = existing_dict
                    .iter()
                    .filter(|(key, _)| key.as_str() != NEMETON_CUSTOM_DATA_KEY)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                match existing_dict.get(NEMETON_CUSTOM_DATA_KEY) {
                    None => {
                        let mut merged = existing_dict.clone();
                        merged.insert(
                            NEMETON_CUSTOM_DATA_KEY.to_owned(),
                            Value::Dictionary(nemeton.clone()),
                        );
                        planned_custom_data_edits
                            .push((prim_path.clone(), CustomDataEdit::Set(merged)));
                        (false, unrelated)
                    }
                    Some(Value::Dictionary(existing_nemeton)) => {
                        match profile.conflict_policy.existing_nemeton_namespace {
                            ExistingNamespacePolicy::IdempotentIfEqualElseFailClosed => {
                                if existing_nemeton == &nemeton {
                                    acc.already_enriched_count += 1;
                                    (true, unrelated)
                                } else {
                                    acc.blocking_conflicts.push(
                                        EnrichmentDiagnostic::NamespaceCollision {
                                            layer: target.rel_posix.clone(),
                                            prim_path: prim_str.to_owned(),
                                            reason: "existing customData.nemeton differs from computed identity".to_owned(),
                                        },
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                    Some(_) => {
                        acc.blocking_conflicts
                            .push(EnrichmentDiagnostic::NamespaceCollision {
                                layer: target.rel_posix.clone(),
                                prim_path: prim_str.to_owned(),
                                reason: "existing customData.nemeton is not a dictionary"
                                    .to_owned(),
                            });
                        continue;
                    }
                }
            }
            Some(_) => {
                acc.blocking_conflicts
                    .push(EnrichmentDiagnostic::NamespaceCollision {
                        layer: target.rel_posix.clone(),
                        prim_path: prim_str.to_owned(),
                        reason: "existing customData is not a dictionary".to_owned(),
                    });
                continue;
            }
        };

        acc.enriched_prims.push(EnrichedPrimRecord {
            layer: target.rel_posix.clone(),
            prim_path: prim_str.to_owned(),
            entity_key: entity_key.clone(),
            native_id: eng_key.native_id().to_owned(),
            display_name,
            type_entity_key,
            already_enriched,
        });
        expected_prims.push(ExpectedEnrichedPrim {
            prim_path: prim_path.clone(),
            expected_nemeton: nemeton,
            expected_unrelated_custom_data: unrelated,
            expected_entity_key: entity_key,
        });
    }

    let has_edits =
        !norm_plan.planned_prim_children_edits.is_empty() || !planned_custom_data_edits.is_empty();
    let baseline_data = if has_edits {
        Some(
            Data::from_abstract(data).map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to snapshot authored layer data: {err}"),
            })?,
        )
    } else {
        None
    };

    Ok(LayerPlan {
        baseline_data,
        expected_prim_children: norm_plan.expected_prim_children,
        planned_prim_children_edits: norm_plan.planned_prim_children_edits,
        planned_custom_data_edits,
        expected_prims,
        expected_removed_prims: Vec::new(),
    })
}

pub(crate) fn build_nemeton_dictionary(
    eng_key: &EngineeringEntityKey,
    display_name: Option<&str>,
) -> Dictionary {
    let mut nemeton = Dictionary::new();
    nemeton.insert(
        "id".to_owned(),
        Value::String(eng_key.native_id().to_owned()),
    );
    nemeton.insert(
        "source".to_owned(),
        Value::String(eng_key.source_system().to_owned()),
    );
    nemeton.insert(
        "role".to_owned(),
        Value::String(eng_key.role().as_str().to_owned()),
    );
    if let Some(name) = display_name {
        nemeton.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    nemeton
}

pub(crate) fn parse_nemeton_identity(
    raw: &Value,
    source_scope: &SourceDocumentScope,
) -> Result<(EngineeringEntityKey, Option<String>, Option<String>), String> {
    let Value::Dictionary(nemeton) = raw else {
        return Err("customData.nemeton must be a dictionary".to_owned());
    };
    let id = read_required_nemeton_text(nemeton, "id")
        .ok_or_else(|| "customData.nemeton.id must be a non-empty string or token".to_owned())?;
    let source = read_required_nemeton_text(nemeton, "source").ok_or_else(|| {
        "customData.nemeton.source must be a non-empty string or token".to_owned()
    })?;
    let role_text = read_required_nemeton_text(nemeton, "role")
        .ok_or_else(|| "customData.nemeton.role must be \"instance\" or \"type\"".to_owned())?;
    let role = EngineeringRole::from_str(&role_text).map_err(|err| err.to_string())?;
    let display_name = match nemeton.get("name") {
        None => None,
        Some(value) => Some(read_nemeton_string_or_token(value).ok_or_else(|| {
            "customData.nemeton.name must be a non-empty string or token".to_owned()
        })?),
    };
    let type_id = match nemeton.get("type_id") {
        None => None,
        Some(value) => Some(read_nemeton_string_or_token(value).ok_or_else(|| {
            "customData.nemeton.type_id must be a non-empty string or token".to_owned()
        })?),
    };
    let eng_key = EngineeringEntityKey::try_new(source_scope.clone(), source, role, id)
        .map_err(|err| err.to_string())?;
    Ok((eng_key, display_name, type_id))
}

fn read_required_nemeton_text(dict: &HashMap<String, Value>, key: &str) -> Option<String> {
    dict.get(key).and_then(read_nemeton_string_or_token)
}

fn read_nemeton_string_or_token(value: &Value) -> Option<String> {
    let raw = value_as_token_or_string(Some(value))?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn matches_creator_selector(
    profile: &EngineeringProfile,
    creator: Option<&str>,
) -> bool {
    let Some(creator) = creator else {
        return false;
    };
    if let Some(prefix) = profile.selector.layer_creator_prefix.as_deref()
        && !creator.starts_with(prefix)
    {
        return false;
    }
    if let Some(contains) = profile.selector.layer_creator_contains.as_deref()
        && !creator.contains(contains)
    {
        return false;
    }
    true
}

pub(crate) fn collect_class_subtrees(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeSet<SdfPath>, EnrichmentError> {
    collect_class_subtrees_from_data(data, prim_paths).map_err(|message| EnrichmentError::LayerIo {
        path: target.path.clone(),
        message,
    })
}

pub(crate) fn collect_class_subtrees_from_data(
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeSet<SdfPath>, String> {
    let mut class_subtrees: BTreeSet<SdfPath> = BTreeSet::new();
    for prim_path in prim_paths {
        if read_prim_specifier_from_data(data, prim_path)? == Some(Specifier::Class) {
            class_subtrees.insert(prim_path.clone());
        }
    }
    Ok(class_subtrees)
}

pub(crate) fn collect_internal_prototype_prefixes(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeSet<SdfPath>, EnrichmentError> {
    collect_internal_prototype_prefixes_from_data(data, prim_paths).map_err(|message| {
        EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        }
    })
}

pub(crate) fn collect_internal_prototype_prefixes_from_data(
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeSet<SdfPath>, String> {
    let mut prefixes: BTreeSet<SdfPath> = BTreeSet::new();
    for prim_path in prim_paths {
        let is_instanceable = matches!(
            data.try_field(prim_path, FieldKey::Instanceable.as_str())
                .map_err(|err| format!("failed to read instanceable on {prim_path}: {err}"))?
                .as_deref(),
            Some(Value::Bool(true))
        );
        if !is_instanceable {
            continue;
        }
        if let Some(Value::ReferenceListOp(op)) = data
            .try_field(prim_path, FieldKey::References.as_str())
            .map_err(|err| format!("failed to read references on {prim_path}: {err}"))?
            .as_deref()
        {
            for ty in [
                ListOpType::Explicit,
                ListOpType::Added,
                ListOpType::Prepended,
                ListOpType::Appended,
            ] {
                for reference in op.items(ty) {
                    if reference.asset_path.is_empty() && !reference.prim_path.is_empty() {
                        prefixes.insert(reference.prim_path.clone());
                    }
                }
            }
        }
        match data
            .try_field(prim_path, FieldKey::Payload.as_str())
            .map_err(|err| format!("failed to read payload on {prim_path}: {err}"))?
            .as_deref()
        {
            Some(Value::PayloadListOp(op)) => {
                for ty in [
                    ListOpType::Explicit,
                    ListOpType::Added,
                    ListOpType::Prepended,
                    ListOpType::Appended,
                ] {
                    for payload in op.items(ty) {
                        if payload.asset_path.is_empty() && !payload.prim_path.is_empty() {
                            prefixes.insert(payload.prim_path.clone());
                        }
                    }
                }
            }
            Some(Value::Payload(payload)) => {
                if payload.asset_path.is_empty() && !payload.prim_path.is_empty() {
                    prefixes.insert(payload.prim_path.clone());
                }
            }
            _ => {}
        }
    }
    Ok(prefixes)
}

pub(crate) fn is_excluded_prim(
    prim_path: &SdfPath,
    profile: &EngineeringProfile,
    prototype_prefixes: &BTreeSet<SdfPath>,
) -> bool {
    for component in prim_path.components() {
        if let PathComponent::Prim(segment) = component {
            if profile
                .exclusions
                .excluded_path_segments
                .iter()
                .any(|excluded| excluded == segment)
            {
                return true;
            }
            if profile.exclusions.exclude_prototype_subtrees && segment == "Prototypes" {
                return true;
            }
        }
    }
    if profile.exclusions.exclude_prototype_subtrees
        && prototype_prefixes
            .iter()
            .any(|prefix| prim_path.has_prefix(prefix))
    {
        return true;
    }
    false
}

pub(crate) fn read_prim_specifier(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
) -> Result<Option<Specifier>, EnrichmentError> {
    read_prim_specifier_from_data(data, prim_path).map_err(|message| EnrichmentError::LayerIo {
        path: target.path.clone(),
        message,
    })
}

pub(crate) fn read_prim_specifier_from_data(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
) -> Result<Option<Specifier>, String> {
    let specifier = data
        .try_field(prim_path, FieldKey::Specifier.as_str())
        .map_err(|err| format!("failed to read specifier on {prim_path}: {err}"))?;
    Ok(match specifier.as_deref() {
        Some(Value::Specifier(spec)) => Some(*spec),
        _ => None,
    })
}

fn matches_boundary(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    specifier: Option<Specifier>,
    profile: &EngineeringProfile,
) -> Result<bool, EnrichmentError> {
    matches_boundary_from_data(data, prim_path, specifier, profile).map_err(|message| {
        EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        }
    })
}

pub(crate) fn matches_boundary_from_data(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    specifier: Option<Specifier>,
    profile: &EngineeringProfile,
) -> Result<bool, String> {
    let Some(spec) = specifier else {
        return Ok(false);
    };
    let specifier_matches = profile
        .boundary
        .allowed_specifiers
        .iter()
        .any(|allowed| matches!((allowed, spec), (ProfileSpecifier::Def, Specifier::Def)));
    if !specifier_matches {
        return Ok(false);
    }

    let type_name = data
        .try_field(prim_path, FieldKey::TypeName.as_str())
        .map_err(|err| format!("failed to read typeName on {prim_path}: {err}"))?;
    let Some(type_name_str) = value_as_token_or_string(type_name.as_deref()) else {
        return Ok(false);
    };
    if !profile
        .boundary
        .allowed_prim_types
        .iter()
        .any(|allowed| allowed == type_name_str)
    {
        return Ok(false);
    }

    if !profile.boundary.allowed_kinds.is_empty() {
        let kind = data
            .try_field(prim_path, FieldKey::Kind.as_str())
            .map_err(|err| format!("failed to read kind on {prim_path}: {err}"))?;
        let Some(kind_str) = value_as_token_or_string(kind.as_deref()) else {
            return Ok(false);
        };
        if !profile
            .boundary
            .allowed_kinds
            .iter()
            .any(|allowed| allowed == kind_str)
        {
            return Ok(false);
        }
    }

    Ok(true)
}

pub(crate) fn has_ancestor_in_set(prim_path: &SdfPath, ancestors: &BTreeSet<SdfPath>) -> bool {
    prim_path
        .strict_ancestors_below_root()
        .any(|ancestor| ancestors.contains(&ancestor))
}

pub(crate) fn value_as_token_or_string(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Token(token)) => Some(token.as_str()),
        Some(Value::String(text)) => Some(text.as_str()),
        _ => None,
    }
}

fn read_identity_value(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    attr_path: &SdfPath,
    allowed_types: &[ProfileValueType],
) -> Result<Result<String, String>, EnrichmentError> {
    read_identity_value_from_data(data, attr_path, allowed_types).map_err(|message| {
        EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        }
    })
}

pub(crate) fn read_identity_value_from_data(
    data: &dyn AbstractData,
    attr_path: &SdfPath,
    allowed_types: &[ProfileValueType],
) -> Result<Result<String, String>, String> {
    let value = data
        .try_field(attr_path, FieldKey::Default.as_str())
        .map_err(|err| format!("failed to read attribute default at {attr_path}: {err}"))?;
    let Some(value) = value.as_deref() else {
        return Ok(Err(
            "identity attribute has no authored default value".to_owned()
        ));
    };
    let text = match value {
        Value::String(text) if allowed_types.contains(&ProfileValueType::String) => text.as_str(),
        Value::Token(token) if allowed_types.contains(&ProfileValueType::Token) => token.as_str(),
        other => {
            return Ok(Err(format!(
                "unexpected value type '{}'",
                ValueKind::from(other)
            )));
        }
    };
    if text.trim().is_empty() {
        return Ok(Err(
            "identity attribute value is empty or whitespace-only".to_owned()
        ));
    }
    if text.chars().any(char::is_control) {
        return Ok(Err(
            "identity attribute value contains control characters".to_owned()
        ));
    }
    Ok(Ok(text.to_owned()))
}

fn read_optional_display_name(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    display_attr: Option<&str>,
    unqualified_diagnostics: &mut Vec<EnrichmentDiagnostic>,
) -> Result<Option<String>, EnrichmentError> {
    let Some(attr_name) = display_attr else {
        return Ok(None);
    };
    match read_optional_display_name_from_data(data, prim_path, Some(attr_name)).map_err(
        |message| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        },
    )? {
        Ok(name) => Ok(name),
        Err(reason) => {
            unqualified_diagnostics.push(EnrichmentDiagnostic::UnqualifiedDisplayAttribute {
                layer: target.rel_posix.clone(),
                prim_path: prim_path.as_str().to_owned(),
                attribute: attr_name.to_owned(),
                reason,
            });
            Ok(None)
        }
    }
}

pub(crate) fn read_optional_display_name_from_data(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    display_attr: Option<&str>,
) -> Result<Result<Option<String>, String>, String> {
    let Some(attr_name) = display_attr else {
        return Ok(Ok(None));
    };
    let attr_path = prim_path
        .append_property(attr_name)
        .map_err(|err| format!("invalid display attribute path on {prim_path}: {err}"))?;
    if data.spec_type(&attr_path) != Some(SpecType::Attribute) {
        return Ok(Ok(None));
    }
    let value = data
        .try_field(&attr_path, FieldKey::Default.as_str())
        .map_err(|err| format!("failed to read display attribute at {attr_path}: {err}"))?;
    let Some(value) = value.as_deref() else {
        return Ok(Err(
            "display attribute has no authored default value".to_owned()
        ));
    };
    let raw = match value {
        Value::String(text) => text.as_str(),
        Value::Token(token) => token.as_str(),
        other => {
            return Ok(Err(format!(
                "unexpected display value type '{}'",
                ValueKind::from(other)
            )));
        }
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw.chars().any(char::is_control) {
        return Ok(Err(
            "display attribute value is empty or contains control characters".to_owned(),
        ));
    }
    Ok(Ok(Some(trimmed.to_owned())))
}

fn record_optional_derived_type(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    profile: &EngineeringProfile,
    source_scope: &SourceDocumentScope,
    instance_key: &EntityKey,
    derived_types: &mut BTreeMap<EntityKey, DerivedTypeRecord>,
) -> Result<Option<EntityKey>, EnrichmentError> {
    let Some((type_eng_key, type_name)) =
        read_optional_derived_type_from_data(data, prim_path, profile, source_scope).map_err(
            |message| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message,
            },
        )?
    else {
        return Ok(None);
    };

    let type_entity_key = type_eng_key.to_entity_key();
    let entry = derived_types
        .entry(type_entity_key.clone())
        .or_insert_with(|| DerivedTypeRecord {
            entity_key: type_entity_key.clone(),
            native_type_id: type_eng_key.native_id().to_owned(),
            type_name: type_name.clone(),
            instance_keys: Vec::new(),
        });
    if entry.type_name.is_none() && type_name.is_some() {
        entry.type_name = type_name;
    }
    entry.instance_keys.push(instance_key.clone());
    Ok(Some(type_entity_key))
}

pub(crate) fn read_optional_derived_type_from_data(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    profile: &EngineeringProfile,
    source_scope: &SourceDocumentScope,
) -> Result<Option<(EngineeringEntityKey, Option<String>)>, String> {
    let Some(type_mapping) = &profile.type_mapping else {
        return Ok(None);
    };
    let type_attr_path = prim_path
        .append_property(type_mapping.type_id_attribute.as_str())
        .map_err(|err| format!("invalid type attribute path on {prim_path}: {err}"))?;
    if data.spec_type(&type_attr_path) != Some(SpecType::Attribute) {
        return Ok(None);
    }
    let value = data
        .try_field(&type_attr_path, FieldKey::Default.as_str())
        .map_err(|err| format!("failed to read type attribute at {type_attr_path}: {err}"))?;
    let Some(raw_type_id) = value_as_token_or_string(value.as_deref()) else {
        return Ok(None);
    };
    if raw_type_id.trim().is_empty() || raw_type_id.chars().any(char::is_control) {
        return Ok(None);
    }
    let Ok(type_eng_key) = EngineeringEntityKey::try_new(
        source_scope.clone(),
        profile.source_system.as_str(),
        EngineeringRole::Type,
        raw_type_id,
    ) else {
        return Ok(None);
    };

    let type_name = match type_mapping.type_name_attribute.as_deref() {
        Some(attr_name) => read_optional_string_attr_from_data(data, prim_path, attr_name)?,
        None => None,
    };

    Ok(Some((type_eng_key, type_name)))
}

fn read_optional_string_attr_from_data(
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    attr_name: &str,
) -> Result<Option<String>, String> {
    let attr_path = prim_path
        .append_property(attr_name)
        .map_err(|err| format!("invalid attribute path '{attr_name}' on {prim_path}: {err}"))?;
    if data.spec_type(&attr_path) != Some(SpecType::Attribute) {
        return Ok(None);
    }
    let value = data
        .try_field(&attr_path, FieldKey::Default.as_str())
        .map_err(|err| format!("failed to read attribute default at {attr_path}: {err}"))?;
    let Some(text) = value_as_token_or_string(value.as_deref()) else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || text.chars().any(char::is_control) {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}
