//! Read-only hierarchy inspection and bottom-up recurring structure proposals
//! for generic USD selective adoption.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use openusd::ar::DefaultResolver;
use openusd::sdf::{
    AbstractData, FieldKey, Layer, Path as SdfPath, PathComponent, SpecType, Specifier,
};
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage};
use openusd::vt::{Value, ValueKind};

use crate::adoption::proposals::build_bottom_up_proposals;
use crate::adoption::{
    AdoptionDiagnostic, AdoptionDiagnosticSeverity, AdoptionPropertySource,
    GenericAdoptionInspectionReport, MAX_HIERARCHY_DEPTH, MAX_INSPECTED_PRIMS, PropertyDescriptor,
    SubtreeSummary,
};
use crate::profile::enrichment::confinement::{
    OwnedLayerTarget, open_owned_layer, validate_owned_layers,
};
use crate::profile::enrichment::plan::{
    collect_class_subtrees, collect_internal_prototype_prefixes, has_ancestor_in_set,
    read_prim_specifier, value_as_token_or_string,
};
use crate::profile::enrichment::{EnrichmentError, NEMETON_CUSTOM_DATA_KEY};

/// Caution attached to `PrimName` property descriptors during inspection.
pub(super) const PRIM_NAME_STABILITY_CAUTION: &str = "Prim names are hierarchy-dependent and frequently change on rename, reparent, or re-export; persistence across revisions is unproven.";

/// Classification of whether an inspected prim can be enriched in an owned `.usda` layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum PrimWritability {
    WritableOwned {
        layer_index: usize,
        layer_rel_posix: String,
        authored_prim_path: SdfPath,
        stronger_owned_overs: Vec<(usize, SdfPath)>,
    },
    ReadOnlyExternalReference {
        reason: String,
    },
    ReadOnlyInstanceProxy {
        reason: String,
    },
    ReadOnlyPrototypeOrClass {
        reason: String,
    },
    ReadOnlyNonDefSpec {
        layer: Option<String>,
        reason: String,
    },
}

/// One prim discovered across the composed stage and owned `.usda` closure.
#[derive(Clone, Debug)]
pub(super) struct InspectedPrim {
    pub(super) prim_path: String,
    pub(super) sdf_path: SdfPath,
    pub(super) type_name: Option<String>,
    pub(super) already_adopted: bool,
    pub(super) writability: PrimWritability,
}

/// Shared read-only closure inventory reused by both inspection and preview/apply.
pub(super) struct ClosureInventory {
    pub(super) opened_layers: Vec<(OwnedLayerTarget, Layer)>,
    pub(super) layer_attrs_by_prim: Vec<BTreeMap<SdfPath, Vec<(String, SdfPath)>>>,
    pub(super) prims: Vec<InspectedPrim>,
    pub(super) diagnostics: Vec<AdoptionDiagnostic>,
}

/// Outcome of reading a scalar authored attribute default for identity/display/type extraction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ScalarReadOutcome {
    Missing,
    UnsupportedType(ValueKind),
    EmptyOrControl,
    Valid(String),
}

struct AuthoredPrimMeta {
    specifier: Option<Specifier>,
    type_name: Option<String>,
    has_nemeton_custom_data: bool,
}

struct OwnedLayerIndex {
    class_subtrees: BTreeSet<SdfPath>,
    prototype_prefixes: BTreeSet<SdfPath>,
    authored_prims: BTreeMap<SdfPath, AuthoredPrimMeta>,
    attrs_by_prim: BTreeMap<SdfPath, Vec<(String, SdfPath)>>,
}

