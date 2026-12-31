//! Incremental transform-only update for [`DerivedSemanticIndex`].
//!
//! When a live edit modifies only `xformOp:*` / `xformOpOrder` attributes on
//! the canonical root layer without changing topology, identity, engineering
//! attribution, or geometry, this module updates only the affected authored
//! attribute specs, owning engineering signatures, affected physical occurrence
//! transforms/signatures, provenance, and root index digest. Any unmet
//! precondition returns [`IncrementalDerivedOutcome::Fallback`] without
//! mutating the existing index so the caller runs full extraction cleanly.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use openusd::sdf::{FieldKey, Path as SdfPath, SpecType};
use openusd::usd::Stage;
use openusd_schemas::geom::XformCache;
use usd_model::{
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, DerivedSemanticIndex, EdgeProvenance,
    EngineeringEntityKey, EngineeringRole, ExtractionDiagnostic, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord, TransformSignature,
};

use crate::config::SemanticConfig;
use crate::derived::authored::{
    extract_attribute_fields, read_authored_prim_children, read_specifier,
    read_token_or_string_field,
};
use crate::derived::signature::{
    DerivedIndexSections, compute_derived_index_signature, compute_engineering_entity_signature,
    compute_engineering_type_signature, compute_physical_occurrence_signature,
    compute_technical_spec_signature,
};
use crate::derived::{
    DerivedExtractionInput, PLACEHOLDER_DIGEST, compute_derived_provenance,
    extract_stage_unit_context, normalize_layer_logical_id, root_anchor_directory,
};
use crate::transform::{
    compute_world_transform_matrix, extract_transform, transform_signature_from_matrix,
};

const SUBTREE_OWNERSHIP_RULE: &str = "authored_subtree_ownership";

/// Outcome of attempting an incremental transform-only update on an existing
/// [`DerivedSemanticIndex`].
#[derive(Debug)]
pub enum IncrementalDerivedOutcome {
    /// The existing index was updated in place with bit-for-bit parity against
    /// full [`crate::extract_derived_index`].
    Updated(DerivedSemanticIndex),
    /// One or more fast-path preconditions were not satisfied; the unmodified
    /// existing index is returned so the caller can run full extraction.
    Fallback(DerivedSemanticIndex),
}

enum PlannedSpecOp {
    Remove {
        spec_key: TechnicalSpecKey,
        prim_spec_key: TechnicalSpecKey,
    },
    Upsert {
        spec_key: TechnicalSpecKey,
        prim_spec_key: TechnicalSpecKey,
        record: TechnicalSpecRecord,
    },
}

