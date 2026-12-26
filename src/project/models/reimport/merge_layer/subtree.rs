//! Subtree-aware conflict root collection for delete/modify and create-collision
//! prim hierarchies.

use std::collections::BTreeSet;

use anyhow::Result;
use openusd::sdf::{AbstractData, Path as SdfPath};
use project_protocol::{ReimportConflictChoice, ReimportConflictItem, ReimportConflictKind};

use super::PrimIdentity;
use super::sdf_ops::{
    LayerPrimIndex, deterministic_conflict_id, is_strict_descendant,
    subtree_prims_and_properties_equal,
};

struct DeletedSubtreeRoot {
    identity: PrimIdentity,
    base_path: String,
    surviving_path: String,
    conflict_id: String,
}

struct CreateCollisionRoot {
    identity: PrimIdentity,
    ours_path: String,
    theirs_path: String,
    conflict_id: String,
}

pub(super) struct SubtreeConflictRoots {
    local_deleted: Vec<DeletedSubtreeRoot>,
    source_deleted: Vec<DeletedSubtreeRoot>,
    create_collisions: Vec<CreateCollisionRoot>,
}

impl SubtreeConflictRoots {
    pub(super) fn local_deleted_conflict(
        &self,
        identity: &PrimIdentity,
        theirs_path: &str,
    ) -> Option<&str> {
        self.local_deleted
            .iter()
            .find(|root| {
                root.identity == *identity
                    || is_strict_descendant(theirs_path, &root.surviving_path)
            })
            .map(|root| root.conflict_id.as_str())
    }

    pub(super) fn source_deleted_conflict(
        &self,
        identity: &PrimIdentity,
        ours_path: &str,
    ) -> Option<&str> {
        self.source_deleted
            .iter()
            .find(|root| {
                root.identity == *identity || is_strict_descendant(ours_path, &root.surviving_path)
            })
            .map(|root| root.conflict_id.as_str())
    }

    pub(super) fn deleted_base_conflict(&self, base_path: &str) -> Option<&str> {
        self.local_deleted
            .iter()
            .chain(self.source_deleted.iter())
            .find(|root| is_strict_descendant(base_path, &root.base_path))
            .map(|root| root.conflict_id.as_str())
    }

    pub(super) fn created_ours_conflict(&self, ours_path: &str) -> Option<&str> {
        self.source_deleted
            .iter()
            .find(|root| is_strict_descendant(ours_path, &root.surviving_path))
            .map(|root| root.conflict_id.as_str())
            .or_else(|| {
                self.create_collisions
                    .iter()
                    .find(|root| is_strict_descendant(ours_path, &root.ours_path))
                    .map(|root| root.conflict_id.as_str())
            })
    }

    pub(super) fn created_theirs_conflict(&self, theirs_path: &str) -> Option<&str> {
        self.local_deleted
            .iter()
            .find(|root| is_strict_descendant(theirs_path, &root.surviving_path))
            .map(|root| root.conflict_id.as_str())
            .or_else(|| {
                self.create_collisions
                    .iter()
                    .find(|root| is_strict_descendant(theirs_path, &root.theirs_path))
                    .map(|root| root.conflict_id.as_str())
            })
    }

    pub(super) fn create_collision_conflict(
        &self,
        identity: &PrimIdentity,
        ours_path: &str,
        theirs_path: &str,
    ) -> Option<&str> {
        self.create_collisions
            .iter()
            .find(|root| {
                root.identity == *identity
                    || (is_strict_descendant(ours_path, &root.ours_path)
                        && is_strict_descendant(theirs_path, &root.theirs_path))
            })
            .map(|root| root.conflict_id.as_str())
    }
}

