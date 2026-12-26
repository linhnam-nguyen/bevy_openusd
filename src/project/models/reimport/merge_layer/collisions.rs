//! Target-path collision detection and subtree exclusion planning for three-way
//! authored USD layer merges.

use std::collections::BTreeMap;

use project_protocol::{ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind};

use super::sdf_ops::{deterministic_conflict_id, is_strict_descendant};
use super::{
    NemetonKey, PathCollisionResolution, PathDecision, PathMoveOrigin, PrimMergePlan,
    WholePrimOrigin,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum CollisionSide {
    Ours,
    Theirs,
    Both,
    Conditional,
}

fn emit_conditional_decision_claims(
    decision: &PathDecision,
    conflict_ancestor_paths: &BTreeMap<&NemetonKey, (&str, &str, &str)>,
    add_claim: &mut impl FnMut(&str, CollisionSide),
) {
    match decision {
        PathDecision::Fixed { path, .. } => {
            add_claim(path, CollisionSide::Conditional);
        }
        PathDecision::Conflict {
            base_path,
            ours_path,
            theirs_path,
            ..
        } => {
            for candidate in [base_path, ours_path, theirs_path] {
                add_claim(candidate, CollisionSide::Conditional);
            }
        }
        PathDecision::UnderAncestor {
            ancestor,
            relative_subpath,
        } => {
            if let Some((base_path, ours_path, theirs_path)) = conflict_ancestor_paths.get(ancestor)
            {
                for candidate in [base_path, ours_path, theirs_path] {
                    let resolved = format!("{candidate}{relative_subpath}");
                    add_claim(&resolved, CollisionSide::Conditional);
                }
            }
        }
    }
}

pub(super) fn detect_target_path_collisions(
    rel_path: &str,
    prim_plans: &[PrimMergePlan],
    conflicts: &mut Vec<ReimportConflictItem>,
) -> std::result::Result<Vec<PathCollisionResolution>, String> {
    let mut conflict_ancestor_paths: BTreeMap<&NemetonKey, (&str, &str, &str)> = BTreeMap::new();
    for prim_plan in prim_plans {
        if let PrimMergePlan::MergedPrim {
            nemeton_key: Some(key),
            path_decision:
                PathDecision::Conflict {
                    base_path,
                    ours_path,
                    theirs_path,
                    ..
                },
            ..
        } = prim_plan
        {
            conflict_ancestor_paths.insert(
                key,
                (base_path.as_str(), ours_path.as_str(), theirs_path.as_str()),
            );
        }
    }

    let mut claims_by_target: BTreeMap<String, Vec<(usize, CollisionSide)>> = BTreeMap::new();
    for (index, prim_plan) in prim_plans.iter().enumerate() {
        let mut add_claim = |target_path: &str, side: CollisionSide| {
            let entry = claims_by_target.entry(target_path.to_owned()).or_default();
            if !entry.iter().any(|(existing_idx, _)| *existing_idx == index) {
                entry.push((index, side));
            }
        };
        match prim_plan {
            PrimMergePlan::WholePrim {
                path_decision,
                origin,
                ..
            } => match path_decision {
                PathDecision::Fixed {
                    path,
                    origin: path_origin,
                } => {
                    let side = match path_origin {
                        PathMoveOrigin::MovedByOurs => CollisionSide::Ours,
                        PathMoveOrigin::MovedByTheirs => CollisionSide::Theirs,
                        PathMoveOrigin::Unchanged | PathMoveOrigin::MovedByBothConsistent => {
                            match origin {
                                WholePrimOrigin::CreatedByOurs => CollisionSide::Ours,
                                WholePrimOrigin::CreatedByTheirs => CollisionSide::Theirs,
                                WholePrimOrigin::CreatedByBothConsistent => CollisionSide::Both,
                            }
                        }
                    };
                    add_claim(path, side);
                }
                PathDecision::Conflict { .. } | PathDecision::UnderAncestor { .. } => {
                    emit_conditional_decision_claims(
                        path_decision,
                        &conflict_ancestor_paths,
                        &mut add_claim,
                    );
                }
            },
            PrimMergePlan::WholePrimConflict {
                base,
                ours,
                theirs,
                target_path_override,
                ..
            } => {
                if let Some(override_decision) = target_path_override {
                    emit_conditional_decision_claims(
                        override_decision,
                        &conflict_ancestor_paths,
                        &mut add_claim,
                    );
                } else {
                    for candidate in [base, ours, theirs].into_iter().flatten() {
                        add_claim(candidate, CollisionSide::Conditional);
                    }
                }
            }
            PrimMergePlan::MergedPrim {
                path_decision: PathDecision::Fixed { path, origin },
                ..
            } => {
                let side = match origin {
                    PathMoveOrigin::MovedByOurs => CollisionSide::Ours,
                    PathMoveOrigin::MovedByTheirs => CollisionSide::Theirs,
                    PathMoveOrigin::Unchanged | PathMoveOrigin::MovedByBothConsistent => {
                        CollisionSide::Both
                    }
                };
                add_claim(path, side);
            }
            PrimMergePlan::MergedPrim {
                path_decision:
                    decision @ (PathDecision::Conflict { .. } | PathDecision::UnderAncestor { .. }),
                ..
            } => {
                emit_conditional_decision_claims(
                    decision,
                    &conflict_ancestor_paths,
                    &mut add_claim,
                );
            }
        }
    }

    let mut ordered_targets: Vec<(String, Vec<(usize, CollisionSide)>)> =
        claims_by_target.into_iter().collect();
    ordered_targets.sort_by(|(left, _), (right, _)| {
        left.matches('/')
            .count()
            .cmp(&right.matches('/').count())
            .then_with(|| left.cmp(right))
    });

    let mut path_collisions: Vec<PathCollisionResolution> = Vec::new();
    let mut collision_roots: Vec<(String, usize)> = Vec::new();

    for (target_path, claims) in ordered_targets {
        if let Some(collision_idx) = collision_roots
            .iter()
            .find(|(root_path, _)| is_strict_descendant(&target_path, root_path))
            .map(|(_, idx)| *idx)
        {
            if claims.len() == 1 && claims[0].1 == CollisionSide::Both {
                // Present at target_path in both Ours and Theirs; preserve under both
                // KeepOurs and AcceptTheirs without folding into either losing subtree.
                continue;
            }
            if claims.len() > 2 {
                return Err(format!(
                    "More than two prims resolve to target path '{target_path}' in '{rel_path}'."
                ));
            }
            let mut seen_ours = false;
            let mut seen_theirs = false;
            for (idx, side) in claims {
                match side {
                    CollisionSide::Ours if !seen_ours => {
                        seen_ours = true;
                        path_collisions[collision_idx].ours_plan_indices.push(idx);
                    }
                    CollisionSide::Theirs if !seen_theirs => {
                        seen_theirs = true;
                        path_collisions[collision_idx].theirs_plan_indices.push(idx);
                    }
                    _ => {
                        return Err(format!(
                            "Ambiguous subtree collision at '{target_path}' in '{rel_path}'."
                        ));
                    }
                }
            }
            continue;
        }

        if claims.len() <= 1 {
            continue;
        }
        if claims.len() > 2 {
            return Err(format!(
                "More than two prims resolve to target path '{target_path}' in '{rel_path}'."
            ));
        }
        let [(index_a, side_a), (index_b, side_b)] = [claims[0], claims[1]];
        let (ours_plan_index, theirs_plan_index) = match (side_a, side_b) {
            (CollisionSide::Ours, CollisionSide::Theirs) => (index_a, index_b),
            (CollisionSide::Theirs, CollisionSide::Ours) => (index_b, index_a),
            _ => {
                return Err(format!(
                    "Ambiguous target path collision at '{target_path}' in '{rel_path}'."
                ));
            }
        };
        let conflict_id = deterministic_conflict_id(
            rel_path,
            &target_path,
            Some("@path"),
            ReimportConflictKind::CreateCollision,
        );
        conflicts.push(ReimportConflictItem {
            conflict_id: conflict_id.clone(),
            kind: ReimportConflictKind::CreateCollision,
            entity_key: None,
            prim_path: target_path.clone(),
            layer_path: rel_path.to_owned(),
            field_name: Some("@path".to_owned()),
            summary: format!("Multiple prims resolve to the same target path '{target_path}'."),
            base_summary: None,
            ours_summary: Some(target_path.clone()),
            theirs_summary: Some(target_path.clone()),
            allowed_choices: vec![
                ReimportConflictChoice::KeepOurs,
                ReimportConflictChoice::AcceptTheirs,
            ],
        });
        let collision_idx = path_collisions.len();
        path_collisions.push(PathCollisionResolution {
            conflict_id,
            ours_plan_indices: vec![ours_plan_index],
            theirs_plan_indices: vec![theirs_plan_index],
        });
        collision_roots.push((target_path, collision_idx));
    }
    Ok(path_collisions)
}