/// Performs read-only hierarchy inspection, writability classification, property
/// enumeration, and deterministic bottom-up boundary proposals over an owned `.usda` closure.
///
/// Never mutates any layer or filesystem path.
pub fn inspect_generic_adoption_closure(
    owned_root: &Path,
    owned_layers: &[PathBuf],
) -> Result<GenericAdoptionInspectionReport, EnrichmentError> {
    let inventory = build_closure_inventory(owned_root, owned_layers)?;

    let mut writable_prim_count: u64 = 0;
    let mut already_adopted_prim_count: u64 = 0;
    let mut read_only_or_proxy_prim_count: u64 = 0;

    for prim in &inventory.prims {
        match &prim.writability {
            PrimWritability::WritableOwned { .. } => {
                writable_prim_count += 1;
                if prim.already_adopted {
                    already_adopted_prim_count += 1;
                }
            }
            PrimWritability::ReadOnlyExternalReference { .. }
            | PrimWritability::ReadOnlyInstanceProxy { .. }
            | PrimWritability::ReadOnlyPrototypeOrClass { .. }
            | PrimWritability::ReadOnlyNonDefSpec { .. } => {
                read_only_or_proxy_prim_count += 1;
            }
        }
    }

    let subtrees = build_subtree_summaries(&inventory.prims);
    let available_properties = build_property_descriptors(&inventory, writable_prim_count)?;
    let proposals = build_bottom_up_proposals(&inventory)?;

    Ok(GenericAdoptionInspectionReport {
        total_inspected_prims: inventory.prims.len() as u64,
        writable_prim_count,
        already_adopted_prim_count,
        read_only_or_proxy_prim_count,
        subtrees,
        proposals,
        available_properties,
        diagnostics: inventory.diagnostics,
    })
}

/// Validates and opens owned `.usda` layers, composes the stage from the root owned layer,
/// and builds the deterministic prim writability inventory without modifying any file.
pub(super) fn build_closure_inventory(
    owned_root: &Path,
    owned_layers: &[PathBuf],
) -> Result<ClosureInventory, EnrichmentError> {
    let targets = validate_owned_layers(owned_root, owned_layers)?;

    let mut opened_layers: Vec<(OwnedLayerTarget, Layer)> = Vec::with_capacity(targets.len());
    let mut owned_layer_by_canonical: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut layer_indices: Vec<OwnedLayerIndex> = Vec::with_capacity(targets.len());

    for (index, target) in targets.into_iter().enumerate() {
        let canonical = fs::canonicalize(&target.path).map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to canonicalize owned layer path: {err}"),
        })?;
        owned_layer_by_canonical.insert(canonical, index);

        let layer = open_owned_layer(&target)?;
        let layer_index = index_owned_layer(&target, layer.data())?;
        layer_indices.push(layer_index);
        opened_layers.push((target, layer));
    }

    let root_target = &opened_layers[0].0;
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([owned_root]))
        .load(InitialLoadSet::LoadAll)
        .open(&root_target.path_str)
        .map_err(|err| EnrichmentError::LayerIo {
            path: root_target.path.clone(),
            message: format!("failed to open composed stage for generic adoption: {err}"),
        })?;

    let mut diagnostics: Vec<AdoptionDiagnostic> = Vec::new();
    let mut traversed_paths: Vec<SdfPath> = Vec::new();
    stage
        .traverse(PrimPredicate::ALL, |path| {
            if !path.is_abs_root() {
                traversed_paths.push(path.clone());
            }
        })
        .map_err(|err| EnrichmentError::LayerIo {
            path: root_target.path.clone(),
            message: format!("failed to traverse composed stage: {err}"),
        })?;
    traversed_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    let mut prims: Vec<InspectedPrim> = Vec::new();
    let mut visited_composed_paths: BTreeSet<String> = BTreeSet::new();
    let mut visited_authored_sites: BTreeSet<(usize, SdfPath)> = BTreeSet::new();
    let mut depth_skipped_count: u64 = 0;
    let mut prim_limit_reached = false;

    for path in traversed_paths {
        if prims.len() >= MAX_INSPECTED_PRIMS {
            prim_limit_reached = true;
            break;
        }
        if path.prim_element_count() > MAX_HIERARCHY_DEPTH {
            depth_skipped_count += 1;
            continue;
        }

        let prim = stage
            .prim(path.clone())
            .map_err(|err| EnrichmentError::LayerIo {
                path: root_target.path.clone(),
                message: format!("failed to open composed prim '{path}': {err}"),
            })?;
        let type_name = prim
            .type_name()
            .map_err(|err| EnrichmentError::LayerIo {
                path: root_target.path.clone(),
                message: format!("failed to read typeName on '{path}': {err}"),
            })?
            .map(|token| token.as_str().to_owned());

        let writability = classify_composed_prim(
            &prim,
            &path,
            &opened_layers,
            &owned_layer_by_canonical,
            &layer_indices,
        )?;
        let already_adopted = match &writability {
            PrimWritability::WritableOwned {
                layer_index,
                authored_prim_path,
                ..
            } => {
                visited_authored_sites.insert((*layer_index, authored_prim_path.clone()));
                layer_indices[*layer_index]
                    .authored_prims
                    .get(authored_prim_path)
                    .is_some_and(|meta| meta.has_nemeton_custom_data)
            }
            _ => false,
        };

        let prim_path = path.as_str().to_owned();
        visited_composed_paths.insert(prim_path.clone());
        prims.push(InspectedPrim {
            prim_path,
            sdf_path: path,
            type_name,
            already_adopted,
            writability,
        });
    }

    // Include any authored prim specs in owned layers that were not surfaced by stage
    // traversal (for example `over` specs or unsublayered owned files).
    for (layer_idx, (target, _)) in opened_layers.iter().enumerate() {
        let index = &layer_indices[layer_idx];
        for (prim_path, meta) in &index.authored_prims {
            if prim_path.has_variant_selection() {
                continue;
            }
            if visited_authored_sites.contains(&(layer_idx, prim_path.clone())) {
                continue;
            }
            if visited_composed_paths.contains(prim_path.as_str()) {
                continue;
            }
            if prims.len() >= MAX_INSPECTED_PRIMS {
                prim_limit_reached = true;
                break;
            }
            if prim_path.prim_element_count() > MAX_HIERARCHY_DEPTH {
                depth_skipped_count += 1;
                continue;
            }

            let writability =
                classify_authored_only_prim(target, prim_path, layer_idx, index, meta);
            let already_adopted = matches!(writability, PrimWritability::WritableOwned { .. })
                && meta.has_nemeton_custom_data;
            prims.push(InspectedPrim {
                prim_path: prim_path.as_str().to_owned(),
                sdf_path: prim_path.clone(),
                type_name: meta.type_name.clone(),
                already_adopted,
                writability,
            });
        }
    }

    prims.sort_by(|left, right| {
        left.prim_path.cmp(&right.prim_path).then_with(|| {
            writability_layer(&left.writability).cmp(&writability_layer(&right.writability))
        })
    });

    if prim_limit_reached {
        diagnostics.push(AdoptionDiagnostic {
            code: "inspection_prim_limit_reached".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: None,
            prim_path: None,
            message: format!(
                "Hierarchy traversal stopped at the safety limit of {MAX_INSPECTED_PRIMS} prims; deeper or later prims were omitted."
            ),
        });
    }
    if depth_skipped_count > 0 {
        diagnostics.push(AdoptionDiagnostic {
            code: "inspection_depth_limit_reached".to_owned(),
            severity: AdoptionDiagnosticSeverity::Warning,
            layer: None,
            prim_path: None,
            message: format!(
                "Skipped {depth_skipped_count} prim(s) deeper than the maximum inspection depth of {MAX_HIERARCHY_DEPTH}."
            ),
        });
    }

    let layer_attrs_by_prim = layer_indices
        .into_iter()
        .map(|index| index.attrs_by_prim)
        .collect();

    Ok(ClosureInventory {
        opened_layers,
        layer_attrs_by_prim,
        prims,
        diagnostics,
    })
}

