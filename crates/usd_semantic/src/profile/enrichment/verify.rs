//! Post-export authored-field and composed-stage round-trip verification for
//! normalized and enriched owned `.usda` layers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use openusd::ar::DefaultResolver;
use openusd::gf::{self, f16};
use openusd::sdf::{
    AbstractData, ChildrenKey, Data, FieldKey, Path as SdfPath, SpecType, ValueTypeName,
};
use openusd::tf::Token;
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage};
use openusd::vt::{Dictionary, Value};
use usd_model::{EngineeringEntityKey, EngineeringRole, EntityKey, SourceDocumentScope};

use crate::profile::enrichment::confinement::{OwnedLayerTarget, open_owned_layer};
use crate::profile::enrichment::{EnrichmentError, NEMETON_CUSTOM_DATA_KEY};

pub(crate) enum CustomDataEdit {
    Set(Dictionary),
    Clear,
}

pub(crate) struct ExpectedEnrichedPrim {
    pub(crate) prim_path: SdfPath,
    pub(crate) expected_nemeton: Dictionary,
    pub(crate) expected_unrelated_custom_data: HashMap<String, Value>,
    pub(crate) expected_entity_key: EntityKey,
}

pub(crate) struct ExpectedRemovedNemetonPrim {
    pub(crate) prim_path: SdfPath,
    pub(crate) expected_unrelated_custom_data: HashMap<String, Value>,
}

pub(crate) struct LayerPlan {
    pub(crate) baseline_data: Option<Data>,
    pub(crate) expected_prim_children: BTreeMap<SdfPath, Vec<Token>>,
    pub(crate) planned_prim_children_edits: Vec<(SdfPath, Vec<Token>)>,
    pub(crate) planned_custom_data_edits: Vec<(SdfPath, CustomDataEdit)>,
    pub(crate) expected_prims: Vec<ExpectedEnrichedPrim>,
    pub(crate) expected_removed_prims: Vec<ExpectedRemovedNemetonPrim>,
}

impl LayerPlan {
    pub(crate) fn has_edits(&self) -> bool {
        !self.planned_prim_children_edits.is_empty() || !self.planned_custom_data_edits.is_empty()
    }
}

pub(crate) fn snapshot_existing_prim_children(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
) -> Result<BTreeMap<SdfPath, Vec<Token>>, EnrichmentError> {
    let mut expected: BTreeMap<SdfPath, Vec<Token>> = BTreeMap::new();
    for spec_path in data.spec_paths() {
        let raw_children = data
            .try_field(&spec_path, ChildrenKey::PrimChildren.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read primChildren at {spec_path}: {err}"),
            })?;
        if let Some(Value::TokenVec(tokens)) = raw_children.as_deref() {
            expected.insert(spec_path, tokens.clone());
        }
    }
    Ok(expected)
}

#[derive(Debug, Eq, PartialEq)]
struct ComposedPrimSummary {
    type_name: Option<String>,
    kind: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ComposedStageSnapshot {
    prims: BTreeMap<SdfPath, ComposedPrimSummary>,
    composition_errors: Vec<String>,
}

pub(super) fn capture_composed_stage_snapshot(
    owned_root: &Path,
    root_target: &OwnedLayerTarget,
) -> Result<ComposedStageSnapshot, EnrichmentError> {
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([owned_root]))
        .load(InitialLoadSet::LoadAll)
        .open(&root_target.path_str)
        .map_err(|err| EnrichmentError::RoundTripVerification {
            layer: root_target.rel_posix.clone(),
            reason: format!("baseline composed stage failed to open: {err}"),
        })?;
    snapshot_from_stage(&stage).map_err(|err| EnrichmentError::RoundTripVerification {
        layer: root_target.rel_posix.clone(),
        reason: format!("failed to traverse baseline composed stage: {err}"),
    })
}

