//! Deterministic per-layer authored `primChildren` normalization with fail-closed
//! structural validation and explicit semantics-preserving eligibility checks.

use std::collections::{BTreeMap, BTreeSet};

use openusd::sdf::{AbstractData, ChildrenKey, FieldKey, Path as SdfPath, SpecType, Specifier};
use openusd::tf::Token;
use openusd::vt::Value;

use crate::profile::enrichment::EnrichmentError;
use crate::profile::enrichment::confinement::OwnedLayerTarget;
use crate::profile::enrichment::plan::{
    has_ancestor_in_set, is_excluded_prim, read_prim_specifier, value_as_token_or_string,
};
use crate::profile::schema::EngineeringProfile;

/// Summary of one parent spec whose authored `primChildren` list was
/// deterministically reordered into UTF-8 byte/lexical order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizedParentRecord {
    pub layer: String,
    pub parent_path: String,
    pub before_children: Vec<String>,
    pub after_children: Vec<String>,
}

/// Reason why an authored parent spec with multiple direct `primChildren` was
/// intentionally left in its original declaration order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NormalizationSkipReason {
    ExplicitPrimOrder,
    ParentHasCompositionArcs,
    NonDefParentSpecifier,
    NonDefChildSpecifier,
    InsideClassSubtree,
    ExcludedByProfile,
    UncertainParentSemantics,
    VariantSpec,
    DisabledByProfile,
}

/// Diagnostic recording a parent spec whose authored `primChildren` order was
/// preserved untouched because deterministic sibling sorting was disabled or
/// could not be proven semantics-preserving.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizationDiagnostic {
    pub layer: String,
    pub parent_path: String,
    pub reason: NormalizationSkipReason,
    pub detail: String,
}

pub(super) struct LayerNormalizationPlan {
    pub(super) planned_prim_children_edits: Vec<(SdfPath, Vec<Token>)>,
    pub(super) expected_prim_children: BTreeMap<SdfPath, Vec<Token>>,
    pub(super) normalized_parents: Vec<NormalizedParentRecord>,
    pub(super) normalization_diagnostics: Vec<NormalizationDiagnostic>,
}

const PRIM_COMPOSITION_FIELDS: &[(FieldKey, &str)] = &[
    (FieldKey::References, "references"),
    (FieldKey::Payload, "payload"),
    (FieldKey::InheritPaths, "inherits"),
    (FieldKey::Specializes, "specializes"),
    (FieldKey::Relocates, "relocates"),
    (FieldKey::VariantSetNames, "variantSets"),
    (FieldKey::VariantSelection, "variants"),
    (FieldKey::Clips, "clips"),
    (FieldKey::ClipSets, "clipSets"),
];

pub(super) struct NormalizationContext<'a> {
    pub(super) profile: &'a EngineeringProfile,
    pub(super) permit_safe_sibling_sort: bool,
    pub(super) class_subtrees: &'a BTreeSet<SdfPath>,
    pub(super) prototype_prefixes: &'a BTreeSet<SdfPath>,
}