/// Reads an authored scalar attribute default from `data` for identity, display-name, or type mapping.
pub(super) fn read_authored_scalar_value(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    attr_path: &SdfPath,
    trim_valid_text: bool,
) -> Result<ScalarReadOutcome, EnrichmentError> {
    if data.spec_type(attr_path) != Some(SpecType::Attribute) {
        return Ok(ScalarReadOutcome::Missing);
    }
    let value = data
        .try_field(attr_path, FieldKey::Default.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read default value at {attr_path}: {err}"),
        })?;
    let Some(value) = value.as_deref() else {
        return Ok(ScalarReadOutcome::Missing);
    };

    match value {
        Value::String(text) => validate_scalar_text(text.as_str(), trim_valid_text),
        Value::Token(token) => validate_scalar_text(token.as_str(), trim_valid_text),
        Value::Int(number) => Ok(ScalarReadOutcome::Valid(number.to_string())),
        Value::Int64(number) => Ok(ScalarReadOutcome::Valid(number.to_string())),
        Value::Uint(number) => Ok(ScalarReadOutcome::Valid(number.to_string())),
        Value::Uint64(number) => Ok(ScalarReadOutcome::Valid(number.to_string())),
        other => Ok(ScalarReadOutcome::UnsupportedType(ValueKind::from(other))),
    }
}

