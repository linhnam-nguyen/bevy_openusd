//! Owned-layer `customData.nemeton` enrichment engine with fail-closed validation
//! and post-export round-trip verification.

mod confinement;
mod verify;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use openusd::sdf::{
    AbstractData, FieldKey, Layer, ListOpType, Path as SdfPath, SpecType, Specifier,
};
use openusd::vt::{Dictionary, Value, ValueKind};
use thiserror::Error;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, EntityKey, HashDigest, SourceDocumentScope,
};

use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::verify::{
    ExpectedEnrichedPrim, LayerPlan, collect_prim_children_order, verify_layer_round_trip,
};
use crate::profile::registry::{ProfileRegistry, ProfileRegistryError, read_layer_creator};
use crate::profile::schema::{
    EngineeringProfile, ExistingNamespacePolicy, ProfileSpecifier, ProfileValueType,
    ValidatedEngineeringProfile,
};

/// Top-level `customData` dictionary key authored by Nemeton profile enrichment.
pub const NEMETON_CUSTOM_DATA_KEY: &str = "nemeton";

/// Non-blocking or blocking diagnostic recorded while inspecting owned layers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EnrichmentDiagnostic {
    UnqualifiedIdentityAttribute {
        layer: String,
        prim_path: String,
        attribute: String,
        reason: String,
    },
    UnqualifiedDisplayAttribute {
        layer: String,
        prim_path: String,
        attribute: String,
        reason: String,
    },
    DuplicateIdentity {
        key: EntityKey,
        first_layer: String,
        first_prim_path: String,
        duplicate_layer: String,
        duplicate_prim_path: String,
    },
    NamespaceCollision {
        layer: String,
        prim_path: String,
        reason: String,
    },
}

/// Fail-closed error returned when engineering profile enrichment cannot safely proceed.
#[derive(Debug, Error)]
pub enum EnrichmentError {
    #[error(
        "layer path '{}' is outside or not a confined regular file under owned root",
        path.display()
    )]
    NonOwnedLayer { path: PathBuf },

    #[error("layer '{}' must be an owned .usda layer for enrichment", path.display())]
    UnsupportedLayerFormat { path: PathBuf },

    #[error(transparent)]
    ProfileRegistry(#[from] ProfileRegistryError),

    #[error(
        "owned closure matched conflicting profiles '{first_profile}' and '{conflicting_profile}' at layer '{layer}'"
    )]
    MixedProfileLayers {
        first_profile: String,
        conflicting_profile: String,
        layer: String,
    },

    #[error(
        "profile '{profile_id}' ({profile_version}) enrichment blocked by {} conflict(s)",
        conflicts.len()
    )]
    BlockingConflicts {
        profile_id: String,
        profile_version: String,
        profile_hash: HashDigest,
        conflicts: Vec<EnrichmentDiagnostic>,
    },

    #[error("layer I/O error at '{}': {message}", path.display())]
    LayerIo { path: PathBuf, message: String },

    #[error("post-export round-trip verification failed for layer '{layer}': {reason}")]
    RoundTripVerification { layer: String, reason: String },
}

/// Summary of one prim enriched (or verified idempotently enriched) in an owned layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrichedPrimRecord {
    pub layer: String,
    pub prim_path: String,
    pub entity_key: EntityKey,
    pub native_id: String,
    pub display_name: Option<String>,
    pub type_entity_key: Option<EntityKey>,
    pub already_enriched: bool,
}

/// Derived engineering type entry indexed from instance attributes without
/// authoring any synthetic USD prims.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivedTypeRecord {
    pub entity_key: EntityKey,
    pub native_type_id: String,
    pub type_name: Option<String>,
    pub instance_keys: Vec<EntityKey>,
}

/// Complete report produced when a canonical closure matches an engineering profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrichmentReport {
    pub profile_id: String,
    pub profile_version: String,
    pub profile_hash: HashDigest,
    pub source_system: String,
    pub enriched_prims: Vec<EnrichedPrimRecord>,
    pub derived_types: Vec<DerivedTypeRecord>,
    pub unqualified_diagnostics: Vec<EnrichmentDiagnostic>,
    pub generic_prim_count: usize,
    pub already_enriched_count: usize,
}

/// Result of running declarative profile enrichment over an owned canonical closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EnrichmentOutcome {
    GenericUnmatched,
    Enriched(EnrichmentReport),
}

