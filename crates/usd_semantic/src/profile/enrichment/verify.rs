//! Post-export round-trip verification for enriched owned `.usda` layers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::iter;

use openusd::sdf::{AbstractData, ChildrenKey, FieldKey, Path as SdfPath, SpecType};
use openusd::vt::{Dictionary, Value};
use usd_model::{EngineeringEntityKey, EngineeringRole, EntityKey, SourceDocumentScope};

use crate::profile::enrichment::confinement::{OwnedLayerTarget, open_owned_layer};
use crate::profile::enrichment::{EnrichmentError, NEMETON_CUSTOM_DATA_KEY};

pub(super) struct ExpectedEnrichedPrim {
    pub(super) prim_path: SdfPath,
    pub(super) expected_nemeton: Dictionary,
    pub(super) expected_unrelated_custom_data: HashMap<String, Value>,
    pub(super) expected_entity_key: EntityKey,
}

pub(super) struct LayerPlan {
    pub(super) baseline_prim_paths: BTreeSet<String>,
    pub(super) baseline_prim_children: BTreeMap<String, Vec<String>>,
    pub(super) planned_edits: Vec<(SdfPath, Dictionary)>,
    pub(super) expected_prims: Vec<ExpectedEnrichedPrim>,
}

pub(super) fn collect_prim_children_order(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_paths: &[SdfPath],
) -> Result<BTreeMap<String, Vec<String>>, EnrichmentError> {
    let mut order: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let parents = iter::once(SdfPath::abs_root()).chain(prim_paths.iter().cloned());
    for parent in parents {
        let Some(value) = data
            .try_field(&parent, ChildrenKey::PrimChildren.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read primChildren at {parent}: {err}"),
            })?
        else {
            continue;
        };
        if let Value::TokenVec(tokens) = value.as_ref() {
            let names: Vec<String> = tokens
                .iter()
                .map(|token| token.as_str().to_owned())
                .collect();
            order.insert(parent.as_str().to_owned(), names);
        }
    }
    Ok(order)
}

pub(super) fn verify_layer_round_trip(
    target: &OwnedLayerTarget,
    plan: &LayerPlan,
    source_scope: &SourceDocumentScope,
    verified_keys: &mut BTreeSet<EntityKey>,
) -> Result<(), EnrichmentError> {
    let reopened = open_owned_layer(target)?;
    let data = reopened.data();

    let mut reopened_prims: Vec<SdfPath> = data
        .spec_paths()
        .into_iter()
        .filter(|path| data.spec_type(path) == Some(SpecType::Prim))
        .collect();
    reopened_prims.sort();

    let reopened_prim_set: BTreeSet<String> = reopened_prims
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    if reopened_prim_set != plan.baseline_prim_paths {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: "authored prim path set changed during enrichment".to_owned(),
        });
    }

    let reopened_children = collect_prim_children_order(target, data, &reopened_prims)?;
    if reopened_children != plan.baseline_prim_children {
        return Err(EnrichmentError::RoundTripVerification {
            layer: target.rel_posix.clone(),
            reason: "primChildren order changed during enrichment".to_owned(),
        });
    }

    for expected in &plan.expected_prims {
        let prim_str = expected.prim_path.as_str();
        let custom_data = data
            .try_field(&expected.prim_path, FieldKey::CustomData.as_str())
            .map_err(|err| EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!("failed to read customData on {prim_str}: {err}"),
            })?;
        let Some(Value::Dictionary(dict)) = custom_data.as_deref() else {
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
        if nemeton != &expected.expected_nemeton {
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
        let role: EngineeringRole = role_str.parse().map_err(|err| {
            EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!(
                    "prim {prim_str} customData.nemeton.role '{role_str}' failed to parse: {err}"
                ),
            }
        })?;
        let eng_key =
            EngineeringEntityKey::try_new(source_scope.clone(), source_str, role, id_str).map_err(
                |err| EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "prim {prim_str} customData.nemeton failed EngineeringEntityKey round-trip: {err}"
                    ),
                },
            )?;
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
                reason: format!(
                    "duplicate EngineeringEntityKey detected after export at {prim_str}"
                ),
            });
        }

        if dict.len() != expected.expected_unrelated_custom_data.len() + 1 {
            return Err(EnrichmentError::RoundTripVerification {
                layer: target.rel_posix.clone(),
                reason: format!("prim {prim_str} customData key count changed unexpectedly"),
            });
        }
        for (key, expected_value) in &expected.expected_unrelated_custom_data {
            if dict.get(key) != Some(expected_value) {
                return Err(EnrichmentError::RoundTripVerification {
                    layer: target.rel_posix.clone(),
                    reason: format!(
                        "prim {prim_str} unrelated customData key '{key}' was not preserved"
                    ),
                });
            }
        }
    }

    Ok(())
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