pub(super) fn verify_composed_stage_round_trip(
    owned_root: &Path,
    root_target: &OwnedLayerTarget,
    baseline: &ComposedStageSnapshot,
) -> Result<(), EnrichmentError> {
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([owned_root]))
        .load(InitialLoadSet::LoadAll)
        .open(&root_target.path_str)
        .map_err(|err| EnrichmentError::RoundTripVerification {
            layer: root_target.rel_posix.clone(),
            reason: format!("reopened composed stage failed to open: {err}"),
        })?;
    let reopened =
        snapshot_from_stage(&stage).map_err(|err| EnrichmentError::RoundTripVerification {
            layer: root_target.rel_posix.clone(),
            reason: format!("failed to traverse reopened composed stage: {err}"),
        })?;
    if reopened.prims != baseline.prims {
        return Err(EnrichmentError::RoundTripVerification {
            layer: root_target.rel_posix.clone(),
            reason: "composed stage prim set, typeName, or kind changed after canonicalization"
                .to_owned(),
        });
    }
    if reopened.composition_errors != baseline.composition_errors {
        return Err(EnrichmentError::RoundTripVerification {
            layer: root_target.rel_posix.clone(),
            reason: "composed stage diagnostics changed after canonicalization".to_owned(),
        });
    }
    Ok(())
}

fn snapshot_from_stage(stage: &Stage) -> openusd::Result<ComposedStageSnapshot> {
    let mut paths: Vec<SdfPath> = Vec::new();
    stage.traverse(PrimPredicate::ALL, |path| {
        paths.push(path.clone());
    })?;

    let mut prims: BTreeMap<SdfPath, ComposedPrimSummary> = BTreeMap::new();
    for path in paths {
        let prim = stage.prim(&path)?;
        let type_name = prim.type_name()?.map(|token| token.as_str().to_owned());
        let kind = prim.kind()?.map(|token| token.as_str().to_owned());
        prims.insert(path, ComposedPrimSummary { type_name, kind });
    }

    let mut composition_errors: Vec<String> = stage
        .composition_errors()
        .into_iter()
        .map(|diag| diag.to_string())
        .collect();
    composition_errors.sort();

    Ok(ComposedStageSnapshot {
        prims,
        composition_errors,
    })
}

pub(super) fn verify_unedited_layer_identities(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    expected_prims: &[ExpectedEnrichedPrim],
    source_scope: &SourceDocumentScope,
    verified_keys: &mut BTreeSet<EntityKey>,
) -> Result<(), EnrichmentError> {
    for expected in expected_prims {
        let custom_data = data
            .try_field(&expected.prim_path, FieldKey::CustomData.as_str())
            .map_err(|err| EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!("failed to read customData on {}: {err}", expected.prim_path),
            })?;
        let Some(value) = custom_data.as_deref() else {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!("enriched prim {} missing customData", expected.prim_path),
            });
        };
        verify_enriched_custom_data(target, expected, value, source_scope, verified_keys)?;
    }
    Ok(())
}