pub(super) fn plan_layer_normalization(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    all_specs: &[SdfPath],
    context: &NormalizationContext<'_>,
) -> Result<LayerNormalizationPlan, EnrichmentError> {
    let direct_prim_children = collect_direct_prim_children(target, data, all_specs)?;

    let mut planned_prim_children_edits: Vec<(SdfPath, Vec<Token>)> = Vec::new();
    let mut expected_prim_children: BTreeMap<SdfPath, Vec<Token>> = BTreeMap::new();
    let mut normalized_parents: Vec<NormalizedParentRecord> = Vec::new();
    let mut normalization_diagnostics: Vec<NormalizationDiagnostic> = Vec::new();

    for spec_path in all_specs {
        let Some(spec_type) = data.spec_type(spec_path) else {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: spec_path.as_str().to_owned(),
                reason: "spec listed in spec_paths() has no spec_type".to_owned(),
            });
        };

        if !matches!(
            spec_type,
            SpecType::PseudoRoot | SpecType::Prim | SpecType::Variant
        ) {
            if data.has_field(spec_path, ChildrenKey::PrimChildren.as_str()) {
                return Err(EnrichmentError::InvalidLayerStructure {
                    layer: target.rel_posix.clone(),
                    parent_path: spec_path.as_str().to_owned(),
                    reason: format!("non-parent spec type {spec_type:?} authors primChildren"),
                });
            }
            continue;
        }

        let raw_children = data
            .try_field(spec_path, ChildrenKey::PrimChildren.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read primChildren at {spec_path}: {err}"),
            })?;
        let authored_direct = direct_prim_children.get(spec_path);

        let Some(raw_children) = raw_children else {
            if let Some(missing) = authored_direct.filter(|names| !names.is_empty()) {
                let first = missing.iter().next().map(String::as_str).unwrap_or("");
                return Err(EnrichmentError::InvalidLayerStructure {
                    layer: target.rel_posix.clone(),
                    parent_path: spec_path.as_str().to_owned(),
                    reason: format!(
                        "parent has authored child prim(s) such as '{first}' but no primChildren list"
                    ),
                });
            }
            continue;
        };

        let Value::TokenVec(tokens) = raw_children.as_ref() else {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: spec_path.as_str().to_owned(),
                reason: "primChildren field is not a token array".to_owned(),
            });
        };

        let child_paths =
            validate_prim_children_list(target, data, spec_path, tokens, authored_direct)?;

        if tokens.len() <= 1 {
            expected_prim_children.insert(spec_path.clone(), tokens.clone());
            continue;
        }

        if let Some((reason, detail)) =
            evaluate_sort_eligibility(target, data, spec_path, spec_type, &child_paths, context)?
        {
            normalization_diagnostics.push(NormalizationDiagnostic {
                layer: target.rel_posix.clone(),
                parent_path: spec_path.as_str().to_owned(),
                reason,
                detail,
            });
            expected_prim_children.insert(spec_path.clone(), tokens.clone());
            continue;
        }

        let mut sorted = tokens.clone();
        sorted.sort_by(|left, right| left.as_str().cmp(right.as_str()));

        if sorted != *tokens {
            let before_children: Vec<String> = tokens
                .iter()
                .map(|token| token.as_str().to_owned())
                .collect();
            let after_children: Vec<String> = sorted
                .iter()
                .map(|token| token.as_str().to_owned())
                .collect();
            normalized_parents.push(NormalizedParentRecord {
                layer: target.rel_posix.clone(),
                parent_path: spec_path.as_str().to_owned(),
                before_children,
                after_children,
            });
            planned_prim_children_edits.push((spec_path.clone(), sorted.clone()));
        }
        expected_prim_children.insert(spec_path.clone(), sorted);
    }

    Ok(LayerNormalizationPlan {
        planned_prim_children_edits,
        expected_prim_children,
        normalized_parents,
        normalization_diagnostics,
    })
}

fn collect_direct_prim_children(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    all_specs: &[SdfPath],
) -> Result<BTreeMap<SdfPath, BTreeSet<String>>, EnrichmentError> {
    let mut by_parent: BTreeMap<SdfPath, BTreeSet<String>> = BTreeMap::new();
    for spec_path in all_specs {
        if data.spec_type(spec_path) != Some(SpecType::Prim) {
            continue;
        }
        let Some(parent) = spec_path.parent() else {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: spec_path.as_str().to_owned(),
                reason: "authored prim spec has no parent path".to_owned(),
            });
        };
        let Some(name) = spec_path.name() else {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent.as_str().to_owned(),
                reason: format!("authored prim spec '{spec_path}' has no prim name"),
            });
        };
        if !matches!(
            data.spec_type(&parent),
            Some(SpecType::PseudoRoot | SpecType::Prim | SpecType::Variant)
        ) {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent.as_str().to_owned(),
                reason: format!(
                    "authored prim spec '{spec_path}' has missing or non-parent spec at '{parent}'"
                ),
            });
        }
        by_parent.entry(parent).or_default().insert(name.to_owned());
    }
    Ok(by_parent)
}

