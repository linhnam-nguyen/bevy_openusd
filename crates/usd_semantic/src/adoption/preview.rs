//! Immutable deterministic preview and conflict validation for generic USD selective adoption.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use openusd::sdf::{AbstractData, FieldKey, Layer, Path as SdfPath, SpecType};
use openusd::vt::{Dictionary, Value};
use usd_model::{
    EngineeringEntityKey, EngineeringRole, EntityKey, HashDigest, SourceDocumentScope,
};

use crate::adoption::inspect::{
    PrimWritability, ScalarReadOutcome, build_closure_inventory, read_authored_scalar_value,
};
use crate::adoption::selector::{AdoptionSelectorInput, compile_selectors};
use crate::adoption::{
    AdoptionDiagnostic, AdoptionDiagnosticSeverity, AdoptionPropertySource,
    GENERIC_ADOPTION_SOURCE_SYSTEM,
};
use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::plan::value_as_token_or_string;
use crate::profile::enrichment::verify::ExpectedEnrichedPrim;
use crate::profile::enrichment::{EnrichmentError, NEMETON_CUSTOM_DATA_KEY};

const MATCHED_PRIM_SET_DOMAIN: &[u8] = b"USDHub generic adoption matched prim set v1\0";
const PREVIEW_HASH_DOMAIN: &[u8] = b"USDHub generic adoption preview v1\0";
const CONFLICT_ID_DOMAIN: &[u8] = b"USDHub generic adoption conflict id v1\0";

const GENERAL_STABILITY_WARNING: &str = "Uniqueness in the current USD file does not prove stability across future exports or revisions. Verify that the chosen identity property is preserved by the upstream authoring tool.";
const PRIM_NAME_STABILITY_WARNING: &str = "Prim name was selected as the identity property. USD prim names are hierarchy-dependent and frequently change on rename, reparent, or re-export; persistence across revisions is unproven.";

/// User-approved specification for selective generic USD adoption.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectiveAdoptionSpec {
    pub selectors: Vec<AdoptionSelectorInput>,
    pub identity_property: AdoptionPropertySource,
    pub display_name_property: Option<AdoptionPropertySource>,
    pub role: EngineeringRole,
    pub type_id_property: Option<AdoptionPropertySource>,
}

/// Planned write status for one matched prim during selective adoption preview.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimWriteStatus {
    WillEnrich,
    AlreadyAdopted,
    Blocked,
}

impl PrimWriteStatus {
    fn tag(self) -> &'static str {
        match self {
            Self::WillEnrich => "will_enrich",
            Self::AlreadyAdopted => "already_adopted",
            Self::Blocked => "blocked",
        }
    }
}

/// Exact prim matched by user-approved selectors during selective adoption preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchedAdoptionPrim {
    pub layer: Option<String>,
    pub prim_path: String,
    pub type_name: Option<String>,
    pub native_id: Option<String>,
    pub scoped_entity_key: Option<EntityKey>,
    pub display_name: Option<String>,
    pub type_id: Option<String>,
    pub status: PrimWriteStatus,
    pub status_detail: Option<String>,
}

/// Fail-closed conflict classification blocking selective adoption apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdoptionConflictKind {
    InvalidSelector,
    MissingIdentityProperty,
    InvalidIdentityValueType,
    EmptyOrInvalidIdentityValue,
    DuplicateIdentity,
    NamespaceConflict,
    ReadOnlyOrNonOwnedLayer,
    PrototypeOrProxyPrim,
    NonDefPrimSpec,
    NoMatchingPrims,
}

impl AdoptionConflictKind {
    fn tag(self) -> &'static str {
        match self {
            Self::InvalidSelector => "invalid_selector",
            Self::MissingIdentityProperty => "missing_identity_property",
            Self::InvalidIdentityValueType => "invalid_identity_value_type",
            Self::EmptyOrInvalidIdentityValue => "empty_or_invalid_identity_value",
            Self::DuplicateIdentity => "duplicate_identity",
            Self::NamespaceConflict => "namespace_conflict",
            Self::ReadOnlyOrNonOwnedLayer => "read_only_or_non_owned_layer",
            Self::PrototypeOrProxyPrim => "prototype_or_proxy_prim",
            Self::NonDefPrimSpec => "non_def_prim_spec",
            Self::NoMatchingPrims => "no_matching_prims",
        }
    }
}

/// Deterministic blocking conflict recorded during selective adoption preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdoptionConflict {
    pub conflict_id: String,
    pub kind: AdoptionConflictKind,
    pub layer: Option<String>,
    pub prim_path: Option<String>,
    pub property: Option<String>,
    pub summary: String,
    pub detail: String,
}

/// Immutable preview result produced without mutating any layer or file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectiveAdoptionPreview {
    pub matched_prims: Vec<MatchedAdoptionPrim>,
    pub conflicts: Vec<AdoptionConflict>,
    pub stability_warnings: Vec<String>,
    pub diagnostics: Vec<AdoptionDiagnostic>,
    pub to_enrich_count: u64,
    pub already_adopted_count: u64,
    pub untouched_generic_count: u64,
    pub matched_prim_set_hash: HashDigest,
    pub preview_hash: HashDigest,
}

