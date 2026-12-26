//! Per-field, dictionary, property, and variant-spec three-way analysis.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use openusd::sdf::{AbstractData, FieldKey, Path as SdfPath, SpecType};
use openusd::vt::{Dictionary, Value};
use project_protocol::{
    GeometryEquivalenceOutcome, ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind,
};

use super::sdf_ops::{
    PropertySnapshot, all_none_or_dict, as_dict, classify_field_conflict,
    collect_prim_property_specs, deterministic_conflict_id, is_mergeable_dictionary_field,
    is_mesh_geometry_property, is_structural_children_field, read_field_owned,
    snapshot_single_spec, summarize_property_snapshot, summarize_value,
};
use super::{
    DictEntryDecision, FieldMergeDecision, MergeCounters, MergeSide, PrimIdentity,
    PropertyMergePlan, VariantSpecPlan,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_spec_fields(
    rel_path: &str,
    identity: &PrimIdentity,
    display_prim_path: &str,
    base_data: &dyn AbstractData,
    bp: &SdfPath,
    ours_data: &dyn AbstractData,
    op: &SdfPath,
    theirs_data: &dyn AbstractData,
    tp: &SdfPath,
    is_pseudo_root: bool,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Result<Vec<FieldMergeDecision>> {
    let mut field_names = BTreeSet::new();
    for (data, path) in [(base_data, bp), (ours_data, op), (theirs_data, tp)] {
        if let Some(names) = data.list_fields(path) {
            for name in names {
                if is_structural_children_field(&name) {
                    continue;
                }
                field_names.insert(name);
            }
        }
    }

    let mut decisions = Vec::new();
    for field_name in field_names {
        let base_val = read_field_owned(base_data, bp, &field_name)?;
        let ours_val = read_field_owned(ours_data, op, &field_name)?;
        let theirs_val = read_field_owned(theirs_data, tp, &field_name)?;

        if is_mergeable_dictionary_field(&field_name, is_pseudo_root)
            && all_none_or_dict(&base_val, &ours_val, &theirs_val)
        {
            let entries = merge_dictionary_entries(
                rel_path,
                identity,
                display_prim_path,
                &field_name,
                as_dict(&base_val),
                as_dict(&ours_val),
                as_dict(&theirs_val),
                counters,
                conflicts,
            );
            decisions.push(FieldMergeDecision::MergedDictionary {
                field_name,
                entries,
            });
            continue;
        }

        decisions.push(decide_single_field(
            rel_path,
            identity,
            display_prim_path,
            &field_name,
            base_val,
            ours_val,
            theirs_val,
            false,
            counters,
            conflicts,
        ));
    }

    Ok(decisions)
}

#[allow(clippy::too_many_arguments)]
fn merge_dictionary_entries(
    rel_path: &str,
    identity: &PrimIdentity,
    display_prim_path: &str,
    prefix: &str,
    base: Option<&Dictionary>,
    ours: Option<&Dictionary>,
    theirs: Option<&Dictionary>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Vec<DictEntryDecision> {
    let mut keys = BTreeSet::new();
    for dict in [base, ours, theirs].into_iter().flatten() {
        keys.extend(dict.keys().cloned());
    }

    let mut decisions = Vec::new();
    for key in keys {
        let full_field = format!("{prefix}.{key}");
        let b = base.and_then(|d| d.get(&key)).cloned();
        let o = ours.and_then(|d| d.get(&key)).cloned();
        let t = theirs.and_then(|d| d.get(&key)).cloned();

        if o == b && t == b {
            decisions.push(DictEntryDecision::Resolved { key, value: b });
        } else if o == b && t != b {
            counters.auto_accepted_theirs += 1;
            decisions.push(DictEntryDecision::Resolved { key, value: t });
        } else if t == b && o != b {
            counters.preserved_ours += 1;
            decisions.push(DictEntryDecision::Resolved { key, value: o });
        } else if o == t {
            counters.already_consistent += 1;
            decisions.push(DictEntryDecision::Resolved { key, value: o });
        } else if all_none_or_dict(&b, &o, &t) {
            let nested = merge_dictionary_entries(
                rel_path,
                identity,
                display_prim_path,
                &full_field,
                as_dict(&b),
                as_dict(&o),
                as_dict(&t),
                counters,
                conflicts,
            );
            decisions.push(DictEntryDecision::Nested {
                key,
                entries: nested,
            });
        } else {
            let kind = if full_field.starts_with("customData.nemeton.")
                && matches!(key.as_str(), "id" | "role" | "source")
            {
                ReimportConflictKind::TypeOrRelationshipConflict
            } else {
                ReimportConflictKind::FieldBothModified
            };
            let conflict_id = deterministic_conflict_id(
                rel_path,
                &identity.sort_label(),
                Some(&full_field),
                kind,
            );
            let allowed_choices = if b.is_some() {
                vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                    ReimportConflictChoice::KeepBase,
                ]
            } else {
                vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                ]
            };
            conflicts.push(ReimportConflictItem {
                conflict_id: conflict_id.clone(),
                kind,
                entity_key: identity.entity_key(),
                prim_path: display_prim_path.to_owned(),
                layer_path: rel_path.to_owned(),
                field_name: Some(full_field.clone()),
                summary: format!(
                    "Metadata entry '{full_field}' on '{display_prim_path}' was modified differently locally and in incoming source."
                ),
                base_summary: b.as_ref().map(summarize_value),
                ours_summary: o.as_ref().map(summarize_value),
                theirs_summary: t.as_ref().map(summarize_value),
                allowed_choices,
            });
            decisions.push(DictEntryDecision::Conflict {
                key,
                conflict_id,
                base: b,
                ours: o,
                theirs: t,
            });
        }
    }
    decisions
}

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_prim_properties(
    rel_path: &str,
    identity: &PrimIdentity,
    display_prim_path: &str,
    base_data: &dyn AbstractData,
    bp: &SdfPath,
    ours_data: &dyn AbstractData,
    op: &SdfPath,
    theirs_data: &dyn AbstractData,
    tp: &SdfPath,
    ours_geom_outcome: Option<&GeometryEquivalenceOutcome>,
    theirs_geom_outcome: Option<&GeometryEquivalenceOutcome>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Result<Vec<PropertyMergePlan>> {
    let base_props = collect_prim_property_specs(base_data, bp)?;
    let ours_props = collect_prim_property_specs(ours_data, op)?;
    let theirs_props = collect_prim_property_specs(theirs_data, tp)?;

    let mut all_props = BTreeSet::new();
    all_props.extend(base_props.keys().cloned());
    all_props.extend(ours_props.keys().cloned());
    all_props.extend(theirs_props.keys().cloned());

    let mut geom_props = Vec::new();
    let mut non_geom_props = Vec::new();
    for prop_name in all_props {
        if is_mesh_geometry_property(&prop_name) {
            geom_props.push(prop_name);
        } else {
            non_geom_props.push(prop_name);
        }
    }

    let mut plans = Vec::new();
    if !geom_props.is_empty() {
        merge_geometry_property_group(
            rel_path,
            identity,
            display_prim_path,
            &geom_props,
            &base_props,
            bp,
            &ours_props,
            op,
            &theirs_props,
            tp,
            ours_geom_outcome,
            theirs_geom_outcome,
            counters,
            conflicts,
            &mut plans,
        );
    }

    for prop_name in non_geom_props {
        let b = base_props.get(&prop_name);
        let o = ours_props.get(&prop_name);
        let t = theirs_props.get(&prop_name);

        if o == b && t == b {
            if b.is_some() {
                plans.push(PropertyMergePlan::Whole {
                    prop_name,
                    side: MergeSide::Base,
                    source_prim_path: bp.as_str().to_owned(),
                });
            }
            continue;
        }

        if o == b && t != b {
            counters.auto_accepted_theirs += 1;
            if t.is_some() {
                plans.push(PropertyMergePlan::Whole {
                    prop_name,
                    side: MergeSide::Theirs,
                    source_prim_path: tp.as_str().to_owned(),
                });
            }
            continue;
        }

        if t == b && o != b {
            counters.preserved_ours += 1;
            if o.is_some() {
                plans.push(PropertyMergePlan::Whole {
                    prop_name,
                    side: MergeSide::Ours,
                    source_prim_path: op.as_str().to_owned(),
                });
            }
            continue;
        }

        if o == t {
            counters.already_consistent += 1;
            if o.is_some() {
                plans.push(PropertyMergePlan::Whole {
                    prop_name,
                    side: MergeSide::Ours,
                    source_prim_path: op.as_str().to_owned(),
                });
            }
            continue;
        }

        match (b, o, t) {
            (Some(b_snap), Some(o_snap), Some(t_snap)) if o_snap.spec_type == t_snap.spec_type => {
                let mut prop_field_names = BTreeSet::new();
                prop_field_names.extend(b_snap.fields.keys().cloned());
                prop_field_names.extend(o_snap.fields.keys().cloned());
                prop_field_names.extend(t_snap.fields.keys().cloned());

                let mut field_decisions = Vec::new();
                for field_key in prop_field_names {
                    let fb = b_snap.fields.get(&field_key).cloned();
                    let fo = o_snap.fields.get(&field_key).cloned();
                    let ft = t_snap.fields.get(&field_key).cloned();
                    let qualified_field = if field_key == FieldKey::Default.as_str() {
                        prop_name.clone()
                    } else {
                        format!("{prop_name}.{field_key}")
                    };
                    if field_key == FieldKey::CustomData.as_str() && all_none_or_dict(&fb, &fo, &ft)
                    {
                        let entries = merge_dictionary_entries(
                            rel_path,
                            identity,
                            display_prim_path,
                            &qualified_field,
                            as_dict(&fb),
                            as_dict(&fo),
                            as_dict(&ft),
                            counters,
                            conflicts,
                        );
                        field_decisions.push(FieldMergeDecision::MergedDictionary {
                            field_name: field_key,
                            entries,
                        });
                    } else {
                        let mut decision = decide_single_field(
                            rel_path,
                            identity,
                            display_prim_path,
                            &qualified_field,
                            fb,
                            fo,
                            ft,
                            o_snap.spec_type == SpecType::Relationship,
                            counters,
                            conflicts,
                        );
                        match &mut decision {
                            FieldMergeDecision::Resolved { field_name, .. }
                            | FieldMergeDecision::Conflict { field_name, .. }
                            | FieldMergeDecision::MergedDictionary { field_name, .. } => {
                                *field_name = field_key;
                            }
                        }
                        field_decisions.push(decision);
                    }
                }
                plans.push(PropertyMergePlan::MergedFields {
                    prop_name,
                    spec_type: o_snap.spec_type,
                    fields: field_decisions,
                });
            }
            _ => {
                let kind = match (b, o, t) {
                    (None, Some(_), Some(_)) => ReimportConflictKind::CreateCollision,
                    (Some(_), None, Some(_)) => ReimportConflictKind::DeleteModifyLocalDeleted,
                    (Some(_), Some(_), None) => ReimportConflictKind::DeleteModifySourceDeleted,
                    _ => ReimportConflictKind::TypeOrRelationshipConflict,
                };
                let allowed_choices = if b.is_some() {
                    vec![
                        ReimportConflictChoice::KeepOurs,
                        ReimportConflictChoice::AcceptTheirs,
                        ReimportConflictChoice::KeepBase,
                    ]
                } else {
                    vec![
                        ReimportConflictChoice::KeepOurs,
                        ReimportConflictChoice::AcceptTheirs,
                    ]
                };
                let conflict_id = deterministic_conflict_id(
                    rel_path,
                    &identity.sort_label(),
                    Some(&prop_name),
                    kind,
                );
                conflicts.push(ReimportConflictItem {
                    conflict_id: conflict_id.clone(),
                    kind,
                    entity_key: identity.entity_key(),
                    prim_path: display_prim_path.to_owned(),
                    layer_path: rel_path.to_owned(),
                    field_name: Some(prop_name.clone()),
                    summary: format!(
                        "Property '{prop_name}' on '{display_prim_path}' diverged between local edits and incoming source."
                    ),
                    base_summary: b.map(summarize_property_snapshot),
                    ours_summary: o.map(summarize_property_snapshot),
                    theirs_summary: t.map(summarize_property_snapshot),
                    allowed_choices,
                });
                plans.push(PropertyMergePlan::WholeConflict {
                    prop_name,
                    conflict_id,
                    base: b.map(|_| bp.as_str().to_owned()),
                    ours: o.map(|_| op.as_str().to_owned()),
                    theirs: t.map(|_| tp.as_str().to_owned()),
                });
            }
        }
    }

    Ok(plans)
}

#[allow(clippy::too_many_arguments)]
fn merge_geometry_property_group(
    rel_path: &str,
    identity: &PrimIdentity,
    display_prim_path: &str,
    geom_props: &[String],
    base_props: &BTreeMap<String, PropertySnapshot>,
    bp: &SdfPath,
    ours_props: &BTreeMap<String, PropertySnapshot>,
    op: &SdfPath,
    theirs_props: &BTreeMap<String, PropertySnapshot>,
    tp: &SdfPath,
    ours_geom_outcome: Option<&GeometryEquivalenceOutcome>,
    theirs_geom_outcome: Option<&GeometryEquivalenceOutcome>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
    plans: &mut Vec<PropertyMergePlan>,
) {
    let ours_geom_differ = geom_props
        .iter()
        .any(|prop| ours_props.get(prop) != base_props.get(prop));
    let theirs_geom_differ = geom_props
        .iter()
        .any(|prop| theirs_props.get(prop) != base_props.get(prop));
    let ours_modified = ours_geom_differ
        || matches!(
            ours_geom_outcome,
            Some(GeometryEquivalenceOutcome::Uncertain { .. })
        );
    let theirs_modified = theirs_geom_differ
        || matches!(
            theirs_geom_outcome,
            Some(GeometryEquivalenceOutcome::Uncertain { .. })
        );
    let ours_equals_theirs = geom_props
        .iter()
        .all(|prop| ours_props.get(prop) == theirs_props.get(prop));

    if !ours_modified && !theirs_modified {
        for prop_name in geom_props {
            if base_props.contains_key(prop_name) {
                plans.push(PropertyMergePlan::Whole {
                    prop_name: prop_name.clone(),
                    side: MergeSide::Base,
                    source_prim_path: bp.as_str().to_owned(),
                });
            }
        }
        return;
    }

    if !ours_modified && theirs_modified {
        if matches!(
            theirs_geom_outcome,
            Some(
                GeometryEquivalenceOutcome::ExactEqual
                    | GeometryEquivalenceOutcome::ProvenEquivalent { .. }
            )
        ) {
            counters.accepted_retessellation += 1;
        } else {
            counters.auto_accepted_theirs += 1;
        }
        for prop_name in geom_props {
            if theirs_props.contains_key(prop_name) {
                plans.push(PropertyMergePlan::Whole {
                    prop_name: prop_name.clone(),
                    side: MergeSide::Theirs,
                    source_prim_path: tp.as_str().to_owned(),
                });
            }
        }
        return;
    }

    if ours_modified && !theirs_modified {
        counters.preserved_ours += 1;
        for prop_name in geom_props {
            if ours_props.contains_key(prop_name) {
                plans.push(PropertyMergePlan::Whole {
                    prop_name: prop_name.clone(),
                    side: MergeSide::Ours,
                    source_prim_path: op.as_str().to_owned(),
                });
            }
        }
        return;
    }

    if ours_equals_theirs {
        counters.already_consistent += 1;
        for prop_name in geom_props {
            if ours_props.contains_key(prop_name) {
                plans.push(PropertyMergePlan::Whole {
                    prop_name: prop_name.clone(),
                    side: MergeSide::Ours,
                    source_prim_path: op.as_str().to_owned(),
                });
            }
        }
        return;
    }

    let conflict_id = deterministic_conflict_id(
        rel_path,
        &identity.sort_label(),
        Some("@geometry"),
        ReimportConflictKind::UncertainGeometry,
    );
    let has_any_base = geom_props.iter().any(|prop| base_props.contains_key(prop));
    let allowed_choices = if has_any_base {
        vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
            ReimportConflictChoice::KeepBase,
        ]
    } else {
        vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
        ]
    };
    conflicts.push(ReimportConflictItem {
        conflict_id: conflict_id.clone(),
        kind: ReimportConflictKind::UncertainGeometry,
        entity_key: identity.entity_key(),
        prim_path: display_prim_path.to_owned(),
        layer_path: rel_path.to_owned(),
        field_name: Some("@geometry".to_owned()),
        summary: format!(
            "Geometry properties on '{display_prim_path}' were modified both locally and in incoming source."
        ),
        base_summary: summarize_geometry_group(base_props, geom_props),
        ours_summary: summarize_geometry_group(ours_props, geom_props),
        theirs_summary: summarize_geometry_group(theirs_props, geom_props),
        allowed_choices,
    });
    for prop_name in geom_props {
        plans.push(PropertyMergePlan::WholeConflict {
            prop_name: prop_name.clone(),
            conflict_id: conflict_id.clone(),
            base: base_props
                .contains_key(prop_name)
                .then(|| bp.as_str().to_owned()),
            ours: ours_props
                .contains_key(prop_name)
                .then(|| op.as_str().to_owned()),
            theirs: theirs_props
                .contains_key(prop_name)
                .then(|| tp.as_str().to_owned()),
        });
    }
}