#[derive(Default)]
struct EnrichmentAccumulator {
    seen_instance_keys: BTreeMap<EntityKey, (String, String)>,
    derived_types: BTreeMap<EntityKey, DerivedTypeRecord>,
    blocking_conflicts: Vec<EnrichmentDiagnostic>,
    unqualified_diagnostics: Vec<EnrichmentDiagnostic>,
    enriched_prims: Vec<EnrichedPrimRecord>,
    generic_prim_count: usize,
    already_enriched_count: usize,
}

/// Enriches owned canonical `.usda` layers under `owned_root` with namespaced
/// `customData.nemeton` engineering identity records when a single profile in
/// `registry` matches the closure and enables `capabilities.engineering_identity`.
///
/// The operation is fail-closed: all confinement, profile-matching, duplicate-key,
/// and namespace-collision checks complete in memory before any layer file is written.
/// After exporting modified layers atomically as `.usda`, every layer is re-opened
/// and verified for prim-set stability, sibling order preservation, unrelated
/// `customData` preservation, and exact identity key round-tripping.
pub fn enrich_canonical_closure(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    source_extension: Option<&str>,
    registry: &ProfileRegistry,
) -> Result<EnrichmentOutcome, EnrichmentError> {
    let targets = validate_owned_layers(owned_root, owned_layers)?;

    let mut opened_layers: Vec<(OwnedLayerTarget, Layer)> = Vec::with_capacity(targets.len());
    let mut selected_profile: Option<&ValidatedEngineeringProfile> = None;

    for target in targets {
        let layer = open_owned_layer(&target)?;
        let creator = read_layer_creator(&layer).map_err(|message| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message,
        })?;
        if let Some(matched) = registry.match_layer_creator(creator.as_deref(), source_extension)? {
            match selected_profile {
                None => selected_profile = Some(matched),
                Some(first) if first.profile().profile_id != matched.profile().profile_id => {
                    return Err(EnrichmentError::MixedProfileLayers {
                        first_profile: first.profile().profile_id.clone(),
                        conflicting_profile: matched.profile().profile_id.clone(),
                        layer: target.rel_posix.clone(),
                    });
                }
                Some(_) => {}
            }
        }
        opened_layers.push((target, layer));
    }

    let Some(selected) = selected_profile else {
        return Ok(EnrichmentOutcome::GenericUnmatched);
    };
    if !selected.supports_engineering_identity() {
        return Ok(EnrichmentOutcome::GenericUnmatched);
    }
    let profile = selected.profile();

    let mut acc = EnrichmentAccumulator::default();
    let mut layer_plans: Vec<LayerPlan> = Vec::with_capacity(opened_layers.len());

    for (target, layer) in &opened_layers {
        let plan = plan_layer_enrichment(target, layer.data(), profile, source_scope, &mut acc)?;
        layer_plans.push(plan);
    }

    if !acc.blocking_conflicts.is_empty() {
        return Err(EnrichmentError::BlockingConflicts {
            profile_id: profile.profile_id.clone(),
            profile_version: profile.profile_version.clone(),
            profile_hash: selected.profile_hash(),
            conflicts: acc.blocking_conflicts,
        });
    }

    for ((target, layer), plan) in opened_layers.iter_mut().zip(&layer_plans) {
        if plan.planned_edits.is_empty() {
            continue;
        }
        layer
            .edit(|edit| {
                let data = edit.data_mut();
                for (prim_path, merged_custom_data) in &plan.planned_edits {
                    data.set_field(
                        prim_path,
                        FieldKey::CustomData.as_str(),
                        Value::Dictionary(merged_custom_data.clone()),
                    );
                }
                Ok(())
            })
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to stage customData edits: {err}"),
            })?;
        layer
            .export_as_usda(&target.path_str)
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to export enriched layer as usda: {err}"),
            })?;
    }

    let mut verified_keys: BTreeSet<EntityKey> = BTreeSet::new();
    for ((target, _), plan) in opened_layers.iter().zip(&layer_plans) {
        verify_layer_round_trip(target, plan, source_scope, &mut verified_keys)?;
    }

    Ok(EnrichmentOutcome::Enriched(EnrichmentReport {
        profile_id: profile.profile_id.clone(),
        profile_version: profile.profile_version.clone(),
        profile_hash: selected.profile_hash(),
        source_system: profile.source_system.clone(),
        enriched_prims: acc.enriched_prims,
        derived_types: acc.derived_types.into_values().collect(),
        unqualified_diagnostics: acc.unqualified_diagnostics,
        generic_prim_count: acc.generic_prim_count,
        already_enriched_count: acc.already_enriched_count,
    }))
}

