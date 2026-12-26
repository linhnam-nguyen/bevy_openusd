//! Identity-aware three-way authored USD layer analysis and merge application.
//!
//! Operates directly on `openusd::sdf::Layer` (`AbstractData`) specs and fields
//! so untouched `customData`, composition arcs, relative asset anchors, and
//! non-conflicting local edits survive without flattening.

mod analyze;
mod apply;
mod collisions;
mod fields;
mod sdf_ops;
mod subtree;

use std::collections::BTreeMap;

use openusd::sdf::SpecType;
use openusd::vt::Value;
use project_protocol::{
    GeometryEquivalenceOutcome, ReimportConflictItem, SemanticComparisonResult,
};

pub(super) use analyze::analyze_three_way_closures;
pub(super) use apply::apply_three_way_merge;
pub(super) use sdf_ops::compute_changed_relative_paths;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MergeSide {
    Base,
    Ours,
    Theirs,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NemetonKey {
    source: String,
    role: String,
    id: String,
}

impl NemetonKey {
    fn display_key(&self) -> String {
        format!("{}:{}:{}", self.source, self.role, self.id)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum PrimIdentity {
    Nemeton(NemetonKey),
    UnderNemeton {
        ancestor: NemetonKey,
        relative_subpath: String,
    },
    Path(String),
}

impl PrimIdentity {
    fn entity_key(&self) -> Option<String> {
        match self {
            Self::Nemeton(key) => Some(key.display_key()),
            Self::UnderNemeton {
                ancestor,
                relative_subpath,
            } => Some(format!("{}{relative_subpath}", ancestor.display_key())),
            Self::Path(_) => None,
        }
    }

    fn sort_label(&self) -> String {
        match self {
            Self::Nemeton(key) => format!("nemeton:{}", key.display_key()),
            Self::UnderNemeton {
                ancestor,
                relative_subpath,
            } => format!("under:{}{relative_subpath}", ancestor.display_key()),
            Self::Path(path) => format!("path:{path}"),
        }
    }
}

/// Complete deterministic three-way analysis across a Model source closure.
pub(super) struct ThreeWayClosureAnalysis {
    pub(super) auto_accepted_theirs_count: u64,
    pub(super) preserved_ours_count: u64,
    pub(super) already_consistent_count: u64,
    pub(super) accepted_retessellation_count: u64,
    pub(super) conflicts: Vec<ReimportConflictItem>,
    pub(super) blocking_reason: Option<String>,
    file_plans: Vec<FileMergePlan>,
}

enum FileMergePlan {
    KeepOurs(String),
    TakeTheirs(String),
    Delete,
    ConflictWholeFile {
        rel_path: String,
        conflict_id: String,
        has_base: bool,
        has_ours: bool,
        has_theirs: bool,
    },
    MergeUsda(UsdaLayerMergePlan),
}

struct PathCollisionResolution {
    conflict_id: String,
    ours_plan_indices: Vec<usize>,
    theirs_plan_indices: Vec<usize>,
}

struct UsdaLayerMergePlan {
    rel_path: String,
    pseudo_root_fields: Vec<FieldMergeDecision>,
    prim_plans: Vec<PrimMergePlan>,
    path_collisions: Vec<PathCollisionResolution>,
    variant_plans: Vec<VariantSpecPlan>,
    ours_prim_children_order: BTreeMap<String, Vec<String>>,
    theirs_prim_children_order: BTreeMap<String, Vec<String>>,
    ours_prop_children_order: BTreeMap<String, Vec<String>>,
    theirs_prop_children_order: BTreeMap<String, Vec<String>>,
}

enum FieldMergeDecision {
    Resolved {
        field_name: String,
        value: Option<Value>,
    },
    Conflict {
        field_name: String,
        conflict_id: String,
        base: Option<Value>,
        ours: Option<Value>,
        theirs: Option<Value>,
    },
    MergedDictionary {
        field_name: String,
        entries: Vec<DictEntryDecision>,
    },
}

enum DictEntryDecision {
    Resolved {
        key: String,
        value: Option<Value>,
    },
    Conflict {
        key: String,
        conflict_id: String,
        base: Option<Value>,
        ours: Option<Value>,
        theirs: Option<Value>,
    },
    Nested {
        key: String,
        entries: Vec<DictEntryDecision>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathMoveOrigin {
    Unchanged,
    MovedByOurs,
    MovedByTheirs,
    MovedByBothConsistent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WholePrimOrigin {
    CreatedByOurs,
    CreatedByTheirs,
    CreatedByBothConsistent,
}

#[derive(Clone)]
enum PathDecision {
    Fixed {
        path: String,
        origin: PathMoveOrigin,
    },
    Conflict {
        conflict_id: String,
        base_path: String,
        ours_path: String,
        theirs_path: String,
    },
    UnderAncestor {
        ancestor: NemetonKey,
        relative_subpath: String,
    },
}

enum PrimMergePlan {
    WholePrim {
        path_decision: PathDecision,
        origin: WholePrimOrigin,
        source_path: String,
    },
    WholePrimConflict {
        conflict_id: String,
        base: Option<String>,
        ours: Option<String>,
        theirs: Option<String>,
        target_path_override: Option<PathDecision>,
    },
    MergedPrim {
        nemeton_key: Option<NemetonKey>,
        path_decision: PathDecision,
        prim_fields: Vec<FieldMergeDecision>,
        properties: Vec<PropertyMergePlan>,
    },
}

enum PropertyMergePlan {
    Whole {
        prop_name: String,
        side: MergeSide,
        source_prim_path: String,
    },
    WholeConflict {
        prop_name: String,
        conflict_id: String,
        base: Option<String>,
        ours: Option<String>,
        theirs: Option<String>,
    },
    MergedFields {
        prop_name: String,
        spec_type: SpecType,
        fields: Vec<FieldMergeDecision>,
    },
}

enum VariantSpecPlan {
    Whole {
        path: String,
        side: MergeSide,
    },
    Conflict {
        path: String,
        conflict_id: String,
        has_base: bool,
        has_ours: bool,
        has_theirs: bool,
    },
}

#[derive(Default)]
struct MergeCounters {
    auto_accepted_theirs: u64,
    preserved_ours: u64,
    already_consistent: u64,
    accepted_retessellation: u64,
}

#[derive(Default)]
struct GeometryEquivalenceIndex {
    by_layer_and_prim: BTreeMap<(String, String), GeometryEquivalenceOutcome>,
    by_prim: BTreeMap<String, GeometryEquivalenceOutcome>,
    by_nemeton: BTreeMap<NemetonKey, GeometryEquivalenceOutcome>,
}

impl GeometryEquivalenceIndex {
    fn from_comparison(comparison: &SemanticComparisonResult) -> Self {
        let mut index = Self::default();
        for record in &comparison.geometry_evaluations {
            index.by_layer_and_prim.insert(
                (record.layer_id.clone(), record.baseline_prim_path.clone()),
                record.outcome.clone(),
            );
            index
                .by_prim
                .entry(record.baseline_prim_path.clone())
                .or_insert_with(|| record.outcome.clone());
            if let Some(key) = &record.attributed_engineering_key {
                index.by_nemeton.insert(
                    NemetonKey {
                        source: key.source_system().to_owned(),
                        role: key.role().as_str().to_owned(),
                        id: key.native_id().to_owned(),
                    },
                    record.outcome.clone(),
                );
            }
        }
        index
    }

    fn lookup(
        &self,
        rel_path: &str,
        base_prim_path: &str,
        identity: &PrimIdentity,
    ) -> Option<&GeometryEquivalenceOutcome> {
        if let PrimIdentity::Nemeton(key) = identity
            && let Some(outcome) = self.by_nemeton.get(key)
        {
            return Some(outcome);
        }
        self.by_layer_and_prim
            .get(&(rel_path.to_owned(), base_prim_path.to_owned()))
            .or_else(|| self.by_prim.get(base_prim_path))
    }
}