fn summarize_geometry_group(
    props: &BTreeMap<String, PropertySnapshot>,
    geom_props: &[String],
) -> Option<String> {
    let present: Vec<&str> = geom_props
        .iter()
        .filter(|prop| props.contains_key(prop.as_str()))
        .map(String::as_str)
        .collect();
    if present.is_empty() {
        return None;
    }

    let points_len = props
        .get("points")
        .and_then(|snap| snap.fields.get(FieldKey::Default.as_str()))
        .and_then(|value| match value {
            Value::Vec3fVec(items) => Some(items.len()),
            Value::Vec3dVec(items) => Some(items.len()),
            _ => None,
        });
    let faces_len = props
        .get("faceVertexCounts")
        .and_then(|snap| snap.fields.get(FieldKey::Default.as_str()))
        .and_then(|value| match value {
            Value::IntVec(items) => Some(items.len()),
            _ => None,
        });

    let raw = match (points_len, faces_len) {
        (Some(points), Some(faces)) => {
            format!("{points} points, {faces} faces ({})", present.join(", "))
        }
        (Some(points), None) => format!("{points} points ({})", present.join(", ")),
        (None, Some(faces)) => format!("{faces} faces ({})", present.join(", ")),
        (None, None) => present.join(", "),
    };
    if raw.chars().count() > 96 {
        let prefix: String = raw.chars().take(93).collect();
        Some(format!("{prefix}..."))
    } else {
        Some(raw)
    }
}