fn plan_layer_enrichment(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    profile: &EngineeringProfile,
    source_scope: &SourceDocumentScope,
    acc: &mut EnrichmentAccumulator,
) -> Result<LayerPlan, EnrichmentError> {
    let mut prim_paths: Vec<SdfPath> = data
        .spec_paths()
        .into_iter()
        .filter(|path| data.spec_type(path) == Some(SpecType::Prim))
        .collect();
    prim_paths.sort();

    let baseline_prim_paths: BTreeSet<String> = prim_paths
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    let baseline_prim_children = collect_prim_children_order(target, data, &prim_paths)?;
    let prototype_prefixes = if profile.exclusions.exclude_prototype_subtrees {
        collect_internal_prototype_prefixes(target, data, &prim_paths)?
    } else {
        BTreeSet::new()
    };

    let mut class_subtrees: BTreeSet<String> = BTreeSet::new();
    let mut identified_in_layer: BTreeSet<String> = BTreeSet::new();
    let mut planned_edits: Vec<(SdfPath, Dictionary)> = Vec::new();
    let mut expected_prims: Vec<ExpectedEnrichedPrim> = Vec::new();

    for prim_path in &prim_paths {
        let prim_str = prim_path.as_str();
        let specifier = read_prim_specifier(target, data, prim_path)?;
        if specifier == Some(Specifier::Class) {
            class_subtrees.insert(prim_str.to_owned());
            acc.generic_prim_count += 1;
            continue;
        }
        if has_ancestor_in_set(prim_str, &class_subtrees) {
            acc.generic_prim_count += 1;
            continue;
        }
        if is_excluded_prim(prim_str, profile, &prototype_prefixes) {
            acc.generic_prim_count += 1;
            continue;
        }
        if !matches_boundary(target, data, prim_path, specifier, profile)? {
            acc.generic_prim_count += 1;
            continue;
        }
        if !profile.boundary.allow_nested_identified_prims
            && has_ancestor_in_set(prim_str, &identified_in_layer)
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
        identified_in_layer.insert(prim_str.to_owned());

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
        if let Some(name) = &display_name {
            nemeton.insert("name".to_owned(), Value::String(name.clone()));
        }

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
                planned_edits.push((prim_path.clone(), merged));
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
                        planned_edits.push((prim_path.clone(), merged));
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

    Ok(LayerPlan {
        baseline_prim_paths,
        baseline_prim_children,
        planned_edits,
        expected_prims,
    })
}

fn collect_internal_prototype_prefixes(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeSet<String>, EnrichmentError> {
    let mut prefixes = BTreeSet::new();
    for prim_path in prim_paths {
        let is_instanceable = matches!(
            data.try_field(prim_path, FieldKey::Instanceable.as_str())
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to read instanceable on {prim_path}: {err}"),
                })?
                .as_deref(),
            Some(Value::Bool(true))
        );
        if !is_instanceable {
            continue;
        }
        if let Some(Value::ReferenceListOp(op)) = data
            .try_field(prim_path, FieldKey::References.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read references on {prim_path}: {err}"),
            })?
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
                        prefixes.insert(reference.prim_path.as_str().to_owned());
                    }
                }
            }
        }
        match data
            .try_field(prim_path, FieldKey::Payload.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read payload on {prim_path}: {err}"),
            })?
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
                            prefixes.insert(payload.prim_path.as_str().to_owned());
                        }
                    }
                }
            }
            Some(Value::Payload(payload)) => {
                if payload.asset_path.is_empty() && !payload.prim_path.is_empty() {
                    prefixes.insert(payload.prim_path.as_str().to_owned());
                }
            }
            _ => {}
        }
    }
    Ok(prefixes)
}

fn is_excluded_prim(
    prim_str: &str,
    profile: &EngineeringProfile,
    prototype_prefixes: &BTreeSet<String>,
) -> bool {
    let segments = prim_str.split('/').filter(|seg| !seg.is_empty());
    for segment in segments {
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
    if profile.exclusions.exclude_prototype_subtrees {
        for prefix in prototype_prefixes {
            if prim_str == prefix
                || prim_str
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                return true;
            }
        }
    }
    false
}