/// Complete internal selective adoption plan shared between preview and apply.
pub(super) struct PlannedSelectiveAdoption {
    pub(super) opened_layers: Vec<(OwnedLayerTarget, Layer)>,
    pub(super) preview: SelectiveAdoptionPreview,
    pub(super) per_layer_custom_data_edits: Vec<Vec<(SdfPath, Dictionary)>>,
    pub(super) per_layer_expected_prims: Vec<Vec<ExpectedEnrichedPrim>>,
}

/// Evaluates user-approved selective adoption rules against an owned `.usda` closure
/// without writing any files.
pub fn preview_selective_adoption(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    spec: &SelectiveAdoptionSpec,
) -> Result<SelectiveAdoptionPreview, EnrichmentError> {
    let planned = plan_selective_adoption(owned_root, owned_layers, source_scope, spec)?;
    Ok(planned.preview)
}

/// Canonical shared planner invoked by both [`preview_selective_adoption`] and
/// [`crate::adoption::prepare_selective_adoption`] so validation and planning never diverge.
pub(super) fn plan_selective_adoption(
    owned_root: &Path,
    owned_layers: &[PathBuf],
    source_scope: &SourceDocumentScope,
    spec: &SelectiveAdoptionSpec,
) -> Result<PlannedSelectiveAdoption, EnrichmentError> {
    let stability_warnings = adoption_stability_warnings(&spec.identity_property);

    let compiled_selectors = match compile_selectors(&spec.selectors) {
        Ok(compiled) => compiled,
        Err(errors) => {
            let targets = validate_owned_layers(owned_root, owned_layers)?;
            let mut opened_layers = Vec::with_capacity(targets.len());
            for target in targets {
                let layer = open_owned_layer(&target)?;
                opened_layers.push((target, layer));
            }
            let conflicts: Vec<AdoptionConflict> = errors
                .into_iter()
                .map(|err| {
                    make_conflict(
                        AdoptionConflictKind::InvalidSelector,
                        None,
                        None,
                        None,
                        format!("Invalid adoption selector at index {}", err.selector_index),
                        err.reason,
                    )
                })
                .collect();
            let matched_prim_set_hash = compute_matched_prim_set_hash(&[]);
            let preview_hash = compute_preview_hash(spec, &matched_prim_set_hash, &conflicts);
            let layer_count = opened_layers.len();
            return Ok(PlannedSelectiveAdoption {
                opened_layers,
                preview: SelectiveAdoptionPreview {
                    matched_prims: Vec::new(),
                    conflicts,
                    stability_warnings,
                    diagnostics: Vec::new(),
                    to_enrich_count: 0,
                    already_adopted_count: 0,
                    untouched_generic_count: 0,
                    matched_prim_set_hash,
                    preview_hash,
                },
                per_layer_custom_data_edits: (0..layer_count).map(|_| Vec::new()).collect(),
                per_layer_expected_prims: (0..layer_count).map(|_| Vec::new()).collect(),
            });
        }
    };

    let inventory = build_closure_inventory(owned_root, owned_layers)?;
    let existing_nemeton_keys =
        collect_existing_nemeton_identities(&inventory.opened_layers, source_scope)?;

    let layer_count = inventory.opened_layers.len();
    let mut per_layer_custom_data_edits: Vec<Vec<(SdfPath, Dictionary)>> =
        (0..layer_count).map(|_| Vec::new()).collect();
    let mut per_layer_expected_prims: Vec<Vec<ExpectedEnrichedPrim>> =
        (0..layer_count).map(|_| Vec::new()).collect();

    let mut matched_prims: Vec<MatchedAdoptionPrim> = Vec::new();
    let mut conflicts: Vec<AdoptionConflict> = Vec::new();
    let mut diagnostics = inventory.diagnostics;
    let mut matched_seen_keys: BTreeMap<EntityKey, (String, String)> = BTreeMap::new();

    let mut to_enrich_count: u64 = 0;
    let mut already_adopted_count: u64 = 0;
    let mut untouched_generic_count: u64 = 0;

    if spec.role == EngineeringRole::Type && spec.type_id_property.is_some() {
        diagnostics.push(AdoptionDiagnostic {
            code: "type_id_property_ignored_for_type_role".to_owned(),
            severity: AdoptionDiagnosticSeverity::Info,
            layer: None,
            prim_path: None,
            message: "type_id_property is only evaluated when target role is 'instance' and was ignored for 'type' adoption."
                .to_owned(),
        });
    }

    for prim in &inventory.prims {
        let is_matched = compiled_selectors
            .iter()
            .any(|selector| selector.matches(&prim.prim_path, prim.type_name.as_deref()));

        if !is_matched {
            if matches!(prim.writability, PrimWritability::WritableOwned { .. })
                && !prim.already_adopted
            {
                untouched_generic_count += 1;
            }
            continue;
        }

        match &prim.writability {
            PrimWritability::ReadOnlyExternalReference { reason } => {
                conflicts.push(make_conflict(
                    AdoptionConflictKind::ReadOnlyOrNonOwnedLayer,
                    None,
                    Some(prim.prim_path.clone()),
                    None,
                    format!(
                        "Matched prim '{}' is not in an owned writable layer",
                        prim.prim_path
                    ),
                    reason.clone(),
                ));
                matched_prims.push(MatchedAdoptionPrim {
                    layer: None,
                    prim_path: prim.prim_path.clone(),
                    type_name: prim.type_name.clone(),
                    native_id: None,
                    scoped_entity_key: None,
                    display_name: None,
                    type_id: None,
                    status: PrimWriteStatus::Blocked,
                    status_detail: Some(reason.clone()),
                });
            }
            PrimWritability::ReadOnlyInstanceProxy { reason }
            | PrimWritability::ReadOnlyPrototypeOrClass { reason } => {
                conflicts.push(make_conflict(
                    AdoptionConflictKind::PrototypeOrProxyPrim,
                    None,
                    Some(prim.prim_path.clone()),
                    None,
                    format!(
                        "Matched prim '{}' is a prototype, class, or instance proxy",
                        prim.prim_path
                    ),
                    reason.clone(),
                ));
                matched_prims.push(MatchedAdoptionPrim {
                    layer: None,
                    prim_path: prim.prim_path.clone(),
                    type_name: prim.type_name.clone(),
                    native_id: None,
                    scoped_entity_key: None,
                    display_name: None,
                    type_id: None,
                    status: PrimWriteStatus::Blocked,
                    status_detail: Some(reason.clone()),
                });
            }
            PrimWritability::ReadOnlyNonDefSpec { layer, reason } => {
                conflicts.push(make_conflict(
                    AdoptionConflictKind::NonDefPrimSpec,
                    layer.clone(),
                    Some(prim.prim_path.clone()),
                    None,
                    format!("Matched prim '{}' is not a def prim spec", prim.prim_path),
                    reason.clone(),
                ));
                matched_prims.push(MatchedAdoptionPrim {
                    layer: layer.clone(),
                    prim_path: prim.prim_path.clone(),
                    type_name: prim.type_name.clone(),
                    native_id: None,
                    scoped_entity_key: None,
                    display_name: None,
                    type_id: None,
                    status: PrimWriteStatus::Blocked,
                    status_detail: Some(reason.clone()),
                });
            }
            PrimWritability::WritableOwned {
                layer_index,
                layer_rel_posix,
                authored_prim_path,
                stronger_owned_overs,
            } => {
                let (target, layer) = &inventory.opened_layers[*layer_index];
                let data = layer.data();
                let prim_str = authored_prim_path.as_str();

                if let Some((property_name, detail)) = detect_stronger_over_conflict(
                    &inventory.opened_layers,
                    stronger_owned_overs,
                    &spec.identity_property,
                )? {
                    conflicts.push(make_conflict(
                        AdoptionConflictKind::NamespaceConflict,
                        Some(layer_rel_posix.clone()),
                        Some(prim_str.to_owned()),
                        Some(property_name),
                        format!("Stronger owned layer overrides '{prim_str}'"),
                        detail.clone(),
                    ));
                    matched_prims.push(MatchedAdoptionPrim {
                        layer: Some(layer_rel_posix.clone()),
                        prim_path: prim_str.to_owned(),
                        type_name: prim.type_name.clone(),
                        native_id: None,
                        scoped_entity_key: None,
                        display_name: None,
                        type_id: None,
                        status: PrimWriteStatus::Blocked,
                        status_detail: Some(detail),
                    });
                    continue;
                }

                let native_id = match extract_identity_value(
                    target,
                    data,
                    authored_prim_path,
                    &spec.identity_property,
                )? {
                    Ok(value) => value,
                    Err((kind, property_label, detail)) => {
                        conflicts.push(make_conflict(
                            kind,
                            Some(layer_rel_posix.clone()),
                            Some(prim_str.to_owned()),
                            property_label,
                            format!("Cannot resolve identity for '{prim_str}'"),
                            detail.clone(),
                        ));
                        matched_prims.push(MatchedAdoptionPrim {
                            layer: Some(layer_rel_posix.clone()),
                            prim_path: prim_str.to_owned(),
                            type_name: prim.type_name.clone(),
                            native_id: None,
                            scoped_entity_key: None,
                            display_name: None,
                            type_id: None,
                            status: PrimWriteStatus::Blocked,
                            status_detail: Some(detail),
                        });
                        continue;
                    }
                };

                let eng_key = match EngineeringEntityKey::try_new(
                    source_scope.clone(),
                    GENERIC_ADOPTION_SOURCE_SYSTEM,
                    spec.role,
                    native_id.as_str(),
                ) {
                    Ok(key) => key,
                    Err(err) => {
                        let detail = format!("Identity value '{native_id}' is invalid: {err}");
                        conflicts.push(make_conflict(
                            AdoptionConflictKind::EmptyOrInvalidIdentityValue,
                            Some(layer_rel_posix.clone()),
                            Some(prim_str.to_owned()),
                            Some(property_source_label(&spec.identity_property)),
                            format!("Invalid identity value on '{prim_str}'"),
                            detail.clone(),
                        ));
                        matched_prims.push(MatchedAdoptionPrim {
                            layer: Some(layer_rel_posix.clone()),
                            prim_path: prim_str.to_owned(),
                            type_name: prim.type_name.clone(),
                            native_id: Some(native_id),
                            scoped_entity_key: None,
                            display_name: None,
                            type_id: None,
                            status: PrimWriteStatus::Blocked,
                            status_detail: Some(detail),
                        });
                        continue;
                    }
                };
                let entity_key = eng_key.to_entity_key();
                let current_origin = (layer_rel_posix.clone(), prim_str.to_owned());

                let duplicate_origin = existing_nemeton_keys
                    .get(&entity_key)
                    .and_then(|origins| origins.iter().find(|origin| *origin != &current_origin))
                    .or_else(|| matched_seen_keys.get(&entity_key));

                if let Some((first_layer, first_prim_path)) = duplicate_origin {
                    let detail = format!(
                        "Identity '{}' collides with already claimed prim '{first_prim_path}' in layer '{first_layer}'.",
                        entity_key.as_str()
                    );
                    conflicts.push(make_conflict(
                        AdoptionConflictKind::DuplicateIdentity,
                        Some(layer_rel_posix.clone()),
                        Some(prim_str.to_owned()),
                        Some(property_source_label(&spec.identity_property)),
                        format!("Duplicate engineering identity '{native_id}'"),
                        detail.clone(),
                    ));
                    matched_prims.push(MatchedAdoptionPrim {
                        layer: Some(layer_rel_posix.clone()),
                        prim_path: prim_str.to_owned(),
                        type_name: prim.type_name.clone(),
                        native_id: Some(native_id),
                        scoped_entity_key: Some(entity_key),
                        display_name: None,
                        type_id: None,
                        status: PrimWriteStatus::Blocked,
                        status_detail: Some(detail),
                    });
                    continue;
                }
                matched_seen_keys.insert(entity_key.clone(), current_origin);

                let display_name = extract_optional_property(
                    target,
                    data,
                    authored_prim_path,
                    spec.display_name_property.as_ref(),
                    "unqualified_display_name_property",
                    "display name",
                    &mut diagnostics,
                )?;

                let type_id = if spec.role == EngineeringRole::Instance {
                    let raw_type_id = extract_optional_property(
                        target,
                        data,
                        authored_prim_path,
                        spec.type_id_property.as_ref(),
                        "unqualified_type_id_property",
                        "type identifier",
                        &mut diagnostics,
                    )?;
                    match raw_type_id {
                        Some(candidate) => match EngineeringEntityKey::try_new(
                            source_scope.clone(),
                            GENERIC_ADOPTION_SOURCE_SYSTEM,
                            EngineeringRole::Type,
                            candidate.as_str(),
                        ) {
                            Ok(valid_type_key) => Some(valid_type_key.native_id().to_owned()),
                            Err(err) => {
                                diagnostics.push(AdoptionDiagnostic {
                                    code: "unqualified_type_id_property".to_owned(),
                                    severity: AdoptionDiagnosticSeverity::Warning,
                                    layer: Some(layer_rel_posix.clone()),
                                    prim_path: Some(prim_str.to_owned()),
                                    message: format!(
                                        "Optional type identifier '{candidate}' on '{prim_str}' is invalid: {err}"
                                    ),
                                });
                                None
                            }
                        },
                        None => None,
                    }
                } else {
                    None
                };

                let mut nemeton = Dictionary::new();
                nemeton.insert(
                    "id".to_owned(),
                    Value::String(eng_key.native_id().to_owned()),
                );
                nemeton.insert(
                    "source".to_owned(),
                    Value::String(GENERIC_ADOPTION_SOURCE_SYSTEM.to_owned()),
                );
                nemeton.insert(
                    "role".to_owned(),
                    Value::String(eng_key.role().as_str().to_owned()),
                );
                if let Some(name) = &display_name {
                    nemeton.insert("name".to_owned(), Value::String(name.clone()));
                }
                if let Some(verified_type_id) = &type_id {
                    nemeton.insert(
                        "type_id".to_owned(),
                        Value::String(verified_type_id.clone()),
                    );
                }

                let existing_custom_data = data
                    .try_field(authored_prim_path, FieldKey::CustomData.as_str())
                    .map_err(|err| EnrichmentError::LayerIo {
                        path: target.path.clone(),
                        message: format!("failed to read customData on {prim_str}: {err}"),
                    })?;

                match existing_custom_data.as_deref() {
                    None => {
                        let mut merged = Dictionary::new();
                        merged.insert(
                            NEMETON_CUSTOM_DATA_KEY.to_owned(),
                            Value::Dictionary(nemeton.clone()),
                        );
                        per_layer_custom_data_edits[*layer_index]
                            .push((authored_prim_path.clone(), merged));
                        per_layer_expected_prims[*layer_index].push(ExpectedEnrichedPrim {
                            prim_path: authored_prim_path.clone(),
                            expected_nemeton: nemeton,
                            expected_unrelated_custom_data: HashMap::new(),
                            expected_entity_key: entity_key.clone(),
                        });
                        to_enrich_count += 1;
                        matched_prims.push(MatchedAdoptionPrim {
                            layer: Some(layer_rel_posix.clone()),
                            prim_path: prim_str.to_owned(),
                            type_name: prim.type_name.clone(),
                            native_id: Some(native_id),
                            scoped_entity_key: Some(entity_key),
                            display_name,
                            type_id,
                            status: PrimWriteStatus::WillEnrich,
                            status_detail: None,
                        });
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
                                per_layer_custom_data_edits[*layer_index]
                                    .push((authored_prim_path.clone(), merged));
                                per_layer_expected_prims[*layer_index].push(ExpectedEnrichedPrim {
                                    prim_path: authored_prim_path.clone(),
                                    expected_nemeton: nemeton,
                                    expected_unrelated_custom_data: unrelated,
                                    expected_entity_key: entity_key.clone(),
                                });
                                to_enrich_count += 1;
                                matched_prims.push(MatchedAdoptionPrim {
                                    layer: Some(layer_rel_posix.clone()),
                                    prim_path: prim_str.to_owned(),
                                    type_name: prim.type_name.clone(),
                                    native_id: Some(native_id),
                                    scoped_entity_key: Some(entity_key),
                                    display_name,
                                    type_id,
                                    status: PrimWriteStatus::WillEnrich,
                                    status_detail: None,
                                });
                            }
                            Some(Value::Dictionary(existing_nemeton)) => {
                                if existing_nemeton == &nemeton {
                                    per_layer_expected_prims[*layer_index].push(
                                        ExpectedEnrichedPrim {
                                            prim_path: authored_prim_path.clone(),
                                            expected_nemeton: nemeton,
                                            expected_unrelated_custom_data: unrelated,
                                            expected_entity_key: entity_key.clone(),
                                        },
                                    );
                                    already_adopted_count += 1;
                                    matched_prims.push(MatchedAdoptionPrim {
                                        layer: Some(layer_rel_posix.clone()),
                                        prim_path: prim_str.to_owned(),
                                        type_name: prim.type_name.clone(),
                                        native_id: Some(native_id),
                                        scoped_entity_key: Some(entity_key),
                                        display_name,
                                        type_id,
                                        status: PrimWriteStatus::AlreadyAdopted,
                                        status_detail: Some(
                                            "Existing customData.nemeton matches computed adoption identity."
                                                .to_owned(),
                                        ),
                                    });
                                } else {
                                    let detail = "Existing customData.nemeton differs from computed identity and will not be overwritten.".to_owned();
                                    conflicts.push(make_conflict(
                                        AdoptionConflictKind::NamespaceConflict,
                                        Some(layer_rel_posix.clone()),
                                        Some(prim_str.to_owned()),
                                        Some(format!("customData.{NEMETON_CUSTOM_DATA_KEY}")),
                                        format!("Namespace conflict at '{prim_str}'"),
                                        detail.clone(),
                                    ));
                                    matched_prims.push(MatchedAdoptionPrim {
                                        layer: Some(layer_rel_posix.clone()),
                                        prim_path: prim_str.to_owned(),
                                        type_name: prim.type_name.clone(),
                                        native_id: Some(native_id),
                                        scoped_entity_key: Some(entity_key),
                                        display_name,
                                        type_id,
                                        status: PrimWriteStatus::Blocked,
                                        status_detail: Some(detail),
                                    });
                                }
                            }
                            Some(_) => {
                                let detail =
                                    "Existing customData.nemeton is not a dictionary.".to_owned();
                                conflicts.push(make_conflict(
                                    AdoptionConflictKind::NamespaceConflict,
                                    Some(layer_rel_posix.clone()),
                                    Some(prim_str.to_owned()),
                                    Some(format!("customData.{NEMETON_CUSTOM_DATA_KEY}")),
                                    format!("Non-dictionary customData.nemeton at '{prim_str}'"),
                                    detail.clone(),
                                ));
                                matched_prims.push(MatchedAdoptionPrim {
                                    layer: Some(layer_rel_posix.clone()),
                                    prim_path: prim_str.to_owned(),
                                    type_name: prim.type_name.clone(),
                                    native_id: Some(native_id),
                                    scoped_entity_key: Some(entity_key),
                                    display_name,
                                    type_id,
                                    status: PrimWriteStatus::Blocked,
                                    status_detail: Some(detail),
                                });
                            }
                        }
                    }
                    Some(_) => {
                        let detail = "Existing customData field is not a dictionary.".to_owned();
                        conflicts.push(make_conflict(
                            AdoptionConflictKind::NamespaceConflict,
                            Some(layer_rel_posix.clone()),
                            Some(prim_str.to_owned()),
                            Some("customData".to_owned()),
                            format!("Non-dictionary customData at '{prim_str}'"),
                            detail.clone(),
                        ));
                        matched_prims.push(MatchedAdoptionPrim {
                            layer: Some(layer_rel_posix.clone()),
                            prim_path: prim_str.to_owned(),
                            type_name: prim.type_name.clone(),
                            native_id: Some(native_id),
                            scoped_entity_key: Some(entity_key),
                            display_name,
                            type_id,
                            status: PrimWriteStatus::Blocked,
                            status_detail: Some(detail),
                        });
                    }
                }
            }
        }
    }

    if matched_prims.is_empty() {
        conflicts.push(make_conflict(
            AdoptionConflictKind::NoMatchingPrims,
            None,
            None,
            None,
            "No prims matched the provided selectors".to_owned(),
            "Adjust subtree_root, prim_pattern, or prim_type_filter so at least one existing writable prim matches.".to_owned(),
        ));
    }

    matched_prims.sort_by(|left, right| {
        left.layer
            .cmp(&right.layer)
            .then_with(|| left.prim_path.cmp(&right.prim_path))
    });
    conflicts.sort_by(|left, right| {
        left.layer
            .cmp(&right.layer)
            .then_with(|| left.prim_path.cmp(&right.prim_path))
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });

    let matched_prim_set_hash = compute_matched_prim_set_hash(&matched_prims);
    let preview_hash = compute_preview_hash(spec, &matched_prim_set_hash, &conflicts);

    Ok(PlannedSelectiveAdoption {
        opened_layers: inventory.opened_layers,
        preview: SelectiveAdoptionPreview {
            matched_prims,
            conflicts,
            stability_warnings,
            diagnostics,
            to_enrich_count,
            already_adopted_count,
            untouched_generic_count,
            matched_prim_set_hash,
            preview_hash,
        },
        per_layer_custom_data_edits,
        per_layer_expected_prims,
    })
}