pub(super) fn verify_layer_round_trip(
    target: &OwnedLayerTarget,
    plan: &LayerPlan,
    source_scope: &SourceDocumentScope,
    verified_keys: &mut BTreeSet<EntityKey>,
) -> Result<(), EnrichmentError> {
    let Some(baseline) = plan.baseline_data.as_ref() else {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: "missing pre-edit layer baseline snapshot for round-trip verification"
                .to_owned(),
        });
    };
    let reopened = open_owned_layer(target)?;
    let data = reopened.data();

    let baseline_paths = baseline.spec_paths();
    let reopened_paths = data.spec_paths();
    if reopened_paths != baseline_paths {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: "authored spec path set changed during canonicalization".to_owned(),
        });
    }

    let expected_enriched_map: HashMap<&SdfPath, &ExpectedEnrichedPrim> = plan
        .expected_prims
        .iter()
        .map(|item| (&item.prim_path, item))
        .collect();
    let expected_removed_map: HashMap<&SdfPath, &ExpectedRemovedNemetonPrim> = plan
        .expected_removed_prims
        .iter()
        .map(|item| (&item.prim_path, item))
        .collect();

    for path in &baseline_paths {
        let baseline_spec_type = baseline.spec_type(path);
        let reopened_spec_type = data.spec_type(path);
        if reopened_spec_type != baseline_spec_type {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "spec type at {path} changed from {baseline_spec_type:?} to {reopened_spec_type:?}"
                ),
            });
        }

        let baseline_fields: BTreeSet<String> = baseline
            .list_fields(path)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let reopened_fields: BTreeSet<String> = data
            .list_fields(path)
            .unwrap_or_default()
            .into_iter()
            .collect();

        let expected_enriched = expected_enriched_map.get(path).copied();
        let expected_removed = expected_removed_map.get(path).copied();

        for added_field in reopened_fields.difference(&baseline_fields) {
            let allowed_addition =
                added_field == FieldKey::CustomData.as_str() && expected_enriched.is_some();
            if !allowed_addition {
                return Err(EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!("unexpected new authored field '{added_field}' at {path}"),
                });
            }
        }

        for dropped_field in baseline_fields.difference(&reopened_fields) {
            let allowed_custom_data_removal = dropped_field == FieldKey::CustomData.as_str()
                && expected_removed
                    .is_some_and(|removed| removed.expected_unrelated_custom_data.is_empty());
            if allowed_custom_data_removal {
                continue;
            }
            let baseline_val = baseline.try_field(path, dropped_field).map_err(|err| {
                EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "failed to read baseline field '{dropped_field}' at {path}: {err}"
                    ),
                }
            })?;
            if !is_lossless_writer_omission(dropped_field, baseline_val.as_deref()) {
                return Err(EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!("authored field '{dropped_field}' was dropped at {path}"),
                });
            }
        }

        if let Some(expected) = expected_enriched
            && !reopened_fields.contains(FieldKey::CustomData.as_str())
        {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "enriched prim {} missing customData after export",
                    expected.prim_path
                ),
            });
        }

        if let Some(removed) = expected_removed {
            let has_custom_data = reopened_fields.contains(FieldKey::CustomData.as_str());
            if removed.expected_unrelated_custom_data.is_empty() && has_custom_data {
                return Err(EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "boundary-removed prim {} still contains customData after clearing nemeton",
                        removed.prim_path
                    ),
                });
            }
            if !removed.expected_unrelated_custom_data.is_empty() && !has_custom_data {
                return Err(EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "boundary-removed prim {} lost unrelated customData after export",
                        removed.prim_path
                    ),
                });
            }
        }

        for field_name in &reopened_fields {
            let reopened_val = data.field(path, field_name).map_err(|err| {
                EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "failed to read reopened field '{field_name}' at {path}: {err}"
                    ),
                }
            })?;

            if field_name == ChildrenKey::PrimChildren.as_str() {
                let Some(expected_tokens) = plan.expected_prim_children.get(path) else {
                    return Err(EnrichmentError::RoundTripVerification {
                        layer: target.rel_posix.clone(),
                        reason: format!("unexpected primChildren authored at {path}"),
                    });
                };
                match reopened_val.as_ref() {
                    Value::TokenVec(actual_tokens) if actual_tokens == expected_tokens => {}
                    _ => {
                        return Err(EnrichmentError::RoundTripVerification {
                            layer: target.rel_posix.clone(),
                            reason: format!(
                                "primChildren at {path} does not match expected canonical order"
                            ),
                        });
                    }
                }
                continue;
            }

            if field_name == FieldKey::CustomData.as_str() {
                if let Some(expected) = expected_enriched {
                    verify_enriched_custom_data(
                        target,
                        expected,
                        reopened_val.as_ref(),
                        source_scope,
                        verified_keys,
                    )?;
                    continue;
                }
                if let Some(removed) = expected_removed {
                    verify_removed_nemeton_custom_data(target, removed, reopened_val.as_ref())?;
                    continue;
                }
            }

            let baseline_val = baseline.field(path, field_name).map_err(|err| {
                EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "failed to read baseline field '{field_name}' at {path}: {err}"
                    ),
                }
            })?;

            verify_preserved_field(
                target,
                path,
                baseline_spec_type,
                field_name,
                baseline_val.as_ref(),
                reopened_val.as_ref(),
            )?;
        }
    }

    Ok(())
}