fn read_prim_specifier(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
) -> Result<Option<Specifier>, EnrichmentError> {
    let specifier = data
        .try_field(prim_path, FieldKey::Specifier.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read specifier on {prim_path}: {err}"),
        })?;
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
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read typeName on {prim_path}: {err}"),
        })?;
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
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read kind on {prim_path}: {err}"),
            })?;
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

fn has_ancestor_in_set(prim_str: &str, ancestors: &BTreeSet<String>) -> bool {
    let mut cursor = prim_str;
    while let Some((parent, _)) = cursor.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        if ancestors.contains(parent) {
            return true;
        }
        cursor = parent;
    }
    false
}

fn value_as_token_or_string(value: Option<&Value>) -> Option<&str> {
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
    let value = data
        .try_field(attr_path, FieldKey::Default.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read attribute default at {attr_path}: {err}"),
        })?;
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
    let attr_path =
        prim_path
            .append_property(attr_name)
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("invalid display attribute path on {prim_path}: {err}"),
            })?;
    if data.spec_type(&attr_path) != Some(SpecType::Attribute) {
        return Ok(None);
    }
    let value = data
        .try_field(&attr_path, FieldKey::Default.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read display attribute at {attr_path}: {err}"),
        })?;
    let Some(value) = value.as_deref() else {
        unqualified_diagnostics.push(EnrichmentDiagnostic::UnqualifiedDisplayAttribute {
            layer: target.rel_posix.clone(),
            prim_path: prim_path.as_str().to_owned(),
            attribute: attr_name.to_owned(),
            reason: "display attribute has no authored default value".to_owned(),
        });
        return Ok(None);
    };
    let raw = match value {
        Value::String(text) => text.as_str(),
        Value::Token(token) => token.as_str(),
        other => {
            unqualified_diagnostics.push(EnrichmentDiagnostic::UnqualifiedDisplayAttribute {
                layer: target.rel_posix.clone(),
                prim_path: prim_path.as_str().to_owned(),
                attribute: attr_name.to_owned(),
                reason: format!("unexpected display value type '{}'", ValueKind::from(other)),
            });
            return Ok(None);
        }
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw.chars().any(char::is_control) {
        unqualified_diagnostics.push(EnrichmentDiagnostic::UnqualifiedDisplayAttribute {
            layer: target.rel_posix.clone(),
            prim_path: prim_path.as_str().to_owned(),
            attribute: attr_name.to_owned(),
            reason: "display attribute value is empty or contains control characters".to_owned(),
        });
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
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
    let Some(type_mapping) = &profile.type_mapping else {
        return Ok(None);
    };
    let type_attr_path = prim_path
        .append_property(type_mapping.type_id_attribute.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("invalid type attribute path on {prim_path}: {err}"),
        })?;
    if data.spec_type(&type_attr_path) != Some(SpecType::Attribute) {
        return Ok(None);
    }
    let value = data
        .try_field(&type_attr_path, FieldKey::Default.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read type attribute at {type_attr_path}: {err}"),
        })?;
    let Some(Value::String(raw_type_id)) = value.as_deref() else {
        return Ok(None);
    };
    if raw_type_id.trim().is_empty() || raw_type_id.chars().any(char::is_control) {
        return Ok(None);
    }
    let Ok(type_eng_key) = EngineeringEntityKey::try_new(
        source_scope.clone(),
        profile.source_system.as_str(),
        EngineeringRole::Type,
        raw_type_id.as_str(),
    ) else {
        return Ok(None);
    };

    let type_name = match type_mapping.type_name_attribute.as_deref() {
        Some(attr_name) => read_optional_string_attr(target, data, prim_path, attr_name)?,
        None => None,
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

fn read_optional_string_attr(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    attr_name: &str,
) -> Result<Option<String>, EnrichmentError> {
    let attr_path =
        prim_path
            .append_property(attr_name)
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("invalid attribute path '{attr_name}' on {prim_path}: {err}"),
            })?;
    if data.spec_type(&attr_path) != Some(SpecType::Attribute) {
        return Ok(None);
    }
    let value = data
        .try_field(&attr_path, FieldKey::Default.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read attribute default at {attr_path}: {err}"),
        })?;
    let Some(Value::String(text)) = value.as_deref() else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || text.chars().any(char::is_control) {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}
