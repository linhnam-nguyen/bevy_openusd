//! Closure-level and per-layer three-way analysis for Model reimport.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use openusd::sdf::Path as SdfPath;
use project_protocol::{
    ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind, SemanticComparisonResult,
};

use super::collisions::detect_target_path_collisions;
use super::fields::{merge_prim_properties, merge_spec_fields, merge_variant_specs};
use super::sdf_ops::{
    collect_closure_map, deterministic_conflict_id, index_layer, open_usda_layer,
};
use super::subtree::collect_whole_prim_conflict_roots;
use super::{
    FileMergePlan, GeometryEquivalenceIndex, MergeCounters, NemetonKey, PathDecision,
    PathMoveOrigin, PrimIdentity, PrimMergePlan, ThreeWayClosureAnalysis, UsdaLayerMergePlan,
    WholePrimOrigin,
};

const CAD_PROVENANCE_FILENAME: &str = ".nemeton-cad-import.json";

enum UsdaLayerAnalysisOutcome {
    Analyzed(UsdaLayerMergePlan),
    Blocked(String),
}

/// Computes an identity-aware three-way merge analysis across `base_dir`,
/// `ours_dir`, and `theirs_dir` without mutating any files.
pub(in crate::project::models::reimport) fn analyze_three_way_closures(
    base_dir: &Path,
    ours_dir: &Path,
    theirs_dir: &Path,
    comparison_ours: &SemanticComparisonResult,
    comparison_theirs: &SemanticComparisonResult,
) -> Result<ThreeWayClosureAnalysis> {
    let base_files = collect_closure_map(base_dir)?;
    let ours_files = collect_closure_map(ours_dir)?;
    let theirs_files = collect_closure_map(theirs_dir)?;

    let mut all_paths = BTreeSet::new();
    all_paths.extend(base_files.keys().cloned());
    all_paths.extend(ours_files.keys().cloned());
    all_paths.extend(theirs_files.keys().cloned());

    let geom_ours = GeometryEquivalenceIndex::from_comparison(comparison_ours);
    let geom_theirs = GeometryEquivalenceIndex::from_comparison(comparison_theirs);
    let mut counters = MergeCounters::default();
    let mut conflicts = Vec::new();
    let mut file_plans = Vec::new();

    for rel_path in all_paths {
        let base_path = base_files.get(&rel_path);
        let ours_path = ours_files.get(&rel_path);
        let theirs_path = theirs_files.get(&rel_path);

        if rel_path == CAD_PROVENANCE_FILENAME {
            if theirs_path.is_some() {
                file_plans.push(FileMergePlan::TakeTheirs(rel_path));
            } else if ours_path.is_some() {
                file_plans.push(FileMergePlan::KeepOurs(rel_path));
            }
            continue;
        }

        let is_usda = Path::new(&rel_path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"));

        if is_usda && let (Some(bp), Some(op), Some(tp)) = (base_path, ours_path, theirs_path) {
            let base_bytes = fs::read(bp)?;
            let ours_bytes = fs::read(op)?;
            let theirs_bytes = fs::read(tp)?;
            if base_bytes == ours_bytes && base_bytes == theirs_bytes {
                file_plans.push(FileMergePlan::KeepOurs(rel_path));
                continue;
            }
            match analyze_usda_layer(
                &rel_path,
                bp,
                op,
                tp,
                &geom_ours,
                &geom_theirs,
                &mut counters,
                &mut conflicts,
            )? {
                UsdaLayerAnalysisOutcome::Analyzed(plan) => {
                    file_plans.push(FileMergePlan::MergeUsda(plan));
                }
                UsdaLayerAnalysisOutcome::Blocked(reason) => {
                    return Ok(ThreeWayClosureAnalysis {
                        auto_accepted_theirs_count: 0,
                        preserved_ours_count: 0,
                        already_consistent_count: 0,
                        accepted_retessellation_count: 0,
                        conflicts: Vec::new(),
                        blocking_reason: Some(reason),
                        file_plans: Vec::new(),
                    });
                }
            }
            continue;
        }

        analyze_opaque_file(
            &rel_path,
            base_path.map(PathBuf::as_path),
            ours_path.map(PathBuf::as_path),
            theirs_path.map(PathBuf::as_path),
            &mut counters,
            &mut conflicts,
            &mut file_plans,
        )?;
    }

    conflicts.sort_by(|left, right| {
        left.layer_path
            .cmp(&right.layer_path)
            .then_with(|| left.prim_path.cmp(&right.prim_path))
            .then_with(|| left.field_name.cmp(&right.field_name))
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });

    Ok(ThreeWayClosureAnalysis {
        auto_accepted_theirs_count: counters.auto_accepted_theirs,
        preserved_ours_count: counters.preserved_ours,
        already_consistent_count: counters.already_consistent,
        accepted_retessellation_count: counters.accepted_retessellation,
        conflicts,
        blocking_reason: None,
        file_plans,
    })
}

fn analyze_opaque_file(
    rel_path: &str,
    base: Option<&Path>,
    ours: Option<&Path>,
    theirs: Option<&Path>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
    file_plans: &mut Vec<FileMergePlan>,
) -> Result<()> {
    let base_bytes = base.map(fs::read).transpose()?;
    let ours_bytes = ours.map(fs::read).transpose()?;
    let theirs_bytes = theirs.map(fs::read).transpose()?;

    if ours_bytes == base_bytes && theirs_bytes == base_bytes {
        if ours_bytes.is_some() {
            file_plans.push(FileMergePlan::KeepOurs(rel_path.to_owned()));
        }
        return Ok(());
    }
    if ours_bytes == base_bytes && theirs_bytes != base_bytes {
        counters.auto_accepted_theirs += 1;
        if theirs_bytes.is_some() {
            file_plans.push(FileMergePlan::TakeTheirs(rel_path.to_owned()));
        } else {
            file_plans.push(FileMergePlan::Delete);
        }
        return Ok(());
    }
    if theirs_bytes == base_bytes && ours_bytes != base_bytes {
        counters.preserved_ours += 1;
        if ours_bytes.is_some() {
            file_plans.push(FileMergePlan::KeepOurs(rel_path.to_owned()));
        } else {
            file_plans.push(FileMergePlan::Delete);
        }
        return Ok(());
    }
    if ours_bytes == theirs_bytes {
        counters.already_consistent += 1;
        if ours_bytes.is_some() {
            file_plans.push(FileMergePlan::KeepOurs(rel_path.to_owned()));
        } else {
            file_plans.push(FileMergePlan::Delete);
        }
        return Ok(());
    }

    let (kind, allowed_choices, summary) = match (
        base_bytes.is_some(),
        ours_bytes.is_some(),
        theirs_bytes.is_some(),
    ) {
        (false, true, true) => (
            ReimportConflictKind::CreateCollision,
            vec![
                ReimportConflictChoice::KeepOurs,
                ReimportConflictChoice::AcceptTheirs,
            ],
            format!("File '{rel_path}' was created with different contents locally and in source."),
        ),
        (true, false, true) => (
            ReimportConflictKind::DeleteModifyLocalDeleted,
            vec![
                ReimportConflictChoice::KeepOurs,
                ReimportConflictChoice::AcceptTheirs,
                ReimportConflictChoice::KeepBase,
            ],
            format!("File '{rel_path}' was deleted locally but modified in source."),
        ),
        (true, true, false) => (
            ReimportConflictKind::DeleteModifySourceDeleted,
            vec![
                ReimportConflictChoice::KeepOurs,
                ReimportConflictChoice::AcceptTheirs,
                ReimportConflictChoice::KeepBase,
            ],
            format!("File '{rel_path}' was modified locally but deleted in source."),
        ),
        _ => (
            ReimportConflictKind::UnsupportedLayerStructure,
            vec![
                ReimportConflictChoice::KeepOurs,
                ReimportConflictChoice::AcceptTheirs,
                ReimportConflictChoice::KeepBase,
            ],
            format!("Non-USDA file '{rel_path}' was modified differently locally and in source."),
        ),
    };

    let conflict_id = deterministic_conflict_id(rel_path, "/", None, kind);
    conflicts.push(ReimportConflictItem {
        conflict_id: conflict_id.clone(),
        kind,
        entity_key: None,
        prim_path: "/".to_owned(),
        layer_path: rel_path.to_owned(),
        field_name: None,
        summary,
        base_summary: base_bytes.as_ref().map(|b| format!("{} bytes", b.len())),
        ours_summary: ours_bytes.as_ref().map(|b| format!("{} bytes", b.len())),
        theirs_summary: theirs_bytes.as_ref().map(|b| format!("{} bytes", b.len())),
        allowed_choices,
    });
    file_plans.push(FileMergePlan::ConflictWholeFile {
        rel_path: rel_path.to_owned(),
        conflict_id,
        has_base: base_bytes.is_some(),
        has_ours: ours_bytes.is_some(),
        has_theirs: theirs_bytes.is_some(),
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn analyze_usda_layer(
    rel_path: &str,
    base_path: &Path,
    ours_path: &Path,
    theirs_path: &Path,
    geom_ours: &GeometryEquivalenceIndex,
    geom_theirs: &GeometryEquivalenceIndex,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Result<UsdaLayerAnalysisOutcome> {
    let base_layer = open_usda_layer(base_path)?;
    let ours_layer = open_usda_layer(ours_path)?;
    let theirs_layer = open_usda_layer(theirs_path)?;

    let base_data = base_layer.data();
    let ours_data = ours_layer.data();
    let theirs_data = theirs_layer.data();

    let base_idx = index_layer(base_data)?;
    let ours_idx = index_layer(ours_data)?;
    let theirs_idx = index_layer(theirs_data)?;

    for (side_label, duplicates) in [
        ("base", &base_idx.duplicates),
        ("local working tree", &ours_idx.duplicates),
        ("incoming source", &theirs_idx.duplicates),
    ] {
        if let Some((key, first_path, dup_path)) = duplicates.first() {
            return Ok(UsdaLayerAnalysisOutcome::Blocked(format!(
                "Duplicate engineering identity '{}' in {side_label} layer '{rel_path}' at '{first_path}' and '{dup_path}'.",
                key.display_key()
            )));
        }
    }

    let root = SdfPath::abs_root();
    let pseudo_root_fields = merge_spec_fields(
        rel_path,
        &PrimIdentity::Path("/".to_owned()),
        "/",
        base_data,
        &root,
        ours_data,
        &root,
        theirs_data,
        &root,
        true,
        counters,
        conflicts,
    )?;

    let mut all_identities = BTreeSet::new();
    all_identities.extend(base_idx.by_identity.keys().cloned());
    all_identities.extend(ours_idx.by_identity.keys().cloned());
    all_identities.extend(theirs_idx.by_identity.keys().cloned());

    let subtree_roots = collect_whole_prim_conflict_roots(
        rel_path,
        &all_identities,
        base_data,
        ours_data,
        theirs_data,
        &base_idx,
        &ours_idx,
        &theirs_idx,
        conflicts,
    )?;

    let mut prim_plans = Vec::new();
    let mut nemeton_path_decisions: BTreeMap<NemetonKey, PathDecision> = BTreeMap::new();

    for identity in &all_identities {
        let bp = base_idx.by_identity.get(identity);
        let op = ours_idx.by_identity.get(identity);
        let tp = theirs_idx.by_identity.get(identity);

        match (bp, op, tp) {
            (Some(bp), Some(op), Some(tp)) => {
                let path_decision = resolve_prim_path_decision(
                    rel_path,
                    identity,
                    bp,
                    op,
                    tp,
                    &nemeton_path_decisions,
                    counters,
                    conflicts,
                );
                if let PrimIdentity::Nemeton(key) = identity {
                    nemeton_path_decisions.insert(key.clone(), path_decision.clone());
                }
                let display_prim_path = match &path_decision {
                    PathDecision::Fixed { path, .. } => path.clone(),
                    PathDecision::Conflict { ours_path, .. } => ours_path.clone(),
                    PathDecision::UnderAncestor { .. } => op.as_str().to_owned(),
                };
                let prim_fields = merge_spec_fields(
                    rel_path,
                    identity,
                    &display_prim_path,
                    base_data,
                    bp,
                    ours_data,
                    op,
                    theirs_data,
                    tp,
                    false,
                    counters,
                    conflicts,
                )?;
                let theirs_geom = geom_theirs.lookup(rel_path, bp.as_str(), identity);
                let ours_geom = geom_ours.lookup(rel_path, bp.as_str(), identity);
                let properties = merge_prim_properties(
                    rel_path,
                    identity,
                    &display_prim_path,
                    base_data,
                    bp,
                    ours_data,
                    op,
                    theirs_data,
                    tp,
                    ours_geom,
                    theirs_geom,
                    counters,
                    conflicts,
                )?;
                let nemeton_key = match identity {
                    PrimIdentity::Nemeton(key) => Some(key.clone()),
                    _ => None,
                };
                prim_plans.push(PrimMergePlan::MergedPrim {
                    nemeton_key,
                    path_decision,
                    prim_fields,
                    properties,
                });
            }
            (Some(bp), None, Some(tp)) => {
                if let Some(conflict_id) =
                    subtree_roots.local_deleted_conflict(identity, tp.as_str())
                {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: Some(bp.as_str().to_owned()),
                        ours: None,
                        theirs: Some(tp.as_str().to_owned()),
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.preserved_ours += 1;
                }
            }
            (Some(bp), Some(op), None) => {
                if let Some(conflict_id) =
                    subtree_roots.source_deleted_conflict(identity, op.as_str())
                {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: Some(bp.as_str().to_owned()),
                        ours: Some(op.as_str().to_owned()),
                        theirs: None,
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.auto_accepted_theirs += 1;
                }
            }
            (Some(bp), None, None) => {
                if let Some(conflict_id) = subtree_roots.deleted_base_conflict(bp.as_str()) {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: Some(bp.as_str().to_owned()),
                        ours: None,
                        theirs: None,
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.already_consistent += 1;
                }
            }
            (None, Some(op), None) => {
                if let Some(conflict_id) = subtree_roots.created_ours_conflict(op.as_str()) {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: None,
                        ours: Some(op.as_str().to_owned()),
                        theirs: None,
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.preserved_ours += 1;
                    prim_plans.push(PrimMergePlan::WholePrim {
                        path_decision: rebased_path_decision(
                            identity,
                            op.as_str(),
                            &nemeton_path_decisions,
                        ),
                        origin: WholePrimOrigin::CreatedByOurs,
                        source_path: op.as_str().to_owned(),
                    });
                }
            }
            (None, None, Some(tp)) => {
                if let Some(conflict_id) = subtree_roots.created_theirs_conflict(tp.as_str()) {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: None,
                        ours: None,
                        theirs: Some(tp.as_str().to_owned()),
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.auto_accepted_theirs += 1;
                    prim_plans.push(PrimMergePlan::WholePrim {
                        path_decision: rebased_path_decision(
                            identity,
                            tp.as_str(),
                            &nemeton_path_decisions,
                        ),
                        origin: WholePrimOrigin::CreatedByTheirs,
                        source_path: tp.as_str().to_owned(),
                    });
                }
            }
            (None, Some(op), Some(tp)) => {
                if let Some(conflict_id) =
                    subtree_roots.create_collision_conflict(identity, op.as_str(), tp.as_str())
                {
                    prim_plans.push(PrimMergePlan::WholePrimConflict {
                        conflict_id: conflict_id.to_owned(),
                        base: None,
                        ours: Some(op.as_str().to_owned()),
                        theirs: Some(tp.as_str().to_owned()),
                        target_path_override: rebased_override_for_surviving_nemeton(
                            identity,
                            &nemeton_path_decisions,
                        ),
                    });
                } else {
                    counters.already_consistent += 1;
                    prim_plans.push(PrimMergePlan::WholePrim {
                        path_decision: rebased_path_decision(
                            identity,
                            op.as_str(),
                            &nemeton_path_decisions,
                        ),
                        origin: WholePrimOrigin::CreatedByBothConsistent,
                        source_path: op.as_str().to_owned(),
                    });
                }
            }
            (None, None, None) => {}
        }
    }

    let path_collisions = match detect_target_path_collisions(rel_path, &prim_plans, conflicts) {
        Ok(collisions) => collisions,
        Err(reason) => return Ok(UsdaLayerAnalysisOutcome::Blocked(reason)),
    };
    let variant_plans = merge_variant_specs(
        rel_path,
        base_data,
        &base_idx.variant_specs,
        ours_data,
        &ours_idx.variant_specs,
        theirs_data,
        &theirs_idx.variant_specs,
        counters,
        conflicts,
    )?;

    Ok(UsdaLayerAnalysisOutcome::Analyzed(UsdaLayerMergePlan {
        rel_path: rel_path.to_owned(),
        pseudo_root_fields,
        prim_plans,
        path_collisions,
        variant_plans,
        ours_prim_children_order: ours_idx.prim_children_order,
        theirs_prim_children_order: theirs_idx.prim_children_order,
        ours_prop_children_order: ours_idx.prop_children_order,
        theirs_prop_children_order: theirs_idx.prop_children_order,
    }))
}

fn rebased_override_for_surviving_nemeton(
    identity: &PrimIdentity,
    nemeton_path_decisions: &BTreeMap<NemetonKey, PathDecision>,
) -> Option<PathDecision> {
    let PrimIdentity::UnderNemeton {
        ancestor,
        relative_subpath,
    } = identity
    else {
        return None;
    };
    match nemeton_path_decisions.get(ancestor)? {
        PathDecision::Fixed { path, origin } => Some(PathDecision::Fixed {
            path: format!("{path}{relative_subpath}"),
            origin: *origin,
        }),
        PathDecision::Conflict { .. } => Some(PathDecision::UnderAncestor {
            ancestor: ancestor.clone(),
            relative_subpath: relative_subpath.clone(),
        }),
        PathDecision::UnderAncestor { .. } => None,
    }
}

fn rebased_path_decision(
    identity: &PrimIdentity,
    raw_path: &str,
    nemeton_path_decisions: &BTreeMap<NemetonKey, PathDecision>,
) -> PathDecision {
    rebased_override_for_surviving_nemeton(identity, nemeton_path_decisions).unwrap_or_else(|| {
        PathDecision::Fixed {
            path: raw_path.to_owned(),
            origin: PathMoveOrigin::Unchanged,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_prim_path_decision(
    rel_path: &str,
    identity: &PrimIdentity,
    bp: &SdfPath,
    op: &SdfPath,
    tp: &SdfPath,
    nemeton_path_decisions: &BTreeMap<NemetonKey, PathDecision>,
    counters: &mut MergeCounters,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> PathDecision {
    if let PrimIdentity::UnderNemeton {
        ancestor,
        relative_subpath,
    } = identity
        && matches!(
            nemeton_path_decisions.get(ancestor),
            Some(PathDecision::Conflict { .. })
        )
    {
        return PathDecision::UnderAncestor {
            ancestor: ancestor.clone(),
            relative_subpath: relative_subpath.clone(),
        };
    }

    if op == bp && tp == bp {
        return PathDecision::Fixed {
            path: bp.as_str().to_owned(),
            origin: PathMoveOrigin::Unchanged,
        };
    }
    if op != bp && tp == bp {
        if !matches!(identity, PrimIdentity::UnderNemeton { .. }) {
            counters.preserved_ours += 1;
        }
        return PathDecision::Fixed {
            path: op.as_str().to_owned(),
            origin: PathMoveOrigin::MovedByOurs,
        };
    }
    if op == bp && tp != bp {
        if !matches!(identity, PrimIdentity::UnderNemeton { .. }) {
            counters.auto_accepted_theirs += 1;
        }
        return PathDecision::Fixed {
            path: tp.as_str().to_owned(),
            origin: PathMoveOrigin::MovedByTheirs,
        };
    }
    if op == tp {
        if !matches!(identity, PrimIdentity::UnderNemeton { .. }) {
            counters.already_consistent += 1;
        }
        return PathDecision::Fixed {
            path: op.as_str().to_owned(),
            origin: PathMoveOrigin::MovedByBothConsistent,
        };
    }

    let conflict_id = deterministic_conflict_id(
        rel_path,
        &identity.sort_label(),
        Some("@path"),
        ReimportConflictKind::PathRenameOrReparent,
    );
    conflicts.push(ReimportConflictItem {
        conflict_id: conflict_id.clone(),
        kind: ReimportConflictKind::PathRenameOrReparent,
        entity_key: identity.entity_key(),
        prim_path: op.as_str().to_owned(),
        layer_path: rel_path.to_owned(),
        field_name: Some("@path".to_owned()),
        summary: format!(
            "Prim '{}' was moved or renamed to '{}' locally and to '{}' in incoming source.",
            bp.as_str(),
            op.as_str(),
            tp.as_str()
        ),
        base_summary: Some(bp.as_str().to_owned()),
        ours_summary: Some(op.as_str().to_owned()),
        theirs_summary: Some(tp.as_str().to_owned()),
        allowed_choices: vec![
            ReimportConflictChoice::KeepOurs,
            ReimportConflictChoice::AcceptTheirs,
            ReimportConflictChoice::KeepBase,
        ],
    });
    PathDecision::Conflict {
        conflict_id,
        base_path: bp.as_str().to_owned(),
        ours_path: op.as_str().to_owned(),
        theirs_path: tp.as_str().to_owned(),
    }
}