fn verify_enriched_custom_data(
    target: &OwnedLayerTarget,
    expected: &ExpectedEnrichedPrim,
    reopened_val: &Value,
    source_scope: &SourceDocumentScope,
    verified_keys: &mut BTreeSet<EntityKey>,
) -> Result<(), EnrichmentError> {
    let prim_str = expected.prim_path.as_str();
    let Value::Dictionary(dict) = reopened_val else {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("prim {prim_str} missing customData dictionary after export"),
        });
    };
    let Some(Value::Dictionary(nemeton)) = dict.get(NEMETON_CUSTOM_DATA_KEY) else {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} missing customData.{NEMETON_CUSTOM_DATA_KEY} after export"
            ),
        });
    };
    if !dicts_equal_strict(nemeton, &expected.expected_nemeton) {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} customData.{NEMETON_CUSTOM_DATA_KEY} does not match expected fields"
            ),
        });
    }

    let id_str = require_nemeton_string(target, prim_str, nemeton, "id")?;
    let source_str = require_nemeton_string(target, prim_str, nemeton, "source")?;
    let role_str = require_nemeton_string(target, prim_str, nemeton, "role")?;
    let role: EngineeringRole =
        role_str
            .parse()
            .map_err(|err| EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "prim {prim_str} customData.nemeton.role '{role_str}' failed to parse: {err}"
                ),
            })?;
    let eng_key = EngineeringEntityKey::try_new(source_scope.clone(), source_str, role, id_str)
        .map_err(|err| EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} customData.nemeton failed EngineeringEntityKey round-trip: {err}"
            ),
        })?;
    let entity_key = eng_key.to_entity_key();
    if entity_key != expected.expected_entity_key {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} round-tripped key '{}' differs from expected '{}'",
                entity_key.as_str(),
                expected.expected_entity_key.as_str()
            ),
        });
    }
    let Some(parsed) = EngineeringEntityKey::parse_entity_key(&entity_key) else {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} entity key '{}' failed parse_entity_key round-trip",
                entity_key.as_str()
            ),
        });
    };
    if parsed != eng_key {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} parsed EngineeringEntityKey fields differ from authored identity"
            ),
        });
    }
    if !verified_keys.insert(entity_key) {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("duplicate EngineeringEntityKey detected after export at {prim_str}"),
        });
    }

    if dict.len() != expected.expected_unrelated_custom_data.len() + 1 {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("prim {prim_str} customData key count changed unexpectedly"),
        });
    }
    for (key, expected_value) in &expected.expected_unrelated_custom_data {
        let Some(actual_value) = dict.get(key) else {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!("prim {prim_str} unrelated customData key '{key}' was dropped"),
            });
        };
        if !values_equal_strict(actual_value, expected_value) {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "prim {prim_str} unrelated customData key '{key}' was not preserved"
                ),
            });
        }
    }

    Ok(())
}