/// Returns the canonical cross-revision stability warnings for `identity_property`.
#[must_use]
pub fn adoption_stability_warnings(identity_property: &AdoptionPropertySource) -> Vec<String> {
    let mut warnings = vec![GENERAL_STABILITY_WARNING.to_owned()];
    if *identity_property == AdoptionPropertySource::PrimName {
        warnings.push(PRIM_NAME_STABILITY_WARNING.to_owned());
    }
    warnings
}

fn detect_stronger_over_conflict(
    opened_layers: &[(OwnedLayerTarget, Layer)],
    stronger_owned_overs: &[(usize, SdfPath)],
    identity_property: &AdoptionPropertySource,
) -> Result<Option<(String, String)>, EnrichmentError> {
    for (over_layer_idx, over_prim_path) in stronger_owned_overs {
        let (over_target, over_layer) = &opened_layers[*over_layer_idx];
        let over_data = over_layer.data();

        let raw_custom_data = over_data
            .try_field(over_prim_path, FieldKey::CustomData.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: over_target.path.clone(),
                message: format!("failed to read customData on {over_prim_path}: {err}"),
            })?;
        match raw_custom_data.as_deref() {
            Some(Value::Dictionary(dict)) if dict.contains_key(NEMETON_CUSTOM_DATA_KEY) => {
                return Ok(Some((
                    format!("customData.{NEMETON_CUSTOM_DATA_KEY}"),
                    format!(
                        "Stronger owned over spec in layer '{}' already authors customData.{NEMETON_CUSTOM_DATA_KEY} on '{over_prim_path}' and would shadow enrichment on the weaker def layer.",
                        over_target.rel_posix
                    ),
                )));
            }
            Some(Value::Dictionary(_)) | None => {}
            Some(_) => {
                return Ok(Some((
                    "customData".to_owned(),
                    format!(
                        "Stronger owned over spec in layer '{}' authors non-dictionary customData on '{over_prim_path}'.",
                        over_target.rel_posix
                    ),
                )));
            }
        }

        if let AdoptionPropertySource::Attribute { name } = identity_property {
            let trimmed = name.trim();
            if !trimmed.is_empty()
                && let Ok(attr_path) = over_prim_path.append_property(trimmed)
                && over_data.spec_type(&attr_path) == Some(SpecType::Attribute)
                && over_data
                    .try_field(&attr_path, FieldKey::Default.as_str())
                    .map_err(|err| EnrichmentError::LayerIo {
                        path: over_target.path.clone(),
                        message: format!("failed to read default at {attr_path}: {err}"),
                    })?
                    .is_some()
            {
                return Ok(Some((
                    trimmed.to_owned(),
                    format!(
                        "Stronger owned over spec in layer '{}' overrides identity attribute '{trimmed}' on '{over_prim_path}'; resolve the layered override before selective adoption.",
                        over_target.rel_posix
                    ),
                )));
            }
        }
    }
    Ok(None)
}

