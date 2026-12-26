//! Bounded BFS traversals for material inheritance, parent-group propagation, and reverse dependencies.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{ChangeCategorySet, DependencyNodeRef, ImpactCauseKind, PhysicalOccurrenceKey};

use super::graph::{ReverseEdge, ReverseEdgeKind};
use super::propagation::PropagationState;
use super::spec_prim_path;

impl PropagationState<'_, '_> {
    pub(super) fn propagate_material_bfs(
        &mut self,
        root_occ_key: &PhysicalOccurrenceKey,
        cause: &ImpactCauseKind,
        purpose: &Option<String>,
        stronger_than_descendants: bool,
        material_prim_path: &str,
    ) {
        let mut queue: BTreeMap<u32, BTreeSet<PhysicalOccurrenceKey>> = BTreeMap::new();
        let mut visited: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
        visited.insert(root_occ_key.clone());
        queue.entry(1).or_default().insert(root_occ_key.clone());

        while let Some((depth, current_level)) = queue.pop_first() {
            let next_depth = depth.saturating_add(1);
            for curr_occ in current_level {
                let children: Vec<PhysicalOccurrenceKey> = self
                    .graph
                    .parent_to_children
                    .get(&curr_occ)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();

                for child_occ in children {
                    if !visited.insert(child_occ.clone()) {
                        continue;
                    }
                    if !stronger_than_descendants
                        && self.graph.has_local_override_to_different_material(
                            &child_occ,
                            purpose,
                            material_prim_path,
                            &self.catalog,
                        )
                    {
                        continue;
                    }

                    if self
                        .record_impact(&child_occ, cause.clone(), false, next_depth, true)
                        .is_some()
                    {
                        self.enqueue_occurrence_for_reverse(next_depth, &child_occ, false);
                    }
                    queue.entry(next_depth).or_default().insert(child_occ);
                }
            }
        }
    }

    pub(super) fn propagate_parent_group_bfs(
        &mut self,
        root_raw_occ: &PhysicalOccurrenceKey,
        root_canonical_occ: &PhysicalOccurrenceKey,
        parent_prim_path: &str,
        categories: ChangeCategorySet,
        transform_only: bool,
    ) {
        let cause = ImpactCauseKind::ParentGroupChange {
            prim_path: parent_prim_path.to_owned(),
            categories,
        };

        let mut queue: BTreeMap<u32, BTreeSet<PhysicalOccurrenceKey>> = BTreeMap::new();
        let mut visited: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
        visited.insert(root_raw_occ.clone());
        queue.entry(0).or_default().insert(root_raw_occ.clone());

        while let Some((depth, current_level)) = queue.pop_first() {
            let next_depth = depth.saturating_add(1);
            for curr_occ in current_level {
                let children: Vec<PhysicalOccurrenceKey> = self
                    .graph
                    .parent_to_children
                    .get(&curr_occ)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();

                for child_occ in children {
                    if !visited.insert(child_occ.clone()) {
                        continue;
                    }

                    let child_canon = self.catalog.canonicalize(&child_occ).clone();
                    if child_canon == *root_canonical_occ {
                        queue.entry(next_depth).or_default().insert(child_occ);
                        continue;
                    }

                    if transform_only
                        && let Some(entry) = self.catalog.entry(&child_occ)
                        && entry.is_surviving()
                        && !self.occurrence_world_transform_changed(&child_occ)
                    {
                        continue;
                    }

                    if self
                        .record_impact(&child_occ, cause.clone(), false, next_depth, false)
                        .is_some()
                    {
                        self.enqueue_occurrence_for_reverse(next_depth, &child_occ, false);
                    }
                    queue.entry(next_depth).or_default().insert(child_occ);
                }
            }
        }
    }

    pub(super) fn drain_reverse_dependencies(&mut self) {
        let mut expanded: BTreeSet<DependencyNodeRef> = BTreeSet::new();

        while let Some((depth, nodes)) = self.reverse_queue.pop_first() {
            let next_depth = depth.saturating_add(1);
            for node in nodes {
                if !expanded.insert(node.clone()) {
                    continue;
                }
                self.touched_nodes.insert(node.clone());

                let edges: Vec<ReverseEdge> = self
                    .graph
                    .reverse_edges_by_node
                    .get(&node)
                    .cloned()
                    .unwrap_or_default();
                if edges.is_empty() {
                    continue;
                }

                let source_canonicals: BTreeSet<PhysicalOccurrenceKey> = self
                    .resolve_node_to_raw_occurrences(&node)
                    .into_iter()
                    .map(|raw| self.catalog.canonicalize(&raw).clone())
                    .collect();

                let skip_type_instances: Option<BTreeSet<PhysicalOccurrenceKey>> = match &node {
                    DependencyNodeRef::StagePrim { prim_path } => {
                        self.type_prim_skip_instances.get(prim_path).cloned()
                    }
                    _ => None,
                };

                for edge in edges {
                    let cause_kind = match &edge.kind {
                        ReverseEdgeKind::Relationship(relationship_name) => {
                            ImpactCauseKind::RelationshipChange {
                                source_node: node.clone(),
                                relationship_name: relationship_name.clone(),
                            }
                        }
                        ReverseEdgeKind::Composition(arc_kind) => {
                            ImpactCauseKind::CompositionChange {
                                source_node: node.clone(),
                                arc_kind: arc_kind.clone(),
                            }
                        }
                    };

                    let dep_occurrences = self.resolve_node_to_raw_occurrences(&edge.dependent);
                    let dep_has_occurrences = !dep_occurrences.is_empty();
                    let mut recorded_any_new = false;

                    for dep_raw in dep_occurrences {
                        let dep_canon = self.catalog.canonicalize(&dep_raw).clone();
                        if source_canonicals.contains(&dep_canon) {
                            continue;
                        }
                        if matches!(edge.kind, ReverseEdgeKind::Composition(_))
                            && skip_type_instances
                                .as_ref()
                                .is_some_and(|skip| skip.contains(&dep_canon))
                        {
                            continue;
                        }

                        if self
                            .record_impact(&dep_raw, cause_kind.clone(), false, next_depth, false)
                            .is_some()
                        {
                            recorded_any_new = true;
                            let occ_node = DependencyNodeRef::PhysicalOccurrence {
                                key: dep_raw.clone(),
                            };
                            if !expanded.contains(&occ_node) {
                                self.enqueue_reverse(next_depth, occ_node);
                            }
                            if let Some(entry) = self.catalog.entry(&dep_raw) {
                                let prim_node = DependencyNodeRef::StagePrim {
                                    prim_path: entry.preferred.prim_path.clone(),
                                };
                                if !expanded.contains(&prim_node) {
                                    self.enqueue_reverse(next_depth, prim_node);
                                }
                            }
                        }
                    }

                    if (!dep_has_occurrences || recorded_any_new)
                        && !expanded.contains(&edge.dependent)
                    {
                        self.enqueue_reverse(next_depth, edge.dependent.clone());
                        if let DependencyNodeRef::TechnicalSpec { key } = &edge.dependent {
                            let prim_node = DependencyNodeRef::StagePrim {
                                prim_path: spec_prim_path(
                                    key,
                                    self.input.baseline,
                                    self.input.target,
                                ),
                            };
                            if !expanded.contains(&prim_node) {
                                self.enqueue_reverse(next_depth, prim_node);
                            }
                        }
                    }
                }
            }
        }
    }
}