fn verify_removed_nemeton_custom_data(
    target: &OwnedLayerTarget,
    expected: &ExpectedRemovedNemetonPrim,
    reopened_val: &Value,
) -> Result<(), EnrichmentError> {
    let prim_str = expected.prim_path.as_str();
    let Value::Dictionary(dict) = reopened_val else {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("prim {prim_str} customData is not a dictionary after removal"),
        });
    };
    if dict.contains_key(NEMETON_CUSTOM_DATA_KEY) {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} still contains customData.{NEMETON_CUSTOM_DATA_KEY} after boundary removal"
            ),
        });
    }
    if dict.len() != expected.expected_unrelated_custom_data.len() {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!(
                "prim {prim_str} unrelated customData key count changed after boundary removal"
            ),
        });
    }
    for (key, expected_value) in &expected.expected_unrelated_custom_data {
        let Some(actual_value) = dict.get(key) else {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "prim {prim_str} unrelated customData key '{key}' was dropped during removal"
                ),
            });
        };
        if !values_equal_strict(actual_value, expected_value) {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "prim {prim_str} unrelated customData key '{key}' changed during removal"
                ),
            });
        }
    }
    Ok(())
}

fn verify_preserved_field(
    target: &OwnedLayerTarget,
    path: &SdfPath,
    spec_type: Option<SpecType>,
    field_name: &str,
    baseline: &Value,
    reopened: &Value,
) -> Result<(), EnrichmentError> {
    // TextWriter canonically sorts property declarations and variant set members
    // while keeping PropertyOrder / VariantSetNames / VariantSelection intact.
    if field_name == ChildrenKey::PropertyChildren.as_str()
        || field_name == ChildrenKey::VariantChildren.as_str()
    {
        if token_vecs_same_multiset(baseline, reopened) {
            return Ok(());
        }
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("child token set for '{field_name}' changed at {path}"),
        });
    }

    // TextWriter emits prim-level relocates sorted by source path (matching C++ SdfRelocatesMap).
    if spec_type == Some(SpecType::Prim)
        && field_name == FieldKey::Relocates.as_str()
        && prim_relocates_equivalent(baseline, reopened)
    {
        return Ok(());
    }

    // TextWriter normalizes attribute legacy type aliases to standard serialization spellings.
    if spec_type == Some(SpecType::Attribute)
        && field_name == FieldKey::TypeName.as_str()
        && attribute_type_names_equivalent(baseline, reopened)
    {
        return Ok(());
    }

    // TextWriter emits spline knots sorted by time.
    if field_name == FieldKey::Spline.as_str() && splines_equivalent(baseline, reopened) {
        return Ok(());
    }

    if !values_equal_strict(baseline, reopened) {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("authored field '{field_name}' at {path} changed during export"),
        });
    }
    Ok(())
}

fn is_lossless_writer_omission(field_name: &str, value: Option<&Value>) -> bool {
    // Intentionally do NOT whitelist FieldKey::PrimOrder or FieldKey::PropertyOrder:
    // TextWriter omits len <= 1 reorder statements, which silently drops active
    // PropertyOrder semantics (a 1-element reorder moves a property to the front
    // and an empty list suppresses schema/weaker-layer ordering) and breaks
    // PrimOrder idempotency across repeated canonicalization passes.
    match value {
        Some(Value::String(text))
            if text.is_empty()
                && (field_name == FieldKey::Comment.as_str()
                    || field_name == FieldKey::Documentation.as_str()) =>
        {
            true
        }
        Some(Value::Bool(false))
            if field_name == FieldKey::HasOwnedSubLayers.as_str()
                || field_name == FieldKey::Custom.as_str() =>
        {
            true
        }
        _ => false,
    }
}

fn token_vecs_same_multiset(baseline: &Value, reopened: &Value) -> bool {
    let (Value::TokenVec(left), Value::TokenVec(right)) = (baseline, reopened) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    let mut left_sorted: Vec<&str> = left.iter().map(Token::as_str).collect();
    let mut right_sorted: Vec<&str> = right.iter().map(Token::as_str).collect();
    left_sorted.sort_unstable();
    right_sorted.sort_unstable();
    left_sorted == right_sorted
}