fn collect_existing_nemeton_identities(
    opened_layers: &[(OwnedLayerTarget, Layer)],
    source_scope: &SourceDocumentScope,
) -> Result<BTreeMap<EntityKey, Vec<(String, String)>>, EnrichmentError> {
    let mut existing: BTreeMap<EntityKey, Vec<(String, String)>> = BTreeMap::new();

    for (target, layer) in opened_layers {
        let data = layer.data();
        let mut specs = data.spec_paths();
        specs.sort();

        for spec_path in specs {
            if data.spec_type(&spec_path) != Some(SpecType::Prim) {
                continue;
            }
            let raw_custom_data = data
                .try_field(&spec_path, FieldKey::CustomData.as_str())
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to read customData on {spec_path}: {err}"),
                })?;
            let Some(Value::Dictionary(custom_dict)) = raw_custom_data.as_deref() else {
                continue;
            };
            let Some(Value::Dictionary(nemeton)) = custom_dict.get(NEMETON_CUSTOM_DATA_KEY) else {
                continue;
            };
            let Some(id) = value_as_token_or_string(nemeton.get("id")) else {
                continue;
            };
            let Some(source) = value_as_token_or_string(nemeton.get("source")) else {
                continue;
            };
            let Some(role_text) = value_as_token_or_string(nemeton.get("role")) else {
                continue;
            };
            let Ok(role) = EngineeringRole::from_str(role_text) else {
                continue;
            };
            let Ok(eng_key) = EngineeringEntityKey::try_new(source_scope.clone(), source, role, id)
            else {
                continue;
            };
            existing
                .entry(eng_key.to_entity_key())
                .or_default()
                .push((target.rel_posix.clone(), spec_path.as_str().to_owned()));
        }
    }

    Ok(existing)
}