fn validate_scalar_text(
    text: &str,
    trim_valid_text: bool,
) -> Result<ScalarReadOutcome, EnrichmentError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || text.chars().any(char::is_control) {
        return Ok(ScalarReadOutcome::EmptyOrControl);
    }
    if trim_valid_text {
        Ok(ScalarReadOutcome::Valid(trimmed.to_owned()))
    } else {
        Ok(ScalarReadOutcome::Valid(text.to_owned()))
    }
}

fn index_owned_layer(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
) -> Result<OwnedLayerIndex, EnrichmentError> {
    let mut all_specs = data.spec_paths();
    all_specs.sort();

    let mut prim_paths: Vec<SdfPath> = Vec::new();
    let mut attrs_by_prim: BTreeMap<SdfPath, Vec<(String, SdfPath)>> = BTreeMap::new();

    for spec_path in &all_specs {
        match data.spec_type(spec_path) {
            Some(SpecType::Prim) => prim_paths.push(spec_path.clone()),
            Some(SpecType::Attribute) => {
                if let Some(attr_name) = extract_property_name(spec_path) {
                    let owner_prim = spec_path.prim_path();
                    attrs_by_prim
                        .entry(owner_prim)
                        .or_default()
                        .push((attr_name.to_owned(), spec_path.clone()));
                }
            }
            _ => {}
        }
    }

    for attrs in attrs_by_prim.values_mut() {
        attrs.sort_by(|left, right| left.0.cmp(&right.0));
    }

    let class_subtrees = collect_class_subtrees(target, data, &prim_paths)?;
    let prototype_prefixes = collect_internal_prototype_prefixes(target, data, &prim_paths)?;

    let mut authored_prims: BTreeMap<SdfPath, AuthoredPrimMeta> = BTreeMap::new();
    for prim_path in prim_paths {
        let specifier = read_prim_specifier(target, data, &prim_path)?;
        let raw_type = data
            .try_field(&prim_path, FieldKey::TypeName.as_str())
            .map_err(|err| EnrichmentError::LayerIo {
                path: target.path.clone(),
                message: format!("failed to read typeName on {prim_path}: {err}"),
            })?;
        let type_name = value_as_token_or_string(raw_type.as_deref()).map(str::to_owned);
        let has_nemeton_custom_data = has_authored_nemeton_dict(target, data, &prim_path)?;

        authored_prims.insert(
            prim_path,
            AuthoredPrimMeta {
                specifier,
                type_name,
                has_nemeton_custom_data,
            },
        );
    }

    Ok(OwnedLayerIndex {
        class_subtrees,
        prototype_prefixes,
        authored_prims,
        attrs_by_prim,
    })
}

fn has_authored_nemeton_dict(
    target: &OwnedLayerTarget,
    data: &dyn AbstractData,
    prim_path: &SdfPath,
) -> Result<bool, EnrichmentError> {
    let raw = data
        .try_field(prim_path, FieldKey::CustomData.as_str())
        .map_err(|err| EnrichmentError::LayerIo {
            path: target.path.clone(),
            message: format!("failed to read customData on {prim_path}: {err}"),
        })?;
    let Some(Value::Dictionary(dict)) = raw.as_deref() else {
        return Ok(false);
    };
    Ok(matches!(
        dict.get(NEMETON_CUSTOM_DATA_KEY),
        Some(Value::Dictionary(_))
    ))
}