fn prim_relocates_equivalent(baseline: &Value, reopened: &Value) -> bool {
    let (Value::Relocates(left), Value::Relocates(right)) = (baseline, reopened) else {
        return false;
    };
    let mut left_norm = left.clone();
    left_norm.sort_by(|a, b| a.0.cmp(&b.0));
    left_norm.dedup_by(|a, b| a.0 == b.0);
    let mut right_norm = right.clone();
    right_norm.sort_by(|a, b| a.0.cmp(&b.0));
    right_norm.dedup_by(|a, b| a.0 == b.0);
    left_norm == right_norm
}

fn attribute_type_names_equivalent(baseline: &Value, reopened: &Value) -> bool {
    let (Value::Token(left), Value::Token(right)) = (baseline, reopened) else {
        return false;
    };
    if left == right {
        return true;
    }
    ValueTypeName::from(left.clone()).serialization_name()
        == ValueTypeName::from(right.clone()).serialization_name()
}

fn splines_equivalent(baseline: &Value, reopened: &Value) -> bool {
    if values_equal_strict(baseline, reopened) {
        return true;
    }
    let (Value::Dictionary(left), Value::Dictionary(right)) = (baseline, reopened) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    for (key, left_val) in left {
        let Some(right_val) = right.get(key) else {
            return false;
        };
        if key == "knots" {
            let (Value::ValueVec(left_knots), Value::ValueVec(right_knots)) = (left_val, right_val)
            else {
                return false;
            };
            if left_knots.len() != right_knots.len() {
                return false;
            }
            let mut left_sorted: Vec<&Value> = left_knots.iter().collect();
            let mut right_sorted: Vec<&Value> = right_knots.iter().collect();
            left_sorted.sort_by(|a, b| spline_knot_time(a).total_cmp(&spline_knot_time(b)));
            right_sorted.sort_by(|a, b| spline_knot_time(a).total_cmp(&spline_knot_time(b)));
            if !left_sorted
                .iter()
                .zip(&right_sorted)
                .all(|(a, b)| values_equal_strict(a, b))
            {
                return false;
            }
        } else if !values_equal_strict(left_val, right_val) {
            return false;
        }
    }
    true
}

fn spline_knot_time(knot: &Value) -> f64 {
    match knot {
        Value::Dictionary(dict) => match dict.get("time") {
            Some(Value::Double(value)) => *value,
            Some(Value::Float(value)) => f64::from(*value),
            _ => 0.0,
        },
        _ => 0.0,
    }
}