#[allow(clippy::too_many_arguments)]
fn decide_single_field(
    rel_path: &str,
    identity: &PrimIdentity,
    display_prim_path: &str,
    field_name: &str,
    base: Option<Value>,
    ours: Option<Value>,
    theirs: Option<Value>,
    is_relationship: bool,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> FieldMergeDecision {
    if ours == base && theirs == base {
        return FieldMergeDecision::Resolved {
            field_name: field_name.to_owned(),
            value: base,
        };
    }
    if ours == base && theirs != base {
        counters.auto_accepted_theirs += 1;
        return FieldMergeDecision::Resolved {
            field_name: field_name.to_owned(),
            value: theirs,
        };
    }
    if theirs == base && ours != base {
        counters.preserved_ours += 1;
        return FieldMergeDecision::Resolved {
            field_name: field_name.to_owned(),
            value: ours,
        };
    }
    if ours == theirs {
        counters.already_consistent += 1;
        return FieldMergeDecision::Resolved {
            field_name: field_name.to_owned(),
            value: ours,
        };
    }

    let kind = classify_field_conflict(field_name, is_relationship, ours.as_ref(), theirs.as_ref());
    let conflict_id =
        deterministic_conflict_id(rel_path, &identity.sort_label(), Some(field_name), kind);
    let allowed_choices = if base.is_some() {
        vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
            ReimportConflictChoice::KeepBase,
        ]
    } else {
        vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
        ]
    };
    conflicts.push(ReimportConflictItem {
        conflict_id: conflict_id.clone(),
        kind,
        entity_key: identity.entity_key(),
        prim_path: display_prim_path.to_owned(),
        layer_path: rel_path.to_owned(),
        field_name: Some(field_name.to_owned()),
        summary: format!(
            "Field '{field_name}' on '{display_prim_path}' was modified differently locally and in incoming source."
        ),
        base_summary: base.as_ref().map(summarize_value),
        ours_summary: ours.as_ref().map(summarize_value),
        theirs_summary: theirs.as_ref().map(summarize_value),
        allowed_choices,
    });
    FieldMergeDecision::Conflict {
        field_name: field_name.to_owned(),
        conflict_id,
        base,
        ours,
        theirs,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_variant_specs(
    rel_path: &str,
    base_data: &dyn AbstractData,
    base_variants: &BTreeSet<SdfPath>,
    ours_data: &dyn AbstractData,
    ours_variants: &BTreeSet<SdfPath>,
    theirs_data: &dyn AbstractData,
    theirs_variants: &BTreeSet<SdfPath>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Result<Vec<VariantSpecPlan>> {
    let mut all_paths = BTreeSet::new();
    all_paths.extend(base_variants.iter().cloned());
    all_paths.extend(ours_variants.iter().cloned());
    all_paths.extend(theirs_variants.iter().cloned());

    let mut plans = Vec::new();
    for path in all_paths {
        let b = snapshot_single_spec(base_data, &path)?;
        let o = snapshot_single_spec(ours_data, &path)?;
        let t = snapshot_single_spec(theirs_data, &path)?;

        if o == b && t == b {
            if b.is_some() {
                plans.push(VariantSpecPlan::Whole {
                    path: path.as_str().to_owned(),
                    side: MergeSide::Base,
                });
            }
        } else if o == b && t != b {
            counters.auto_accepted_theirs += 1;
            if t.is_some() {
                plans.push(VariantSpecPlan::Whole {
                    path: path.as_str().to_owned(),
                    side: MergeSide::Theirs,
                });
            }
        } else if t == b && o != b {
            counters.preserved_ours += 1;
            if o.is_some() {
                plans.push(VariantSpecPlan::Whole {
                    path: path.as_str().to_owned(),
                    side: MergeSide::Ours,
                });
            }
        } else if o == t {
            counters.already_consistent += 1;
            if o.is_some() {
                plans.push(VariantSpecPlan::Whole {
                    path: path.as_str().to_owned(),
                    side: MergeSide::Ours,
                });
            }
        } else {
            let kind = ReimportConflictKind::CompositionOrOrderingConflict;
            let conflict_id = deterministic_conflict_id(rel_path, path.as_str(), None, kind);
            let allowed_choices = if b.is_some() {
                vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                    ReimportConflictChoice::KeepBase,
                ]
            } else {
                vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                ]
            };
            conflicts.push(ReimportConflictItem {
                conflict_id: conflict_id.clone(),
                kind,
                entity_key: None,
                prim_path: path.as_str().to_owned(),
                layer_path: rel_path.to_owned(),
                field_name: None,
                summary: format!(
                    "Variant specification '{}' diverged between local edits and incoming source.",
                    path.as_str()
                ),
                base_summary: b.as_ref().map(|_| "authored".to_owned()),
                ours_summary: o.as_ref().map(|_| "authored".to_owned()),
                theirs_summary: t.as_ref().map(|_| "authored".to_owned()),
                allowed_choices,
            });
            plans.push(VariantSpecPlan::Conflict {
                path: path.as_str().to_owned(),
                conflict_id,
                has_base: b.is_some(),
                has_ours: o.is_some(),
                has_theirs: t.is_some(),
            });
        }
    }
    Ok(plans)
}
