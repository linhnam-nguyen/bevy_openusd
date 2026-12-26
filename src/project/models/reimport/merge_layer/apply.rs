//! Application of analyzed three-way merge plans into a staged closure directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use openusd::sdf::{
    AbstractData, ChildrenKey, FieldKey, Layer, Path as SdfPath, SpecType, Specifier,
};
use openusd::tf::Token;
use openusd::vt::{Dictionary, Value};
use project_protocol::ReimportConflictChoice;

use super::sdf_ops::{
    compute_changed_relative_paths, copy_closure_file, copy_property_spec, copy_single_spec,
    copy_whole_prim_and_props, open_usda_layer, order_children,
};
use super::{
    DictEntryDecision, FieldMergeDecision, FileMergePlan, MergeSide, NemetonKey, PathDecision,
    PrimMergePlan, PropertyMergePlan, ThreeWayClosureAnalysis, UsdaLayerMergePlan, VariantSpecPlan,
    WholePrimOrigin,
};

/// Applies the analyzed three-way merge decisions and validated conflict
/// resolutions into `output_dir`, returning the sorted relative paths whose
/// contents changed compared to `ours_dir`.
pub(in crate::project::models::reimport) fn apply_three_way_merge(
    base_dir: &Path,
    ours_dir: &Path,
    theirs_dir: &Path,
    analysis: &ThreeWayClosureAnalysis,
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
    output_dir: &Path,
) -> Result<Vec<String>> {
    fs::create_dir_all(output_dir)
        .with_context(|| format!("create merged closure directory {}", output_dir.display()))?;

    for plan in &analysis.file_plans {
        match plan {
            FileMergePlan::KeepOurs(rel_path) => {
                copy_closure_file(ours_dir, output_dir, rel_path)?;
            }
            FileMergePlan::TakeTheirs(rel_path) => {
                copy_closure_file(theirs_dir, output_dir, rel_path)?;
            }
            FileMergePlan::Delete => {}
            FileMergePlan::ConflictWholeFile {
                rel_path,
                conflict_id,
                has_base,
                has_ours,
                has_theirs,
            } => {
                let choice = resolutions
                    .get(conflict_id)
                    .copied()
                    .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
                match choice {
                    ReimportConflictChoice::KeepOurs if *has_ours => {
                        copy_closure_file(ours_dir, output_dir, rel_path)?;
                    }
                    ReimportConflictChoice::AcceptTheirs if *has_theirs => {
                        copy_closure_file(theirs_dir, output_dir, rel_path)?;
                    }
                    ReimportConflictChoice::KeepBase if *has_base => {
                        copy_closure_file(base_dir, output_dir, rel_path)?;
                    }
                    _ => {}
                }
            }
            FileMergePlan::MergeUsda(layer_plan) => {
                apply_usda_layer_merge(
                    base_dir,
                    ours_dir,
                    theirs_dir,
                    layer_plan,
                    resolutions,
                    output_dir,
                )?;
            }
        }
    }

    compute_changed_relative_paths(ours_dir, output_dir)
}