fn validate_prim_children_list(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    parent_path: &SdfPath,
    tokens: &[Token],
    authored_direct: Option<&BTreeSet<String>>,
) -> Result<Vec<SdfPath>, EnrichmentError> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut child_paths: Vec<SdfPath> = Vec::with_capacity(tokens.len());

    for token in tokens {
        let name = token.as_str();
        if name.is_empty() {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent_path.as_str().to_owned(),
                reason: "primChildren contains an empty child name".to_owned(),
            });
        }
        let child_path = parent_path.append_child(name).map_err(|err| {
            EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent_path.as_str().to_owned(),
                reason: format!("primChildren contains invalid child name '{name}': {err}"),
            }
        })?;
        if !seen.insert(name.to_owned()) {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent_path.as_str().to_owned(),
                reason: format!("primChildren contains duplicate child name '{name}'"),
            });
        }
        if data.spec_type(&child_path) != Some(SpecType::Prim) {
            return Err(EnrichmentError::InvalidLayerStructure {
                layer: target.rel_posix.clone(),
                parent_path: parent_path.as_str().to_owned(),
                reason: format!(
                    "primChildren references '{name}' whose spec '{child_path}' is missing or not a Prim"
                ),
            });
        }
        child_paths.push(child_path);
    }

    let empty = BTreeSet::new();
    let expected = authored_direct.unwrap_or(&empty);
    if &seen != expected {
        let missing: Vec<&str> = expected.difference(&seen).map(String::as_str).collect();
        return Err(EnrichmentError::InvalidLayerStructure {
            layer: target.rel_posix.clone(),
            parent_path: parent_path.as_str().to_owned(),
            reason: format!(
                "primChildren omits direct authored child prim spec(s): {}",
                missing.join(", ")
            ),
        });
    }

    Ok(child_paths)
}

fn evaluate_sort_eligibility(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    parent_path: &SdfPath,
    spec_type: SpecType,
    child_paths: &[SdfPath],
    context: &NormalizationContext<'_>,
) -> Result<Option<(NormalizationSkipReason, String)>, EnrichmentError> {
    if !context.permit_safe_sibling_sort {
        return Ok(Some((
            NormalizationSkipReason::DisabledByProfile,
            "profile disables safe sibling sorting".to_owned(),
        )));
    }

    match spec_type {
        SpecType::Variant => Ok(Some((
            NormalizationSkipReason::VariantSpec,
            "variant body preserves authored prim declaration order".to_owned(),
        ))),
        SpecType::PseudoRoot => {
            if has_authored_field(target, data, parent_path, FieldKey::PrimOrder.as_str())? {
                return Ok(Some((
                    NormalizationSkipReason::ExplicitPrimOrder,
                    "layer pseudo-root authors explicit primOrder (reorder rootPrims)".to_owned(),
                )));
            }
            for (field, label) in [
                (FieldKey::SubLayers, "subLayers"),
                (FieldKey::LayerRelocates, "layerRelocates"),
            ] {
                if has_non_empty_field(target, data, parent_path, field.as_str())? {
                    return Ok(Some((
                        NormalizationSkipReason::ParentHasCompositionArcs,
                        format!("layer pseudo-root authors non-empty {label}"),
                    )));
                }
            }
            check_direct_children_def(target, data, child_paths)
        }
        SpecType::Prim => {
            if parent_path.has_variant_selection() {
                return Ok(Some((
                    NormalizationSkipReason::VariantSpec,
                    "prim inside a variant body preserves authored declaration order".to_owned(),
                )));
            }
            let parent_spec = read_prim_specifier(target, data, parent_path)?;
            if parent_spec != Some(Specifier::Def) {
                return Ok(Some((
                    NormalizationSkipReason::NonDefParentSpecifier,
                    format!("parent specifier is {parent_spec:?}, not Def"),
                )));
            }
            if has_ancestor_in_set(parent_path, context.class_subtrees) {
                return Ok(Some((
                    NormalizationSkipReason::InsideClassSubtree,
                    "parent resides inside an abstract class subtree".to_owned(),
                )));
            }
            if is_excluded_prim(parent_path, context.profile, context.prototype_prefixes) {
                return Ok(Some((
                    NormalizationSkipReason::ExcludedByProfile,
                    "parent is excluded by profile path or prototype rules".to_owned(),
                )));
            }
            if has_authored_field(target, data, parent_path, FieldKey::PrimOrder.as_str())? {
                return Ok(Some((
                    NormalizationSkipReason::ExplicitPrimOrder,
                    "parent authors explicit primOrder (reorder nameChildren)".to_owned(),
                )));
            }

            if let Some(arc_label) = find_prim_composition_arc(target, data, parent_path)? {
                return Ok(Some((
                    NormalizationSkipReason::ParentHasCompositionArcs,
                    format!("parent authors composition/instancing opinion '{arc_label}'"),
                )));
            }

            if has_non_empty_field(target, data, parent_path, FieldKey::ApiSchemas.as_str())? {
                return Ok(Some((
                    NormalizationSkipReason::UncertainParentSemantics,
                    "parent authors non-empty apiSchemas".to_owned(),
                )));
            }

            let type_name = data
                .try_field(parent_path, FieldKey::TypeName.as_str())
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to read typeName on {parent_path}: {err}"),
                })?;
            if let Some(value) = type_name.as_deref() {
                match value_as_token_or_string(Some(value)) {
                    Some("" | "Xform" | "Scope") => {}
                    Some(other) => {
                        return Ok(Some((
                            NormalizationSkipReason::UncertainParentSemantics,
                            format!(
                                "parent typeName '{other}' may assign order-sensitive semantics to children"
                            ),
                        )));
                    }
                    None => {
                        return Ok(Some((
                            NormalizationSkipReason::UncertainParentSemantics,
                            "parent typeName has non-token authored value".to_owned(),
                        )));
                    }
                }
            }

            check_direct_children_def(target, data, child_paths)
        }
        other => Ok(Some((
            NormalizationSkipReason::UncertainParentSemantics,
            format!("unsupported parent spec type {other:?}"),
        ))),
    }
}