fn extract_identity_value(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    source: &AdoptionPropertySource,
) -> Result<Result<String, (AdoptionConflictKind, Option<String>, String)>, EnrichmentError> {
    match source {
        AdoptionPropertySource::PrimName => match prim_path.name() {
            Some(name) if !name.trim().is_empty() && !name.chars().any(char::is_control) => {
                Ok(Ok(name.to_owned()))
            }
            _ => Ok(Err((
                AdoptionConflictKind::EmptyOrInvalidIdentityValue,
                Some("prim_name".to_owned()),
                format!("Prim '{prim_path}' does not have a valid prim name."),
            ))),
        },
        AdoptionPropertySource::Attribute { name } => {
            let trimmed_name = name.trim();
            if trimmed_name.is_empty() {
                return Ok(Err((
                    AdoptionConflictKind::MissingIdentityProperty,
                    Some(name.clone()),
                    "Identity attribute name is empty.".to_owned(),
                )));
            }
            let Ok(attr_path) = prim_path.append_property(trimmed_name) else {
                return Ok(Err((
                    AdoptionConflictKind::MissingIdentityProperty,
                    Some(name.clone()),
                    format!(
                        "Identity attribute name '{name}' is not a valid USD property identifier."
                    ),
                )));
            };
            match read_authored_scalar_value(target, data, &attr_path, false)? {
                ScalarReadOutcome::Valid(val) => Ok(Ok(val)),
                ScalarReadOutcome::Missing => Ok(Err((
                    AdoptionConflictKind::MissingIdentityProperty,
                    Some(name.clone()),
                    format!(
                        "Prim '{prim_path}' is missing authored identity attribute '{name}' or has no default value."
                    ),
                ))),
                ScalarReadOutcome::UnsupportedType(kind) => Ok(Err((
                    AdoptionConflictKind::InvalidIdentityValueType,
                    Some(name.clone()),
                    format!(
                        "Attribute '{name}' on '{prim_path}' has unsupported value type '{kind}'; only string, token, or integer scalars are eligible."
                    ),
                ))),
                ScalarReadOutcome::EmptyOrControl => Ok(Err((
                    AdoptionConflictKind::EmptyOrInvalidIdentityValue,
                    Some(name.clone()),
                    format!(
                        "Attribute '{name}' on '{prim_path}' is empty, whitespace-only, or contains control characters."
                    ),
                ))),
            }
        }
    }
}