fn values_equal_strict(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Value::Half(a), Value::Half(b)) => f16_equal(*a, *b),
        (Value::Float(a), Value::Float(b)) => f32_equal(*a, *b),
        (Value::Double(a), Value::Double(b)) => f64_equal(*a, *b),
        (Value::HalfVec(a), Value::HalfVec(b)) => slice_eq(a, b, |x, y| f16_equal(*x, *y)),
        (Value::FloatVec(a), Value::FloatVec(b)) => slice_eq(a, b, |x, y| f32_equal(*x, *y)),
        (Value::DoubleVec(a), Value::DoubleVec(b)) => slice_eq(a, b, |x, y| f64_equal(*x, *y)),
        (Value::Vec2h(a), Value::Vec2h(b)) => vec2h_eq(*a, *b),
        (Value::Vec2f(a), Value::Vec2f(b)) => vec2f_eq(*a, *b),
        (Value::Vec2d(a), Value::Vec2d(b)) => vec2d_eq(*a, *b),
        (Value::Vec2hVec(a), Value::Vec2hVec(b)) => slice_eq(a, b, |x, y| vec2h_eq(*x, *y)),
        (Value::Vec2fVec(a), Value::Vec2fVec(b)) => slice_eq(a, b, |x, y| vec2f_eq(*x, *y)),
        (Value::Vec2dVec(a), Value::Vec2dVec(b)) => slice_eq(a, b, |x, y| vec2d_eq(*x, *y)),
        (Value::Vec3h(a), Value::Vec3h(b)) => vec3h_eq(*a, *b),
        (Value::Vec3f(a), Value::Vec3f(b)) => vec3f_eq(*a, *b),
        (Value::Vec3d(a), Value::Vec3d(b)) => vec3d_eq(*a, *b),
        (Value::Vec3hVec(a), Value::Vec3hVec(b)) => slice_eq(a, b, |x, y| vec3h_eq(*x, *y)),
        (Value::Vec3fVec(a), Value::Vec3fVec(b)) => slice_eq(a, b, |x, y| vec3f_eq(*x, *y)),
        (Value::Vec3dVec(a), Value::Vec3dVec(b)) => slice_eq(a, b, |x, y| vec3d_eq(*x, *y)),
        (Value::Vec4h(a), Value::Vec4h(b)) => vec4h_eq(*a, *b),
        (Value::Vec4f(a), Value::Vec4f(b)) => vec4f_eq(*a, *b),
        (Value::Vec4d(a), Value::Vec4d(b)) => vec4d_eq(*a, *b),
        (Value::Vec4hVec(a), Value::Vec4hVec(b)) => slice_eq(a, b, |x, y| vec4h_eq(*x, *y)),
        (Value::Vec4fVec(a), Value::Vec4fVec(b)) => slice_eq(a, b, |x, y| vec4f_eq(*x, *y)),
        (Value::Vec4dVec(a), Value::Vec4dVec(b)) => slice_eq(a, b, |x, y| vec4d_eq(*x, *y)),
        (Value::Quath(a), Value::Quath(b)) => quath_eq(*a, *b),
        (Value::Quatf(a), Value::Quatf(b)) => quatf_eq(*a, *b),
        (Value::Quatd(a), Value::Quatd(b)) => quatd_eq(*a, *b),
        (Value::QuathVec(a), Value::QuathVec(b)) => slice_eq(a, b, |x, y| quath_eq(*x, *y)),
        (Value::QuatfVec(a), Value::QuatfVec(b)) => slice_eq(a, b, |x, y| quatf_eq(*x, *y)),
        (Value::QuatdVec(a), Value::QuatdVec(b)) => slice_eq(a, b, |x, y| quatd_eq(*x, *y)),
        (Value::Matrix2d(a), Value::Matrix2d(b)) => slice_eq(&a.0, &b.0, |x, y| f64_equal(*x, *y)),
        (Value::Matrix3d(a), Value::Matrix3d(b)) => slice_eq(&a.0, &b.0, |x, y| f64_equal(*x, *y)),
        (Value::Matrix4d(a), Value::Matrix4d(b)) => slice_eq(&a.0, &b.0, |x, y| f64_equal(*x, *y)),
        (Value::Matrix2dVec(a), Value::Matrix2dVec(b)) => {
            slice_eq(a, b, |x, y| slice_eq(&x.0, &y.0, |p, q| f64_equal(*p, *q)))
        }
        (Value::Matrix3dVec(a), Value::Matrix3dVec(b)) => {
            slice_eq(a, b, |x, y| slice_eq(&x.0, &y.0, |p, q| f64_equal(*p, *q)))
        }
        (Value::Matrix4dVec(a), Value::Matrix4dVec(b)) => {
            slice_eq(a, b, |x, y| slice_eq(&x.0, &y.0, |p, q| f64_equal(*p, *q)))
        }
        (Value::Dictionary(a), Value::Dictionary(b))
        | (Value::UnregisteredDictionary(a), Value::UnregisteredDictionary(b)) => {
            dicts_equal_strict(a, b)
        }
        (Value::ValueVec(a), Value::ValueVec(b)) => slice_eq(a, b, values_equal_strict),
        (Value::TimeSamples(a), Value::TimeSamples(b)) => slice_eq(a, b, |(t1, v1), (t2, v2)| {
            f64_equal(*t1, *t2) && values_equal_strict(v1, v2)
        }),
        _ => false,
    }
}