fn check_direct_children_def(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    child_paths: &[SdfPath],
) -> Result<Option<(NormalizationSkipReason, String)>, EnrichmentError> {
    for child_path in child_paths {
        let specifier = read_prim_specifier(target, data, child_path)?;
        if specifier != Some(Specifier::Def) {
            return Ok(Some((
                NormalizationSkipReason::NonDefChildSpecifier,
                format!("direct child '{child_path}' has specifier {specifier:?}, not Def"),
            )));
        }
    }
    Ok(None)
}

fn find_prim_composition_arc(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    parent_path: &SdfPath,
) -> Result<Option<&'static str>, EnrichmentError> {
    for &(field, label) in PRIM_COMPOSITION_FIELDS {
        if has_non_empty_field(target, data, parent_path, field.as_str())? {
            return Ok(Some(label));
        }
    }
    if has_non_empty_field(
        target,
        data,
        parent_path,
        ChildrenKey::VariantSetChildren.as_str(),
    )? {
        return Ok(Some("variantSetChildren"));
    }
    let instanceable = data
        .try_field(parent_path, FieldKey::Instanceable.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read instanceable on {parent_path}: {err}"),
        })?;
    if matches!(instanceable.as_deref(), Some(Value::Bool(true))) {
        return Ok(Some("instanceable"));
    }
    Ok(None)
}

fn has_authored_field(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    path: &SdfPath,
    field: &str,
) -> Result<bool, EnrichmentError> {
    let value = data
        .try_field(path, field)
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read field '{field}' on {path}: {err}"),
        })?;
    Ok(value.is_some())
}

fn has_non_empty_field(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    path: &SdfPath,
    field: &str,
) -> Result<bool, EnrichmentError> {
    let value = data
        .try_field(path, field)
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read field '{field}' on {path}: {err}"),
        })?;
    Ok(value.as_deref().is_some_and(is_non_empty_opinion))
}

fn is_non_empty_opinion(value: &Value) -> bool {
    match value {
        Value::None | Value::ValueBlock => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Token(token) => !token.is_empty(),
        Value::StringVec(items) => !items.is_empty(),
        Value::TokenVec(items) => !items.is_empty(),
        Value::PathVec(items) => !items.is_empty(),
        Value::Relocates(pairs) => !pairs.is_empty(),
        Value::Dictionary(dict) => !dict.is_empty(),
        Value::VariantSelectionMap(map) => !map.is_empty(),
        Value::TokenListOp(op) => !op.is_empty(),
        Value::StringListOp(op) => !op.is_empty(),
        Value::PathListOp(op) => !op.is_empty(),
        Value::ReferenceListOp(op) => !op.is_empty(),
        Value::PayloadListOp(op) => !op.is_empty(),
        Value::Payload(_) => true,
        _ => true,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/profile_normalization_tests.rs"]
mod tests;