fn classify_composed_prim(
    prim: &openusd::usd::Prim,
    path: &SdfPath,
    opened_layers: &[(OwnedLayerTarget, Layer)],
    owned_layer_by_canonical: &BTreeMap<PathBuf, usize>,
    layer_indices: &[OwnedLayerIndex],
) -> Result<PrimWritability, EnrichmentError> {
    let root_path = &opened_layers[0].0.path;
    if prim
        .is_instance_proxy()
        .map_err(|err| EnrichmentError::LayerIo {
            path: root_path.clone(),
            message: format!("failed to check instance proxy status on '{path}': {err}"),
        })?
    {
        return Ok(PrimWritability::ReadOnlyInstanceProxy {
            reason: "Prim is an instance proxy beneath an instanceable prim and cannot be edited directly."
                .to_owned(),
        });
    }

    let is_prototype = prim
        .is_prototype()
        .map_err(|err| EnrichmentError::LayerIo {
            path: root_path.clone(),
            message: format!("failed to check prototype status on '{path}': {err}"),
        })?
        || prim
            .is_in_prototype()
            .map_err(|err| EnrichmentError::LayerIo {
                path: root_path.clone(),
                message: format!("failed to check in-prototype status on '{path}': {err}"),
            })?;
    if is_prototype || has_prototypes_segment(path) {
        return Ok(PrimWritability::ReadOnlyPrototypeOrClass {
            reason:
                "Prim resides inside a prototype namespace and is read-only for selective adoption."
                    .to_owned(),
        });
    }

    let stack = prim.prim_stack().map_err(|err| EnrichmentError::LayerIo {
        path: root_path.clone(),
        message: format!("failed to read prim stack for '{path}': {err}"),
    })?;

    let mut first_owned_def: Option<(usize, SdfPath)> = None;
    let mut stronger_owned_overs: Vec<(usize, SdfPath)> = Vec::new();
    let mut saw_owned_class_or_proto = false;
    let mut saw_remapped_class_or_proto = false;
    let mut saw_owned_non_def: Option<(usize, Specifier)> = None;
    let mut saw_external_or_remapped: Option<String> = None;

    for site in stack {
        let raw_layer = site
            .layer
            .resolved_path()
            .unwrap_or_else(|| site.layer.identifier());
        let owned_idx = fs::canonicalize(raw_layer)
            .ok()
            .and_then(|canonical| owned_layer_by_canonical.get(&canonical).copied());

        let Some(layer_idx) = owned_idx else {
            if saw_external_or_remapped.is_none() {
                saw_external_or_remapped = Some(format!(
                    "Prim is authored in non-owned layer '{}' and is read-only.",
                    site.layer.identifier()
                ));
            }
            continue;
        };

        let index = &layer_indices[layer_idx];
        let in_class_or_proto = is_in_class_or_prototype(&site.path, index);

        if site.path == *path {
            if in_class_or_proto {
                saw_owned_class_or_proto = true;
                continue;
            }
            if let Some(meta) = index.authored_prims.get(&site.path) {
                match meta.specifier {
                    Some(Specifier::Def) => {
                        if first_owned_def.is_none() {
                            first_owned_def = Some((layer_idx, site.path.clone()));
                        }
                    }
                    Some(Specifier::Class) => {
                        saw_owned_class_or_proto = true;
                    }
                    Some(spec) => {
                        if first_owned_def.is_none() && spec == Specifier::Over {
                            stronger_owned_overs.push((layer_idx, site.path.clone()));
                        }
                        if saw_owned_non_def.is_none() {
                            saw_owned_non_def = Some((layer_idx, spec));
                        }
                    }
                    None => {}
                }
            }
        } else if in_class_or_proto {
            saw_remapped_class_or_proto = true;
        } else if saw_external_or_remapped.is_none() {
            saw_external_or_remapped = Some(format!(
                "Prim is composed from '{}' via a reference or inherit arc rather than defined directly at '{path}'.",
                site.path
            ));
        }
    }

    if saw_owned_class_or_proto {
        return Ok(PrimWritability::ReadOnlyPrototypeOrClass {
            reason:
                "Prim is a class or prototype prim and cannot be adopted as an editable entity."
                    .to_owned(),
        });
    }
    if let Some((layer_index, authored_prim_path)) = first_owned_def {
        return Ok(PrimWritability::WritableOwned {
            layer_index,
            layer_rel_posix: opened_layers[layer_index].0.rel_posix.clone(),
            authored_prim_path,
            stronger_owned_overs,
        });
    }
    if saw_remapped_class_or_proto {
        return Ok(PrimWritability::ReadOnlyPrototypeOrClass {
            reason: "Prim is inherited or referenced from a class or prototype subtree and cannot be edited directly."
                .to_owned(),
        });
    }
    if let Some((layer_index, spec)) = saw_owned_non_def {
        let layer_name = opened_layers[layer_index].0.rel_posix.clone();
        return Ok(PrimWritability::ReadOnlyNonDefSpec {
            layer: Some(layer_name.clone()),
            reason: format!(
                "Prim has non-def specifier '{spec:?}' in owned layer '{layer_name}' and cannot be adopted."
            ),
        });
    }

    Ok(PrimWritability::ReadOnlyExternalReference {
        reason: saw_external_or_remapped
            .unwrap_or_else(|| "Prim is not defined in any owned layer.".to_owned()),
    })
}