fn dicts_equal_strict(left: &Dictionary, right: &Dictionary) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().all(|(key, left_val)| {
        right
            .get(key)
            .is_some_and(|right_val| values_equal_strict(left_val, right_val))
    })
}

fn slice_eq<T>(left: &[T], right: &[T], eq: impl Fn(&T, &T) -> bool) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| eq(a, b))
}

fn f16_equal(a: f16, b: f16) -> bool {
    (a.is_nan() && b.is_nan()) || a == b
}

fn f32_equal(a: f32, b: f32) -> bool {
    (a.is_nan() && b.is_nan()) || a == b
}

fn f64_equal(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || a == b
}

fn vec2h_eq(a: gf::Vec2h, b: gf::Vec2h) -> bool {
    f16_equal(a.x, b.x) && f16_equal(a.y, b.y)
}

fn vec2f_eq(a: gf::Vec2f, b: gf::Vec2f) -> bool {
    f32_equal(a.x, b.x) && f32_equal(a.y, b.y)
}

fn vec2d_eq(a: gf::Vec2d, b: gf::Vec2d) -> bool {
    f64_equal(a.x, b.x) && f64_equal(a.y, b.y)
}

fn vec3h_eq(a: gf::Vec3h, b: gf::Vec3h) -> bool {
    f16_equal(a.x, b.x) && f16_equal(a.y, b.y) && f16_equal(a.z, b.z)
}

fn vec3f_eq(a: gf::Vec3f, b: gf::Vec3f) -> bool {
    f32_equal(a.x, b.x) && f32_equal(a.y, b.y) && f32_equal(a.z, b.z)
}

fn vec3d_eq(a: gf::Vec3d, b: gf::Vec3d) -> bool {
    f64_equal(a.x, b.x) && f64_equal(a.y, b.y) && f64_equal(a.z, b.z)
}

fn vec4h_eq(a: gf::Vec4h, b: gf::Vec4h) -> bool {
    f16_equal(a.x, b.x) && f16_equal(a.y, b.y) && f16_equal(a.z, b.z) && f16_equal(a.w, b.w)
}

fn vec4f_eq(a: gf::Vec4f, b: gf::Vec4f) -> bool {
    f32_equal(a.x, b.x) && f32_equal(a.y, b.y) && f32_equal(a.z, b.z) && f32_equal(a.w, b.w)
}

fn vec4d_eq(a: gf::Vec4d, b: gf::Vec4d) -> bool {
    f64_equal(a.x, b.x) && f64_equal(a.y, b.y) && f64_equal(a.z, b.z) && f64_equal(a.w, b.w)
}

fn quath_eq(a: gf::Quath, b: gf::Quath) -> bool {
    f16_equal(a.w, b.w) && f16_equal(a.x, b.x) && f16_equal(a.y, b.y) && f16_equal(a.z, b.z)
}

fn quatf_eq(a: gf::Quatf, b: gf::Quatf) -> bool {
    f32_equal(a.w, b.w) && f32_equal(a.x, b.x) && f32_equal(a.y, b.y) && f32_equal(a.z, b.z)
}

fn quatd_eq(a: gf::Quatd, b: gf::Quatd) -> bool {
    f64_equal(a.w, b.w) && f64_equal(a.x, b.x) && f64_equal(a.y, b.y) && f64_equal(a.z, b.z)
}

fn require_nemeton_string<'a>(
    target: &OwnedLayerTarget,
    prim_str: &str,
    nemeton: &'a Dictionary,
    key: &str,
) -> Result<&'a str, EnrichmentError> {
    match nemeton.get(key) {
        Some(Value::String(text)) => Ok(text.as_str()),
        _ => Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: format!("prim {prim_str} customData.nemeton.{key} missing or not a string"),
        }),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/profile_verification_tests.rs"]
mod tests;