/// Attempts to update `existing` in place for a pure root-layer transform
/// property change batch (`xformOp:*` / `xformOpOrder`).
///
/// All structural, provenance, dirty-layer, ownership, and fanout preconditions
/// are checked before mutating `existing`. Whenever any precondition does not
/// hold, returns [`IncrementalDerivedOutcome::Fallback`] with `existing`
/// untouched.
///
/// # Errors
///
/// Returns an error if OpenUSD stage reads, layer borrows, or transform
/// evaluation fail unexpectedly.
pub fn try_update_derived_index_for_transforms(
    stage: &Stage,
    mut existing: DerivedSemanticIndex,
    changed_property_paths: &[String],
    input: &DerivedExtractionInput<'_>,
    config: &SemanticConfig,
) -> Result<IncrementalDerivedOutcome> {
    if changed_property_paths.is_empty() {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }

    // 1. Validate every changed path is a transform attribute not subject to
    //    Revit measurement normalization.
    let mut unique_props: Vec<(SdfPath, SdfPath, String)> =
        Vec::with_capacity(changed_property_paths.len());
    let mut seen_props: BTreeSet<String> = BTreeSet::new();
    let mut changed_prims: BTreeSet<String> = BTreeSet::new();
    for raw in changed_property_paths {
        let Ok(prop_path) = SdfPath::new(raw) else {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        };
        if !prop_path.is_property() {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
        let Some((prim_path, attr_name)) = prop_path.split_property() else {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        };
        if prim_path.is_abs_root()
            || !is_transform_property(attr_name)
            || attr_matches_revit_measurement(attr_name, config)
        {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
        if seen_props.insert(prop_path.as_str().to_owned()) {
            changed_prims.insert(prim_path.as_str().to_owned());
            unique_props.push((prop_path.clone(), prim_path, attr_name.to_owned()));
        }
    }
    if unique_props.is_empty() || changed_prims.is_empty() {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }

    // 2. Verify provenance compatibility (profile, config, schema, recipe) and
    //    unchanged stage units.
    let next_provenance = compute_derived_provenance(input, config);
    if existing.provenance.profile_id != next_provenance.profile_id
        || existing.provenance.profile_version != next_provenance.profile_version
        || existing.provenance.profile_hash != next_provenance.profile_hash
        || existing.provenance.config_hash != next_provenance.config_hash
        || existing.provenance.extraction_recipe_version
            != next_provenance.extraction_recipe_version
        || existing.provenance.schema_version != next_provenance.schema_version
        || existing.prior_profile_hash != input.prior_profile_hash
    {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }
    let stage_units = extract_stage_unit_context(stage)?;
    if stage_units != existing.stage_units {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }

    // 3. Enforce strict root-layer-only dirty guard so dirty sublayers or
    //    referenced layers always take the full rebuild path.
    let root_layer = stage.root_layer();
    let root_raw = root_layer.identifier();
    for identifier in stage
        .layer_stack()
        .into_iter()
        .chain(stage.layer_identifiers())
    {
        let Some(handle) = stage
            .layer(&identifier)
            .with_context(|| format!("resolving stage layer '{identifier}'"))?
        else {
            continue;
        };
        if handle.identifier() != root_raw && handle.try_borrow()?.is_dirty() {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
    }

    let root_anchor = root_anchor_directory(&root_layer);
    let root_logical_id = normalize_layer_logical_id(
        &root_layer,
        true,
        input.logical_root_dir.as_deref(),
        root_anchor.as_deref(),
    );
    let pseudo_root_key = TechnicalSpecKey::try_new(
        root_logical_id.clone(),
        "/".to_owned(),
        TechnicalSpecKind::PseudoRoot,
    )?;
    if !existing.technical_specs.contains_key(&pseudo_root_key) {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }
    let disambiguated_root_key = TechnicalSpecKey::try_new(
        format!("{root_logical_id}#2"),
        "/".to_owned(),
        TechnicalSpecKind::PseudoRoot,
    )?;
    if existing
        .technical_specs
        .contains_key(&disambiguated_root_key)
    {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }

    // 4. Reject if existing diagnostics reference a changed property, if any
    //    composition arc or prototype overlaps a changed prim, or if any
    //    changed prim is absent from the composed physical occurrences.
    for diagnostic in &existing.diagnostics {
        if let ExtractionDiagnostic::UnsupportedFieldValue {
            layer_id,
            spec_path,
            ..
        } = diagnostic
            && layer_id == &root_logical_id
            && seen_props.contains(spec_path)
        {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
    }
    for edge in &existing.dependencies {
        if matches!(edge.kind, DependencyEdgeKind::Composition { .. })
            && let DependencyNodeRef::StagePrim { prim_path } = &edge.target
            && paths_overlap_any(prim_path, &changed_prims)
        {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
    }

    let mut found_changed_prims: BTreeSet<&str> = BTreeSet::new();
    for occ in existing.physical_occurrences.values() {
        if let Some(proto) = occ.prototype_path.as_deref()
            && paths_overlap_any(proto, &changed_prims)
        {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
        if occ.key.point_instance_id().is_none() && changed_prims.contains(occ.prim_path.as_str()) {
            found_changed_prims.insert(occ.prim_path.as_str());
        }
    }
    if found_changed_prims.len() != changed_prims.len() {
        return Ok(IncrementalDerivedOutcome::Fallback(existing));
    }

    // 5. Verify composed prim validity and pre-extract all root-layer attribute
    //    spec changes before mutating `existing`.
    let mut prim_spec_keys: BTreeMap<String, TechnicalSpecKey> = BTreeMap::new();
    for prim_str in &changed_prims {
        let sdf_prim = SdfPath::new(prim_str)?;
        let prim = stage
            .prim(sdf_prim)
            .with_context(|| format!("opening composed prim '{prim_str}'"))?;
        if !prim.is_valid()?
            || !prim.is_defined()?
            || !prim.is_active()?
            || !prim.is_loaded()?
            || prim.is_abstract()?
            || prim.is_prototype()?
            || prim.is_in_prototype()?
            || prim.is_instance_proxy()?
        {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
        let prim_spec_key = TechnicalSpecKey::try_new(
            root_logical_id.clone(),
            prim_str.clone(),
            TechnicalSpecKind::Prim,
        )?;
        if !existing.technical_specs.contains_key(&prim_spec_key) {
            return Ok(IncrementalDerivedOutcome::Fallback(existing));
        }
        prim_spec_keys.insert(prim_str.clone(), prim_spec_key);
    }

    let mut planned_ops: Vec<PlannedSpecOp> = Vec::with_capacity(unique_props.len());
    {
        let guard = root_layer
            .try_borrow()
            .with_context(|| format!("borrowing root layer '{root_logical_id}'"))?;
        let data = guard.data();

        // Confirm every touched prim spec in root_layer still matches its
        // cached container identity so no structural fields drifted.
        for (prim_str, prim_spec_key) in &prim_spec_keys {
            let sdf_prim = SdfPath::new(prim_str)?;
            if data.spec_type(&sdf_prim) != Some(SpecType::Prim) {
                return Ok(IncrementalDerivedOutcome::Fallback(existing));
            }
            let existing_prim_spec = &existing.technical_specs[prim_spec_key];
            if read_specifier(data, &sdf_prim)? != existing_prim_spec.specifier
                || read_token_or_string_field(data, &sdf_prim, FieldKey::TypeName.as_str())?
                    != existing_prim_spec.type_name
                || read_token_or_string_field(data, &sdf_prim, FieldKey::Kind.as_str())?
                    != existing_prim_spec.kind
                || read_authored_prim_children(data, &sdf_prim, TechnicalSpecKind::Prim)?
                    != existing_prim_spec.authored_prim_children
            {
                return Ok(IncrementalDerivedOutcome::Fallback(existing));
            }
        }

        for (prop_path, prim_path, attr_name) in &unique_props {
            let prim_spec_key = prim_spec_keys[prim_path.as_str()].clone();
            let spec_key = TechnicalSpecKey::try_new(
                root_logical_id.clone(),
                prop_path.as_str().to_owned(),
                TechnicalSpecKind::Attribute,
            )?;
            match data.spec_type(prop_path) {
                None => {
                    planned_ops.push(PlannedSpecOp::Remove {
                        spec_key,
                        prim_spec_key,
                    });
                }
                Some(SpecType::Attribute) => {
                    let specifier = read_specifier(data, prop_path)?;
                    let type_name =
                        read_token_or_string_field(data, prop_path, FieldKey::TypeName.as_str())?;
                    let kind =
                        read_token_or_string_field(data, prop_path, FieldKey::Kind.as_str())?;
                    let mut local_diagnostics = Vec::new();
                    let fields = extract_attribute_fields(
                        &root_logical_id,
                        prop_path,
                        attr_name,
                        type_name.clone(),
                        data,
                        &mut local_diagnostics,
                    )?;
                    if !local_diagnostics.is_empty() {
                        return Ok(IncrementalDerivedOutcome::Fallback(existing));
                    }
                    let mut record = TechnicalSpecRecord {
                        key: spec_key.clone(),
                        prim_path: prim_path.as_str().to_owned(),
                        specifier,
                        type_name,
                        kind,
                        authored_prim_children: Vec::new(),
                        fields,
                        signature: PLACEHOLDER_DIGEST,
                    };
                    record.signature =
                        compute_technical_spec_signature(&record, &existing.stage_units);
                    planned_ops.push(PlannedSpecOp::Upsert {
                        spec_key,
                        prim_spec_key,
                        record,
                    });
                }
                Some(_) => {
                    return Ok(IncrementalDerivedOutcome::Fallback(existing));
                }
            }
        }
    }

    // 6. Resolve any engineering entity/type owning the touched root-layer prim
    //    specs so `owned_technical_specs`, `EngineeringOwnsSpec` edges, and
    //    engineering signatures stay 100% identical to full extraction.
    let mut owner_by_prim_spec: BTreeMap<TechnicalSpecKey, EngineeringEntityKey> = BTreeMap::new();
    let prim_spec_key_set: BTreeSet<&TechnicalSpecKey> = prim_spec_keys.values().collect();
    for edge in &existing.dependencies {
        if edge.kind == DependencyEdgeKind::EngineeringOwnsSpec
            && matches!(
                &edge.provenance,
                EdgeProvenance::Derived { rule } if rule == SUBTREE_OWNERSHIP_RULE
            )
            && let DependencyNodeRef::Engineering { key: owner_key } = &edge.source
            && let DependencyNodeRef::TechnicalSpec { key: target_key } = &edge.target
            && prim_spec_key_set.contains(target_key)
        {
            owner_by_prim_spec.insert(target_key.clone(), owner_key.clone());
        }
    }

    // All preconditions succeeded: apply surgical in-place updates.
    let mut dirty_owners: BTreeSet<EngineeringEntityKey> = BTreeSet::new();
    let mut dependencies_dirty = false;

    for op in planned_ops {
        match op {
            PlannedSpecOp::Upsert {
                spec_key,
                prim_spec_key,
                record,
            } => {
                let existed = existing
                    .technical_specs
                    .insert(spec_key.clone(), record)
                    .is_some();
                if let Some(owner_key) = owner_by_prim_spec.get(&prim_spec_key) {
                    dirty_owners.insert(owner_key.clone());
                    if !existed {
                        add_owned_spec(
                            owner_key,
                            &spec_key,
                            &mut existing.engineering_entities,
                            &mut existing.engineering_types,
                            &mut existing.dependencies,
                        );
                        dependencies_dirty = true;
                    }
                }
            }
            PlannedSpecOp::Remove {
                spec_key,
                prim_spec_key,
            } => {
                let existed = existing.technical_specs.remove(&spec_key).is_some();
                if existed && let Some(owner_key) = owner_by_prim_spec.get(&prim_spec_key) {
                    dirty_owners.insert(owner_key.clone());
                    remove_owned_spec(
                        owner_key,
                        &spec_key,
                        &mut existing.engineering_entities,
                        &mut existing.engineering_types,
                        &mut existing.dependencies,
                    );
                }
            }
        }
    }

    if dependencies_dirty {
        existing.dependencies.sort();
        existing.dependencies.dedup();
    }

    for owner_key in dirty_owners {
        match owner_key.role() {
            EngineeringRole::Instance => {
                if let Some(record) = existing.engineering_entities.get_mut(&owner_key) {
                    record.signature =
                        compute_engineering_entity_signature(record, &existing.technical_specs);
                }
            }
            EngineeringRole::Type => {
                if let Some(record) = existing.engineering_types.get_mut(&owner_key) {
                    record.signature =
                        compute_engineering_type_signature(record, &existing.technical_specs);
                }
            }
        }
    }

    // Recompute local/world transforms and occurrence signatures ONLY for the
    // changed prim(s) and their namespace descendants (zero geometry extraction).
    let mut xform_cache = XformCache::default();
    let mut evaluated_by_prim: BTreeMap<String, (Option<TransformSignature>, TransformSignature)> =
        BTreeMap::new();
    for occ in existing.physical_occurrences.values_mut() {
        let is_changed_prim = changed_prims.contains(occ.prim_path.as_str());
        let is_descendant =
            !is_changed_prim && is_strict_descendant_of_any(&occ.prim_path, &changed_prims);
        if !is_changed_prim && !is_descendant {
            continue;
        }
        let (local_opt, world_sig) = if let Some(cached) = evaluated_by_prim.get(&occ.prim_path) {
            cached.clone()
        } else {
            let sdf_path = SdfPath::new(&occ.prim_path)?;
            let local_opt = if is_changed_prim {
                Some(
                    extract_transform(stage, &sdf_path, config).with_context(|| {
                        format!("extracting local transform for '{}'", occ.prim_path)
                    })?,
                )
            } else {
                None
            };
            let world_matrix = compute_world_transform_matrix(&mut xform_cache, stage, &sdf_path)
                .with_context(|| {
                format!("computing world transform for '{}'", occ.prim_path)
            })?;
            let world_sig = transform_signature_from_matrix(world_matrix, config);
            let pair = (local_opt, world_sig);
            evaluated_by_prim.insert(occ.prim_path.clone(), pair.clone());
            pair
        };
        if let Some(local) = local_opt {
            occ.local_transform = local;
        }
        occ.world_transform = world_sig;
        occ.signature = compute_physical_occurrence_signature(occ);
    }

    existing.provenance = next_provenance;
    existing.index_id = compute_derived_index_signature(&DerivedIndexSections {
        provenance: &existing.provenance,
        stage_units: &existing.stage_units,
        technical_specs: &mut existing.technical_specs,
        engineering_entities: &mut existing.engineering_entities,
        engineering_types: &mut existing.engineering_types,
        physical_occurrences: &mut existing.physical_occurrences,
        dependencies: &existing.dependencies,
        diagnostics: &existing.diagnostics,
        migration_entries: &existing.migration_entries,
        prior_profile_hash: existing.prior_profile_hash,
    });

    Ok(IncrementalDerivedOutcome::Updated(existing))
}

fn is_transform_property(attr_name: &str) -> bool {
    attr_name == "xformOpOrder" || attr_name.starts_with("xformOp:")
}

fn attr_matches_revit_measurement(attr_name: &str, config: &SemanticConfig) -> bool {
    config
        .nvidia_revit
        .measurement_mappings
        .iter()
        .any(|mapping| {
            mapping.property_name == attr_name || mapping.source_unit_property_name == attr_name
        })
}

fn is_strict_descendant(candidate: &str, ancestor: &str) -> bool {
    candidate
        .strip_prefix(ancestor)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

fn is_strict_descendant_of_any(candidate: &str, ancestors: &BTreeSet<String>) -> bool {
    ancestors
        .iter()
        .any(|ancestor| is_strict_descendant(candidate, ancestor))
}

fn paths_overlap_any(candidate: &str, targets: &BTreeSet<String>) -> bool {
    targets.iter().any(|target| {
        candidate == target
            || is_strict_descendant(candidate, target)
            || is_strict_descendant(target, candidate)
    })
}

fn add_owned_spec(
    owner_key: &EngineeringEntityKey,
    spec_key: &TechnicalSpecKey,
    engineering_entities: &mut BTreeMap<EngineeringEntityKey, usd_model::EngineeringRecord>,
    engineering_types: &mut BTreeMap<EngineeringEntityKey, usd_model::EngineeringTypeRecord>,
    dependencies: &mut Vec<DependencyEdge>,
) {
    match owner_key.role() {
        EngineeringRole::Instance => {
            if let Some(record) = engineering_entities.get_mut(owner_key) {
                record.owned_technical_specs.push(spec_key.clone());
                record.owned_technical_specs.sort();
                record.owned_technical_specs.dedup();
            }
        }
        EngineeringRole::Type => {
            if let Some(record) = engineering_types.get_mut(owner_key) {
                record.owned_technical_specs.push(spec_key.clone());
                record.owned_technical_specs.sort();
                record.owned_technical_specs.dedup();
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

fn remove_owned_spec(
    owner_key: &EngineeringEntityKey,
    spec_key: &TechnicalSpecKey,
    engineering_entities: &mut BTreeMap<EngineeringEntityKey, usd_model::EngineeringRecord>,
    engineering_types: &mut BTreeMap<EngineeringEntityKey, usd_model::EngineeringTypeRecord>,
    dependencies: &mut Vec<DependencyEdge>,
) {
    match owner_key.role() {
        EngineeringRole::Instance => {
            if let Some(record) = engineering_entities.get_mut(owner_key) {
                record.owned_technical_specs.retain(|key| key != spec_key);
            }
        }
        EngineeringRole::Type => {
            if let Some(record) = engineering_types.get_mut(owner_key) {
                record.owned_technical_specs.retain(|key| key != spec_key);
            }
        }
    }
    dependencies.retain(|edge| {
        !(edge.kind == DependencyEdgeKind::EngineeringOwnsSpec
            && matches!(
                &edge.provenance,
                EdgeProvenance::Derived { rule } if rule == SUBTREE_OWNERSHIP_RULE
            )
            && matches!(&edge.source, DependencyNodeRef::Engineering { key } if key == owner_key)
            && matches!(&edge.target, DependencyNodeRef::TechnicalSpec { key } if key == spec_key))
    });
}