fn classify_authored_only_prim(
    target: &OwnedLayerTarget,
    prim_path: &SdfPath,
    layer_index: usize,
    index: &OwnedLayerIndex,
    meta: &AuthoredPrimMeta,
) -> PrimWritability {
    if has_prototypes_segment(prim_path)
        || is_in_class_or_prototype(prim_path, index)
        || meta.specifier == Some(Specifier::Class)
    {
        return PrimWritability::ReadOnlyPrototypeOrClass {
            reason:
                "Prim is a class or prototype prim and cannot be adopted as an editable entity."
                    .to_owned(),
        };
    }
    match meta.specifier {
        Some(Specifier::Def) => PrimWritability::WritableOwned {
            layer_index,
            layer_rel_posix: target.rel_posix.clone(),
            authored_prim_path: prim_path.clone(),
            stronger_owned_overs: Vec::new(),
        },
        other => PrimWritability::ReadOnlyNonDefSpec {
            layer: Some(target.rel_posix.clone()),
            reason: format!(
                "Prim has non-def specifier '{other:?}' in owned layer '{}' and cannot be adopted.",
                target.rel_posix
            ),
        },
    }
}

fn is_in_class_or_prototype(path: &SdfPath, index: &OwnedLayerIndex) -> bool {
    index.class_subtrees.contains(path)
        || has_ancestor_in_set(path, &index.class_subtrees)
        || index
            .prototype_prefixes
            .iter()
            .any(|prefix| path.has_prefix(prefix))
}

fn has_prototypes_segment(path: &SdfPath) -> bool {
    path.components()
        .any(|component| matches!(component, PathComponent::Prim("Prototypes")))
}

fn extract_property_name(attr_path: &SdfPath) -> Option<&str> {
    attr_path.as_str().rsplit_once('.').map(|(_, name)| name)
}

fn writability_layer(writability: &PrimWritability) -> Option<&str> {
    match writability {
        PrimWritability::WritableOwned {
            layer_rel_posix, ..
        } => Some(layer_rel_posix.as_str()),
        PrimWritability::ReadOnlyNonDefSpec { layer, .. } => layer.as_deref(),
        PrimWritability::ReadOnlyExternalReference { .. }
        | PrimWritability::ReadOnlyInstanceProxy { .. }
        | PrimWritability::ReadOnlyPrototypeOrClass { .. } => None,
    }
}

fn build_subtree_summaries(prims: &[InspectedPrim]) -> Vec<SubtreeSummary> {
    #[derive(Default)]
    struct Counts {
        type_name: Option<String>,
        writable: u64,
        adopted: u64,
        read_only: u64,
        has_descendants: bool,
    }

    let mut by_path: BTreeMap<String, Counts> = BTreeMap::new();
    by_path.insert(
        "/".to_owned(),
        Counts {
            type_name: None,
            writable: 0,
            adopted: 0,
            read_only: 0,
            has_descendants: !prims.is_empty(),
        },
    );

    for prim in prims {
        by_path.entry(prim.prim_path.clone()).or_default().type_name = prim.type_name.clone();
    }

    for prim in prims {
        let is_writable = matches!(prim.writability, PrimWritability::WritableOwned { .. });
        let is_adopted = is_writable && prim.already_adopted;

        for ancestor in prim.sdf_path.strict_ancestors() {
            let entry = by_path.entry(ancestor.as_str().to_owned()).or_default();
            entry.has_descendants = true;
            if is_writable {
                entry.writable += 1;
                if is_adopted {
                    entry.adopted += 1;
                }
            } else {
                entry.read_only += 1;
            }
        }
    }

    by_path
        .into_iter()
        .filter(|(path, counts)| path == "/" || counts.has_descendants)
        .map(|(prim_path, counts)| SubtreeSummary {
            prim_path,
            type_name: counts.type_name,
            writable_descendant_count: counts.writable,
            already_adopted_count: counts.adopted,
            read_only_descendant_count: counts.read_only,
        })
        .collect()
}