fn apply_usda_layer_merge(
    base_dir: &Path,
    ours_dir: &Path,
    theirs_dir: &Path,
    plan: &UsdaLayerMergePlan,
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
    output_dir: &Path,
) -> Result<()> {
    let base_layer = open_usda_layer(&base_dir.join(&plan.rel_path))?;
    let ours_layer = open_usda_layer(&ours_dir.join(&plan.rel_path))?;
    let theirs_layer = open_usda_layer(&theirs_dir.join(&plan.rel_path))?;

    let base_data = base_layer.data();
    let ours_data = ours_layer.data();
    let theirs_data = theirs_layer.data();

    let mut skip_plan_indices = BTreeSet::new();
    for collision in &plan.path_collisions {
        let choice = resolutions
            .get(&collision.conflict_id)
            .copied()
            .with_context(|| {
                format!(
                    "missing resolution for conflict '{}'",
                    collision.conflict_id
                )
            })?;
        match choice {
            ReimportConflictChoice::KeepOurs => {
                skip_plan_indices.extend(collision.theirs_plan_indices.iter().copied());
            }
            ReimportConflictChoice::AcceptTheirs => {
                skip_plan_indices.extend(collision.ours_plan_indices.iter().copied());
            }
            ReimportConflictChoice::KeepBase => {
                skip_plan_indices.extend(collision.ours_plan_indices.iter().copied());
                skip_plan_indices.extend(collision.theirs_plan_indices.iter().copied());
            }
        }
    }

    let mut resolved_nemeton_paths: BTreeMap<NemetonKey, String> = BTreeMap::new();
    for (index, prim_plan) in plan.prim_plans.iter().enumerate() {
        if skip_plan_indices.contains(&index) {
            continue;
        }
        if let PrimMergePlan::MergedPrim {
            nemeton_key: Some(key),
            path_decision,
            ..
        } = prim_plan
        {
            let target =
                match path_decision {
                    PathDecision::Fixed { path, .. } => path.clone(),
                    PathDecision::Conflict {
                        conflict_id,
                        base_path,
                        ours_path,
                        theirs_path,
                    } => match resolutions.get(conflict_id).copied().with_context(|| {
                        format!("missing resolution for conflict '{conflict_id}'")
                    })? {
                        ReimportConflictChoice::KeepOurs => ours_path.clone(),
                        ReimportConflictChoice::AcceptTheirs => theirs_path.clone(),
                        ReimportConflictChoice::KeepBase => base_path.clone(),
                    },
                    PathDecision::UnderAncestor { .. } => continue,
                };
            resolved_nemeton_paths.insert(key.clone(), target);
        }
    }

    let mut output_layer = Layer::new_anonymous(&plan.rel_path);
    let mut surviving_prims: BTreeSet<SdfPath> = BTreeSet::new();
    let mut surviving_props_by_prim: BTreeMap<SdfPath, BTreeSet<String>> = BTreeMap::new();

    let mut edit_error: Option<anyhow::Error> = None;
    output_layer
        .edit(|edit| {
            let out = edit.data_mut();
            let root = SdfPath::abs_root();
            if let Err(err) =
                apply_field_decisions(out, &root, &plan.pseudo_root_fields, resolutions)
            {
                edit_error = Some(err);
                return Ok(());
            }

            for (index, prim_plan) in plan.prim_plans.iter().enumerate() {
                if skip_plan_indices.contains(&index) {
                    continue;
                }
                let res = apply_prim_plan(
                    base_data,
                    ours_data,
                    theirs_data,
                    out,
                    prim_plan,
                    &resolved_nemeton_paths,
                    resolutions,
                    &mut surviving_prims,
                    &mut surviving_props_by_prim,
                );
                if let Err(err) = res {
                    edit_error = Some(err);
                    return Ok(());
                }
            }

            ensure_ancestor_prim_specs(out, &mut surviving_prims);
            write_children_orders(out, plan, &surviving_prims, &surviving_props_by_prim);

            if let Err(err) = apply_variant_plans(
                base_data,
                ours_data,
                theirs_data,
                out,
                &plan.variant_plans,
                resolutions,
            ) {
                edit_error = Some(err);
                return Ok(());
            }

            Ok(())
        })
        .with_context(|| format!("apply merged edits to layer '{}'", plan.rel_path))?;

    if let Some(err) = edit_error {
        return Err(err);
    }

    let destination = output_dir.join(&plan.rel_path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let dest_str = destination
        .to_str()
        .context("merged USDA output path must be valid UTF-8")?;
    output_layer
        .export_as_usda(dest_str)
        .with_context(|| format!("export merged layer '{}'", destination.display()))?;
    Ok(())
}

fn resolve_path_decision(
    decision: &PathDecision,
    resolved_nemeton_paths: &BTreeMap<NemetonKey, String>,
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
) -> Result<Option<String>> {
    match decision {
        PathDecision::Fixed { path, .. } => Ok(Some(path.clone())),
        PathDecision::Conflict {
            conflict_id,
            base_path,
            ours_path,
            theirs_path,
        } => {
            let choice = resolutions
                .get(conflict_id)
                .copied()
                .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
            Ok(Some(match choice {
                ReimportConflictChoice::KeepOurs => ours_path.clone(),
                ReimportConflictChoice::AcceptTheirs => theirs_path.clone(),
                ReimportConflictChoice::KeepBase => base_path.clone(),
            }))
        }
        PathDecision::UnderAncestor {
            ancestor,
            relative_subpath,
        } => Ok(resolved_nemeton_paths
            .get(ancestor)
            .map(|ancestor_path| format!("{ancestor_path}{relative_subpath}"))),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_prim_plan(
    base_data: &dyn AbstractData,
    ours_data: &dyn AbstractData,
    theirs_data: &dyn AbstractData,
    out: &mut dyn AbstractData,
    prim_plan: &PrimMergePlan,
    resolved_nemeton_paths: &BTreeMap<NemetonKey, String>,
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
    surviving_prims: &mut BTreeSet<SdfPath>,
    surviving_props_by_prim: &mut BTreeMap<SdfPath, BTreeSet<String>>,
) -> Result<()> {
    match prim_plan {
        PrimMergePlan::WholePrim {
            path_decision,
            origin,
            source_path,
        } => {
            let Some(target_str) =
                resolve_path_decision(path_decision, resolved_nemeton_paths, resolutions)?
            else {
                return Ok(());
            };
            let source_data = match origin {
                WholePrimOrigin::CreatedByOurs | WholePrimOrigin::CreatedByBothConsistent => {
                    ours_data
                }
                WholePrimOrigin::CreatedByTheirs => theirs_data,
            };
            let src = SdfPath::new(source_path)?;
            let dst = SdfPath::new(&target_str)?;
            copy_whole_prim_and_props(
                source_data,
                &src,
                out,
                &dst,
                surviving_prims,
                surviving_props_by_prim,
            )?;
        }
        PrimMergePlan::WholePrimConflict {
            conflict_id,
            base,
            ours,
            theirs,
            target_path_override,
        } => {
            let choice = resolutions
                .get(conflict_id)
                .copied()
                .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
            let chosen = match choice {
                ReimportConflictChoice::KeepOurs => ours.as_deref().map(|p| (ours_data, p)),
                ReimportConflictChoice::AcceptTheirs => theirs.as_deref().map(|p| (theirs_data, p)),
                ReimportConflictChoice::KeepBase => base.as_deref().map(|p| (base_data, p)),
            };
            if let Some((source_data, src_str)) = chosen {
                let dst_str = match target_path_override {
                    Some(decision) => {
                        let Some(resolved) =
                            resolve_path_decision(decision, resolved_nemeton_paths, resolutions)?
                        else {
                            return Ok(());
                        };
                        resolved
                    }
                    None => src_str.to_owned(),
                };
                let src = SdfPath::new(src_str)?;
                let dst = SdfPath::new(&dst_str)?;
                copy_whole_prim_and_props(
                    source_data,
                    &src,
                    out,
                    &dst,
                    surviving_prims,
                    surviving_props_by_prim,
                )?;
            }
        }
        PrimMergePlan::MergedPrim {
            path_decision,
            prim_fields,
            properties,
            ..
        } => {
            let Some(target_str) =
                resolve_path_decision(path_decision, resolved_nemeton_paths, resolutions)?
            else {
                return Ok(());
            };
            let dst = SdfPath::new(&target_str)?;
            out.create_spec(dst.clone(), SpecType::Prim);
            surviving_prims.insert(dst.clone());
            apply_field_decisions(out, &dst, prim_fields, resolutions)?;

            for prop_plan in properties {
                apply_property_plan(
                    base_data,
                    ours_data,
                    theirs_data,
                    out,
                    &dst,
                    prop_plan,
                    resolutions,
                    surviving_props_by_prim,
                )?;
            }
        }
    }
    Ok(())
}

fn ensure_ancestor_prim_specs(out: &mut dyn AbstractData, surviving_prims: &mut BTreeSet<SdfPath>) {
    let existing: Vec<SdfPath> = surviving_prims.iter().cloned().collect();
    for prim_path in existing {
        for ancestor in prim_path.strict_ancestors_below_root() {
            if !surviving_prims.contains(&ancestor) {
                out.create_spec(ancestor.clone(), SpecType::Prim);
                out.set_field(
                    &ancestor,
                    FieldKey::Specifier.as_str(),
                    Value::Specifier(Specifier::Over),
                );
                surviving_prims.insert(ancestor);
            }
        }
    }
}

fn write_children_orders(
    out: &mut dyn AbstractData,
    plan: &UsdaLayerMergePlan,
    surviving_prims: &BTreeSet<SdfPath>,
    surviving_props_by_prim: &BTreeMap<SdfPath, BTreeSet<String>>,
) {
    let mut children_by_parent: BTreeMap<SdfPath, BTreeSet<String>> = BTreeMap::new();
    for prim_path in surviving_prims {
        if let (Some(parent), Some(name)) = (prim_path.parent(), prim_path.name()) {
            children_by_parent
                .entry(parent)
                .or_default()
                .insert(name.to_owned());
        }
    }
    for (parent_path, child_set) in children_by_parent {
        let ordered = order_children(
            &child_set,
            plan.ours_prim_children_order.get(parent_path.as_str()),
            plan.theirs_prim_children_order.get(parent_path.as_str()),
        );
        if !ordered.is_empty() {
            let tokens = ordered.into_iter().map(Token::from).collect();
            out.set_field(
                &parent_path,
                ChildrenKey::PrimChildren.as_str(),
                Value::TokenVec(tokens),
            );
        }
    }
    for (prim_path, prop_set) in surviving_props_by_prim {
        let ordered = order_children(
            prop_set,
            plan.ours_prop_children_order.get(prim_path.as_str()),
            plan.theirs_prop_children_order.get(prim_path.as_str()),
        );
        if !ordered.is_empty() {
            let tokens = ordered.into_iter().map(Token::from).collect();
            out.set_field(
                prim_path,
                ChildrenKey::PropertyChildren.as_str(),
                Value::TokenVec(tokens),
            );
        }
    }
}

fn apply_variant_plans(
    base_data: &dyn AbstractData,
    ours_data: &dyn AbstractData,
    theirs_data: &dyn AbstractData,
    out: &mut dyn AbstractData,
    variant_plans: &[VariantSpecPlan],
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
) -> Result<()> {
    for variant_plan in variant_plans {
        let chosen = match variant_plan {
            VariantSpecPlan::Whole { path, side } => Some((
                select_side_data(*side, base_data, ours_data, theirs_data),
                path.as_str(),
            )),
            VariantSpecPlan::Conflict {
                path,
                conflict_id,
                has_base,
                has_ours,
                has_theirs,
            } => {
                let choice = resolutions
                    .get(conflict_id)
                    .copied()
                    .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
                match choice {
                    ReimportConflictChoice::KeepOurs if *has_ours => {
                        Some((ours_data, path.as_str()))
                    }
                    ReimportConflictChoice::AcceptTheirs if *has_theirs => {
                        Some((theirs_data, path.as_str()))
                    }
                    ReimportConflictChoice::KeepBase if *has_base => {
                        Some((base_data, path.as_str()))
                    }
                    _ => None,
                }
            }
        };
        if let Some((source_data, path_str)) = chosen {
            copy_single_spec(source_data, out, path_str)?;
        }
    }
    Ok(())
}

fn apply_field_decisions(
    out: &mut dyn AbstractData,
    path: &SdfPath,
    decisions: &[FieldMergeDecision],
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
) -> Result<()> {
    for decision in decisions {
        match decision {
            FieldMergeDecision::Resolved {
                field_name,
                value: Some(value),
            } => {
                out.set_field(path, field_name, value.clone());
            }
            FieldMergeDecision::Resolved { value: None, .. } => {}
            FieldMergeDecision::Conflict {
                field_name,
                conflict_id,
                base,
                ours,
                theirs,
            } => {
                let choice = resolutions
                    .get(conflict_id)
                    .copied()
                    .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
                let chosen = match choice {
                    ReimportConflictChoice::KeepOurs => ours,
                    ReimportConflictChoice::AcceptTheirs => theirs,
                    ReimportConflictChoice::KeepBase => base,
                };
                if let Some(value) = chosen {
                    out.set_field(path, field_name, value.clone());
                }
            }
            FieldMergeDecision::MergedDictionary {
                field_name,
                entries,
            } => {
                let dict = resolve_dictionary_entries(entries, resolutions)?;
                if !dict.is_empty() {
                    out.set_field(path, field_name, Value::Dictionary(dict));
                }
            }
        }
    }
    Ok(())
}

fn resolve_dictionary_entries(
    entries: &[DictEntryDecision],
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
) -> Result<Dictionary> {
    let mut dict = Dictionary::new();
    for entry in entries {
        match entry {
            DictEntryDecision::Resolved {
                key,
                value: Some(value),
            } => {
                dict.insert(key.clone(), value.clone());
            }
            DictEntryDecision::Resolved { value: None, .. } => {}
            DictEntryDecision::Conflict {
                key,
                conflict_id,
                base,
                ours,
                theirs,
            } => {
                let choice = resolutions
                    .get(conflict_id)
                    .copied()
                    .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
                let chosen = match choice {
                    ReimportConflictChoice::KeepOurs => ours,
                    ReimportConflictChoice::AcceptTheirs => theirs,
                    ReimportConflictChoice::KeepBase => base,
                };
                if let Some(value) = chosen {
                    dict.insert(key.clone(), value.clone());
                }
            }
            DictEntryDecision::Nested { key, entries } => {
                let nested = resolve_dictionary_entries(entries, resolutions)?;
                if !nested.is_empty() {
                    dict.insert(key.clone(), Value::Dictionary(nested));
                }
            }
        }
    }
    Ok(dict)
}

#[allow(clippy::too_many_arguments)]
fn apply_property_plan(
    base_data: &dyn AbstractData,
    ours_data: &dyn AbstractData,
    theirs_data: &dyn AbstractData,
    out: &mut dyn AbstractData,
    target_prim: &SdfPath,
    plan: &PropertyMergePlan,
    resolutions: &BTreeMap<String, ReimportConflictChoice>,
    surviving_props: &mut BTreeMap<SdfPath, BTreeSet<String>>,
) -> Result<()> {
    match plan {
        PropertyMergePlan::Whole {
            prop_name,
            side,
            source_prim_path,
        } => {
            let source_data = select_side_data(*side, base_data, ours_data, theirs_data);
            let src_prim = SdfPath::new(source_prim_path)?;
            copy_property_spec(
                source_data,
                &src_prim,
                out,
                target_prim,
                prop_name,
                surviving_props,
            )?;
        }
        PropertyMergePlan::WholeConflict {
            prop_name,
            conflict_id,
            base,
            ours,
            theirs,
        } => {
            let choice = resolutions
                .get(conflict_id)
                .copied()
                .with_context(|| format!("missing resolution for conflict '{conflict_id}'"))?;
            let chosen = match choice {
                ReimportConflictChoice::KeepOurs => ours.as_deref().map(|p| (ours_data, p)),
                ReimportConflictChoice::AcceptTheirs => theirs.as_deref().map(|p| (theirs_data, p)),
                ReimportConflictChoice::KeepBase => base.as_deref().map(|p| (base_data, p)),
            };
            if let Some((source_data, src_str)) = chosen {
                let src_prim = SdfPath::new(src_str)?;
                copy_property_spec(
                    source_data,
                    &src_prim,
                    out,
                    target_prim,
                    prop_name,
                    surviving_props,
                )?;
            }
        }
        PropertyMergePlan::MergedFields {
            prop_name,
            spec_type,
            fields,
        } => {
            let prop_path = target_prim.append_property(prop_name.as_str())?;
            out.create_spec(prop_path.clone(), *spec_type);
            apply_field_decisions(out, &prop_path, fields, resolutions)?;
            surviving_props
                .entry(target_prim.clone())
                .or_default()
                .insert(prop_name.clone());
        }
    }
    Ok(())
}

fn select_side_data<'a>(
    side: MergeSide,
    base: &'a dyn AbstractData,
    ours: &'a dyn AbstractData,
    theirs: &'a dyn AbstractData,
) -> &'a dyn AbstractData {
    match side {
        MergeSide::Base => base,
        MergeSide::Ours => ours,
        MergeSide::Theirs => theirs,
    }
}