fn extract_optional_property(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
    source: Option<&AdoptionPropertySource>,
    diagnostic_code: &str,
    label: &str,
    diagnostics: &mut Vec<AdoptionDiagnostic>,
) -> Result<Option<String>, EnrichmentError> {
    let Some(source) = source else {
        return Ok(None);
    };
    match source {
        AdoptionPropertySource::PrimName => Ok(prim_path.name().map(str::to_owned)),
        AdoptionPropertySource::Attribute { name } => {
            let trimmed_name = name.trim();
            let Ok(attr_path) = prim_path.append_property(trimmed_name) else {
                diagnostics.push(AdoptionDiagnostic {
                    code: diagnostic_code.to_owned(),
                    severity: AdoptionDiagnosticSeverity::Warning,
                    layer: Some(target.rel_posix.clone()),
                    prim_path: Some(prim_path.as_str().to_owned()),
                    message: format!(
                        "Optional {label} attribute name '{name}' is not a valid USD property identifier."
                    ),
                });
                return Ok(None);
            };
            match read_authored_scalar_value(target, data, &attr_path, true)? {
                ScalarReadOutcome::Valid(value) => Ok(Some(value)),
                ScalarReadOutcome::Missing => {
                    diagnostics.push(AdoptionDiagnostic {
                        code: diagnostic_code.to_owned(),
                        severity: AdoptionDiagnosticSeverity::Warning,
                        layer: Some(target.rel_posix.clone()),
                        prim_path: Some(prim_path.as_str().to_owned()),
                        message: format!(
                            "Optional {label} attribute '{name}' is missing or has no default value on '{prim_path}'."
                        ),
                    });
                    Ok(None)
                }
                ScalarReadOutcome::UnsupportedType(kind) => {
                    diagnostics.push(AdoptionDiagnostic {
                        code: diagnostic_code.to_owned(),
                        severity: AdoptionDiagnosticSeverity::Warning,
                        layer: Some(target.rel_posix.clone()),
                        prim_path: Some(prim_path.as_str().to_owned()),
                        message: format!(
                            "Optional {label} attribute '{name}' on '{prim_path}' has unsupported value type '{kind}'."
                        ),
                    });
                    Ok(None)
                }
                ScalarReadOutcome::EmptyOrControl => {
                    diagnostics.push(AdoptionDiagnostic {
                        code: diagnostic_code.to_owned(),
                        severity: AdoptionDiagnosticSeverity::Warning,
                        layer: Some(target.rel_posix.clone()),
                        prim_path: Some(prim_path.as_str().to_owned()),
                        message: format!(
                            "Optional {label} attribute '{name}' on '{prim_path}' is empty or contains control characters."
                        ),
                    });
                    Ok(None)
                }
            }
        }
    }
}