fn build_property_descriptors(
    inventory: &ClosureInventory,
    writable_prim_count: u64,
) -> Result<Vec<PropertyDescriptor>, EnrichmentError> {
    #[derive(Default)]
    struct AttrStats {
        usd_type_names: BTreeSet<String>,
        present_count: u64,
        non_empty_count: u64,
        distinct_values: BTreeSet<String>,
        has_duplicate: bool,
        unsupported_types: BTreeSet<String>,
        has_empty_or_control: bool,
    }

    let mut stats_by_attr: BTreeMap<String, AttrStats> = BTreeMap::new();
    let mut prim_names: BTreeSet<String> = BTreeSet::new();
    let mut prim_name_duplicate = false;

    for prim in &inventory.prims {
        let PrimWritability::WritableOwned {
            layer_index,
            authored_prim_path,
            ..
        } = &prim.writability
        else {
            continue;
        };

        if let Some(leaf) = authored_prim_path.name()
            && !prim_names.insert(leaf.to_owned())
        {
            prim_name_duplicate = true;
        }

        let Some(attrs) = inventory.layer_attrs_by_prim[*layer_index].get(authored_prim_path)
        else {
            continue;
        };
        let (target, layer) = &inventory.opened_layers[*layer_index];
        let data = layer.data();

        for (attr_name, attr_path) in attrs {
            let entry = stats_by_attr.entry(attr_name.clone()).or_default();
            entry.present_count += 1;

            if let Some(raw_ty) = data
                .try_field(attr_path, FieldKey::TypeName.as_str())
                .map_err(|err| EnrichmentError::LayerIo {
                    path: target.path.clone(),
                    message: format!("failed to read typeName on {attr_path}: {err}"),
                })?
                && let Some(ty_name) = value_as_token_or_string(Some(raw_ty.as_ref()))
            {
                entry.usd_type_names.insert(ty_name.to_owned());
            }

            match read_authored_scalar_value(target, data, attr_path, false)? {
                ScalarReadOutcome::Valid(val) => {
                    entry.non_empty_count += 1;
                    if !entry.distinct_values.insert(val) {
                        entry.has_duplicate = true;
                    }
                }
                ScalarReadOutcome::UnsupportedType(kind) => {
                    entry.unsupported_types.insert(kind.to_string());
                }
                ScalarReadOutcome::EmptyOrControl => {
                    entry.has_empty_or_control = true;
                }
                ScalarReadOutcome::Missing => {}
            }
        }
    }

    let mut descriptors: Vec<PropertyDescriptor> = Vec::with_capacity(stats_by_attr.len() + 1);
    for (attr_name, stats) in stats_by_attr {
        let unique_in_current_file = stats.non_empty_count > 0
            && !stats.has_duplicate
            && stats.non_empty_count == stats.present_count
            && stats.unsupported_types.is_empty();

        let (eligible_for_identity, eligible_for_display_name, ineligibility_reason) = if !stats
            .unsupported_types
            .is_empty()
        {
            let types_list: Vec<String> = stats.unsupported_types.into_iter().collect();
            (
                false,
                false,
                Some(format!(
                    "Unsupported value type(s) [{}]; only string, token, or integer scalars are eligible.",
                    types_list.join(", ")
                )),
            )
        } else if stats.non_empty_count == 0 {
            let reason = if stats.has_empty_or_control {
                "All authored values are empty, whitespace-only, or contain control characters."
                    .to_owned()
            } else {
                "Attribute has no authored default values.".to_owned()
            };
            (false, false, Some(reason))
        } else {
            (true, true, None)
        };

        descriptors.push(PropertyDescriptor {
            source: AdoptionPropertySource::Attribute {
                name: attr_name.clone(),
            },
            label: attr_name,
            usd_type_names: stats.usd_type_names.into_iter().collect(),
            present_count: stats.present_count,
            non_empty_count: stats.non_empty_count,
            unique_in_current_file,
            eligible_for_identity,
            eligible_for_display_name,
            ineligibility_reason,
            stability_caution: None,
        });
    }

    descriptors.push(PropertyDescriptor {
        source: AdoptionPropertySource::PrimName,
        label: "Prim Name".to_owned(),
        usd_type_names: vec!["prim_name".to_owned()],
        present_count: writable_prim_count,
        non_empty_count: writable_prim_count,
        unique_in_current_file: writable_prim_count > 0 && !prim_name_duplicate,
        eligible_for_identity: writable_prim_count > 0,
        eligible_for_display_name: writable_prim_count > 0,
        ineligibility_reason: if writable_prim_count == 0 {
            Some("No writable prims found in owned layers.".to_owned())
        } else {
            None
        },
        stability_caution: Some(PRIM_NAME_STABILITY_CAUTION.to_owned()),
    });

    Ok(descriptors)
}