pub(super) fn is_under_surviving_nemeton(
    identity: &PrimIdentity,
    base_idx: &LayerPrimIndex,
    ours_idx: &LayerPrimIndex,
    theirs_idx: &LayerPrimIndex,
) -> bool {
    let PrimIdentity::UnderNemeton { ancestor, .. } = identity else {
        return false;
    };
    let key = PrimIdentity::Nemeton(ancestor.clone());
    base_idx.by_identity.contains_key(&key)
        && ours_idx.by_identity.contains_key(&key)
        && theirs_idx.by_identity.contains_key(&key)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_whole_prim_conflict_roots(
    rel_path: &str,
    all_identities: &BTreeSet<PrimIdentity>,
    base_data: &dyn AbstractData,
    ours_data: &dyn AbstractData,
    theirs_data: &dyn AbstractData,
    base_idx: &LayerPrimIndex,
    ours_idx: &LayerPrimIndex,
    theirs_idx: &LayerPrimIndex,
    conflicts: &mut Vec<ReimportConflictItem>,
) -> Result<SubtreeConflictRoots> {
    let mut local_deleted_candidates: Vec<(&PrimIdentity, &SdfPath, &SdfPath)> = Vec::new();
    let mut source_deleted_candidates: Vec<(&PrimIdentity, &SdfPath, &SdfPath)> = Vec::new();
    let mut create_collision_candidates: Vec<(&PrimIdentity, &SdfPath, &SdfPath)> = Vec::new();

    for identity in all_identities {
        match (
            base_idx.by_identity.get(identity),
            ours_idx.by_identity.get(identity),
            theirs_idx.by_identity.get(identity),
        ) {
            (Some(bp), None, Some(tp)) => local_deleted_candidates.push((identity, bp, tp)),
            (Some(bp), Some(op), None) => source_deleted_candidates.push((identity, bp, op)),
            (None, Some(op), Some(tp)) => create_collision_candidates.push((identity, op, tp)),
            _ => {}
        }
    }

    local_deleted_candidates.sort_by(|(_, _, left), (_, _, right)| {
        left.as_str()
            .matches('/')
            .count()
            .cmp(&right.as_str().matches('/').count())
            .then_with(|| left.as_str().cmp(right.as_str()))
    });
    source_deleted_candidates.sort_by(|(_, _, left), (_, _, right)| {
        left.as_str()
            .matches('/')
            .count()
            .cmp(&right.as_str().matches('/').count())
            .then_with(|| left.as_str().cmp(right.as_str()))
    });
    create_collision_candidates.sort_by(|(_, left, _), (_, right, _)| {
        left.as_str()
            .matches('/')
            .count()
            .cmp(&right.as_str().matches('/').count())
            .then_with(|| left.as_str().cmp(right.as_str()))
    });

    let mut local_deleted: Vec<DeletedSubtreeRoot> = Vec::new();
    for (identity, bp, tp) in local_deleted_candidates {
        if local_deleted
            .iter()
            .any(|root| is_strict_descendant(tp.as_str(), &root.surviving_path))
        {
            continue;
        }
        let moved_independently =
            !is_under_surviving_nemeton(identity, base_idx, ours_idx, theirs_idx) && bp != tp;
        if moved_independently
            || !subtree_prims_and_properties_equal(base_data, bp, theirs_data, tp)?
        {
            let conflict_id = deterministic_conflict_id(
                rel_path,
                &identity.sort_label(),
                None,
                ReimportConflictKind::DeleteModifyLocalDeleted,
            );
            conflicts.push(ReimportConflictItem {
                conflict_id: conflict_id.clone(),
                kind: ReimportConflictKind::DeleteModifyLocalDeleted,
                entity_key: identity.entity_key(),
                prim_path: bp.as_str().to_owned(),
                layer_path: rel_path.to_owned(),
                field_name: None,
                summary: format!(
                    "Prim '{}' was deleted locally but modified in incoming source.",
                    bp.as_str()
                ),
                base_summary: Some(bp.as_str().to_owned()),
                ours_summary: Some("<deleted>".to_owned()),
                theirs_summary: Some(tp.as_str().to_owned()),
                allowed_choices: vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                    ReimportConflictChoice::KeepBase,
                ],
            });
            local_deleted.push(DeletedSubtreeRoot {
                identity: identity.clone(),
                base_path: bp.as_str().to_owned(),
                surviving_path: tp.as_str().to_owned(),
                conflict_id,
            });
        }
    }

    let mut source_deleted: Vec<DeletedSubtreeRoot> = Vec::new();
    for (identity, bp, op) in source_deleted_candidates {
        if source_deleted
            .iter()
            .any(|root| is_strict_descendant(op.as_str(), &root.surviving_path))
        {
            continue;
        }
        let moved_independently =
            !is_under_surviving_nemeton(identity, base_idx, ours_idx, theirs_idx) && bp != op;
        if moved_independently || !subtree_prims_and_properties_equal(base_data, bp, ours_data, op)?
        {
            let conflict_id = deterministic_conflict_id(
                rel_path,
                &identity.sort_label(),
                None,
                ReimportConflictKind::DeleteModifySourceDeleted,
            );
            conflicts.push(ReimportConflictItem {
                conflict_id: conflict_id.clone(),
                kind: ReimportConflictKind::DeleteModifySourceDeleted,
                entity_key: identity.entity_key(),
                prim_path: op.as_str().to_owned(),
                layer_path: rel_path.to_owned(),
                field_name: None,
                summary: format!(
                    "Prim '{}' was modified locally but deleted in incoming source.",
                    op.as_str()
                ),
                base_summary: Some(bp.as_str().to_owned()),
                ours_summary: Some(op.as_str().to_owned()),
                theirs_summary: Some("<deleted>".to_owned()),
                allowed_choices: vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                    ReimportConflictChoice::KeepBase,
                ],
            });
            source_deleted.push(DeletedSubtreeRoot {
                identity: identity.clone(),
                base_path: bp.as_str().to_owned(),
                surviving_path: op.as_str().to_owned(),
                conflict_id,
            });
        }
    }

    let mut create_collisions: Vec<CreateCollisionRoot> = Vec::new();
    for (identity, op, tp) in create_collision_candidates {
        if create_collisions.iter().any(|root| {
            is_strict_descendant(op.as_str(), &root.ours_path)
                && is_strict_descendant(tp.as_str(), &root.theirs_path)
        }) {
            continue;
        }
        let paths_differ_independently =
            !is_under_surviving_nemeton(identity, base_idx, ours_idx, theirs_idx) && op != tp;
        if paths_differ_independently
            || !subtree_prims_and_properties_equal(ours_data, op, theirs_data, tp)?
        {
            let conflict_id = deterministic_conflict_id(
                rel_path,
                &identity.sort_label(),
                None,
                ReimportConflictKind::CreateCollision,
            );
            conflicts.push(ReimportConflictItem {
                conflict_id: conflict_id.clone(),
                kind: ReimportConflictKind::CreateCollision,
                entity_key: identity.entity_key(),
                prim_path: op.as_str().to_owned(),
                layer_path: rel_path.to_owned(),
                field_name: None,
                summary: format!(
                    "Prim '{}' was created independently locally and in incoming source with differing contents.",
                    op.as_str()
                ),
                base_summary: None,
                ours_summary: Some(op.as_str().to_owned()),
                theirs_summary: Some(tp.as_str().to_owned()),
                allowed_choices: vec![
                    ReimportConflictChoice::KeepOurs,
                    ReimportConflictChoice::AcceptTheirs,
                ],
            });
            create_collisions.push(CreateCollisionRoot {
                identity: identity.clone(),
                ours_path: op.as_str().to_owned(),
                theirs_path: tp.as_str().to_owned(),
                conflict_id,
            });
        }
    }

    Ok(SubtreeConflictRoots {
        local_deleted,
        source_deleted,
        create_collisions,
    })
}