fn property_source_label(source: &AdoptionPropertySource) -> String {
    match source {
        AdoptionPropertySource::Attribute { name } => name.clone(),
        AdoptionPropertySource::PrimName => "prim_name".to_owned(),
    }
}

fn make_conflict(
    kind: AdoptionConflictKind,
    layer: Option<String>,
    prim_path: Option<String>,
    property: Option<String>,
    summary: String,
    detail: String,
) -> AdoptionConflict {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CONFLICT_ID_DOMAIN);
    feed_str(&mut hasher, kind.tag());
    feed_opt_str(&mut hasher, layer.as_deref());
    feed_opt_str(&mut hasher, prim_path.as_deref());
    feed_opt_str(&mut hasher, property.as_deref());
    feed_str(&mut hasher, &summary);
    feed_str(&mut hasher, &detail);
    let digest = HashDigest::new(*hasher.finalize().as_bytes());
    let conflict_id = format!("conflict-{}", &digest.to_hex()[..16]);

    AdoptionConflict {
        conflict_id,
        kind,
        layer,
        prim_path,
        property,
        summary,
        detail,
    }
}

fn compute_matched_prim_set_hash(matched_prims: &[MatchedAdoptionPrim]) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MATCHED_PRIM_SET_DOMAIN);
    hasher.update(&(matched_prims.len() as u64).to_le_bytes());
    for prim in matched_prims {
        feed_opt_str(&mut hasher, prim.layer.as_deref());
        feed_str(&mut hasher, &prim.prim_path);
        feed_opt_str(&mut hasher, prim.native_id.as_deref());
        feed_opt_str(
            &mut hasher,
            prim.scoped_entity_key.as_ref().map(EntityKey::as_str),
        );
        feed_opt_str(&mut hasher, prim.display_name.as_deref());
        feed_opt_str(&mut hasher, prim.type_id.as_deref());
        feed_str(&mut hasher, prim.status.tag());
    }
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn compute_preview_hash(
    spec: &SelectiveAdoptionSpec,
    matched_prim_set_hash: &HashDigest,
    conflicts: &[AdoptionConflict],
) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PREVIEW_HASH_DOMAIN);
    hasher.update(&(spec.selectors.len() as u64).to_le_bytes());
    for selector in &spec.selectors {
        feed_str(&mut hasher, &selector.subtree_root);
        feed_str(&mut hasher, &selector.prim_pattern);
        feed_opt_str(&mut hasher, selector.prim_type_filter.as_deref());
    }
    feed_property_source(&mut hasher, &spec.identity_property);
    match &spec.display_name_property {
        Some(source) => {
            hasher.update(&[1]);
            feed_property_source(&mut hasher, source);
        }
        None => {
            hasher.update(&[0]);
        }
    }
    feed_str(&mut hasher, spec.role.as_str());
    match &spec.type_id_property {
        Some(source) => {
            hasher.update(&[1]);
            feed_property_source(&mut hasher, source);
        }
        None => {
            hasher.update(&[0]);
        }
    }
    hasher.update(matched_prim_set_hash.as_bytes());
    hasher.update(&(conflicts.len() as u64).to_le_bytes());
    for conflict in conflicts {
        feed_str(&mut hasher, &conflict.conflict_id);
        feed_str(&mut hasher, conflict.kind.tag());
    }
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn feed_property_source(hasher: &mut blake3::Hasher, source: &AdoptionPropertySource) {
    match source {
        AdoptionPropertySource::Attribute { name } => {
            feed_str(hasher, "attribute");
            feed_str(hasher, name);
        }
        AdoptionPropertySource::PrimName => {
            feed_str(hasher, "prim_name");
        }
    }
}

fn feed_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            feed_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn feed_str(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}
