//! Non-silent uncertainty collection and uncertain downstream dependency propagation.

use std::collections::BTreeSet;

use usd_model::{
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, EdgeProvenance, EngineeringEntityKey,
    EngineeringRole, GeometryEquivalenceOutcome, PhysicalOccurrenceKey, UncertainImpactReason,
    UncertainImpactRecord,
};

use super::graph::ReverseEdge;
use super::propagation::PropagationState;
use super::{engineering_prim_path, node_prim_path};
use crate::typed_engine::is_same_or_descendant_prim;

impl<'i, 'a> PropagationState<'i, 'a> {
    pub(super) fn collect_collision_occurrences(&mut self) {
        for (occ_key, entry) in &self.catalog.entries {
            if let Some((conflicting_key, reason)) = entry.unresolved_collision() {
                self.uncertain.insert(UncertainImpactRecord {
                    occurrence_key: Some(occ_key.clone()),
                    prim_path: entry.preferred.prim_path.clone(),
                    owning_engineering_key: None,
                    reason: UncertainImpactReason::UnresolvedIdentityCollision {
                        conflicting_key: conflicting_key.clone(),
                        reason: reason.to_owned(),
                    },
                });
            }
        }
    }

    pub(super) fn collect_uncertain_geometry_evaluations(&mut self) {
        for eval in self.input.geometry_evaluations {
            let GeometryEquivalenceOutcome::Uncertain { reason } = &eval.outcome else {
                continue;
            };

            let uncertain_reason = UncertainImpactReason::UncertainGeometryEquivalence {
                layer_id: eval.layer_id.clone(),
                prim_path: eval.target_prim_path.clone(),
                reason: reason.clone(),
            };

            let mut seed_raw_occurrences: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
            let mut seed_nodes: BTreeSet<DependencyNodeRef> = BTreeSet::new();

            for path in [&eval.target_prim_path, &eval.baseline_prim_path] {
                seed_nodes.insert(DependencyNodeRef::StagePrim {
                    prim_path: path.clone(),
                });
                for raw_key in self.catalog.occurrences_at_prim(path) {
                    seed_raw_occurrences.insert(raw_key.clone());
                }
            }

            if let Some(eng_key) = &eval.attributed_engineering_key {
                seed_nodes.insert(DependencyNodeRef::Engineering {
                    key: eng_key.clone(),
                });
                match eng_key.role() {
                    EngineeringRole::Instance => {
                        if let Some(occs) = self.graph.instance_to_occurrences.get(eng_key) {
                            seed_raw_occurrences.extend(occs.iter().cloned());
                        }
                    }
                    EngineeringRole::Type => {
                        if let Some(instances) = self.graph.type_to_instances.get(eng_key) {
                            for inst_key in instances {
                                seed_nodes.insert(DependencyNodeRef::Engineering {
                                    key: inst_key.clone(),
                                });
                                if let Some(occs) = self.graph.instance_to_occurrences.get(inst_key)
                                {
                                    seed_raw_occurrences.extend(occs.iter().cloned());
                                }
                            }
                        }
                    }
                }
            }

            let mut matched_canonical: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
            for raw_key in &seed_raw_occurrences {
                matched_canonical.insert(self.catalog.canonicalize(raw_key).clone());
                seed_nodes.insert(DependencyNodeRef::PhysicalOccurrence {
                    key: raw_key.clone(),
                });
                if let Some(entry) = self.catalog.entry(raw_key) {
                    seed_nodes.insert(DependencyNodeRef::StagePrim {
                        prim_path: entry.preferred.prim_path.clone(),
                    });
                }
            }

            if matched_canonical.is_empty() {
                self.uncertain.insert(UncertainImpactRecord {
                    occurrence_key: None,
                    prim_path: eval.target_prim_path.clone(),
                    owning_engineering_key: eval.attributed_engineering_key.clone(),
                    reason: uncertain_reason.clone(),
                });
            } else {
                for canon_key in &matched_canonical {
                    self.insert_uncertain_occurrence(
                        canon_key,
                        &eval.target_prim_path,
                        eval.attributed_engineering_key.as_ref(),
                        &uncertain_reason,
                    );
                }
            }

            // Mark touched for downstream uncertain dependency edges and propagate
            // reverse dependents strictly into `self.uncertain` (never `self.impacts`).
            for node in &seed_nodes {
                self.touched_nodes.insert(node.clone());
            }
            self.propagate_uncertain_reverse_dependents(seed_nodes, &uncertain_reason);
        }
    }

    fn insert_uncertain_occurrence(
        &mut self,
        canon_key: &PhysicalOccurrenceKey,
        fallback_prim_path: &str,
        fallback_owner: Option<&EngineeringEntityKey>,
        reason: &UncertainImpactReason,
    ) {
        let (prim_path, owning_key) = self.catalog.entry(canon_key).map_or_else(
            || (fallback_prim_path.to_owned(), fallback_owner.cloned()),
            |entry| {
                (
                    entry.preferred.prim_path.clone(),
                    entry
                        .preferred
                        .owning_engineering_key
                        .clone()
                        .or_else(|| fallback_owner.cloned()),
                )
            },
        );
        self.uncertain.insert(UncertainImpactRecord {
            occurrence_key: Some(canon_key.clone()),
            prim_path,
            owning_engineering_key: owning_key,
            reason: reason.clone(),
        });
    }

    fn propagate_uncertain_reverse_dependents(
        &mut self,
        seed_nodes: BTreeSet<DependencyNodeRef>,
        reason: &UncertainImpactReason,
    ) {
        let mut queue: Vec<DependencyNodeRef> = seed_nodes.into_iter().collect();
        let mut visited: BTreeSet<DependencyNodeRef> = BTreeSet::new();

        while let Some(node) = queue.pop() {
            if !visited.insert(node.clone()) {
                continue;
            }
            self.touched_nodes.insert(node.clone());

            let edges: Vec<ReverseEdge> = self
                .graph
                .reverse_edges_by_node
                .get(&node)
                .cloned()
                .unwrap_or_default();
            for edge in edges {
                let dep_occurrences = self.resolve_node_to_raw_occurrences(&edge.dependent);
                for dep_raw in dep_occurrences {
                    let dep_canon = self.catalog.canonicalize(&dep_raw).clone();
                    if self.catalog.is_collision(&dep_canon) {
                        continue;
                    }
                    let fallback_path = self.display_node_prim_path(&edge.dependent);
                    self.insert_uncertain_occurrence(&dep_canon, &fallback_path, None, reason);
                    let occ_node = DependencyNodeRef::PhysicalOccurrence { key: dep_raw };
                    if !visited.contains(&occ_node) {
                        queue.push(occ_node);
                    }
                    if let Some(entry) = self.catalog.entry(&dep_canon) {
                        let prim_node = DependencyNodeRef::StagePrim {
                            prim_path: entry.preferred.prim_path.clone(),
                        };
                        if !visited.contains(&prim_node) {
                            queue.push(prim_node);
                        }
                    }
                }
                if !visited.contains(&edge.dependent) {
                    queue.push(edge.dependent.clone());
                }
            }
        }
    }

    pub(super) fn collect_uncertain_dependency_edges(&mut self) {
        let edges: Vec<&'a DependencyEdge> = self.graph.uncertain_edges.clone();
        for edge in edges {
            let EdgeProvenance::Uncertain { reason } = &edge.provenance else {
                continue;
            };

            let is_forward_kind = matches!(
                edge.kind,
                DependencyEdgeKind::TypeToInstance
                    | DependencyEdgeKind::InstanceToOccurrence
                    | DependencyEdgeKind::ParentChild
            );

            if is_forward_kind {
                if self.node_is_touched(&edge.source) {
                    let source_prim = self.display_node_prim_path(&edge.source);
                    self.emit_uncertain_for_node(&edge.target, &source_prim, reason);
                }
                continue;
            }

            let target_touched = match &edge.kind {
                DependencyEdgeKind::MaterialBinding { .. } => {
                    self.node_is_touched(&edge.target)
                        || node_prim_path(
                            &edge.target,
                            self.input.baseline,
                            self.input.target,
                            &self.catalog,
                        )
                        .is_some_and(|target_prim| {
                            self.changed_material_paths
                                .iter()
                                .any(|mat_path| is_same_or_descendant_prim(&target_prim, mat_path))
                        })
                }
                _ => self.node_is_touched(&edge.target),
            };

            if target_touched {
                let source_prim = self.display_node_prim_path(&edge.target);
                self.emit_uncertain_for_node(&edge.source, &source_prim, reason);
            } else if self.node_is_directly_changed(&edge.source) {
                let source_prim = self.display_node_prim_path(&edge.source);
                self.emit_uncertain_for_node(&edge.source, &source_prim, reason);
            }
        }
    }

    fn emit_uncertain_for_node(
        &mut self,
        node: &DependencyNodeRef,
        source_prim_path: &str,
        detail: &str,
    ) {
        let reason = UncertainImpactReason::UncertainDependencyEdge {
            source_prim_path: source_prim_path.to_owned(),
            detail: detail.to_owned(),
        };

        let raw_occurrences = self.resolve_node_to_raw_occurrences(node);
        if raw_occurrences.is_empty() {
            let prim_path = self.display_node_prim_path(node);
            let owning_key = match node {
                DependencyNodeRef::Engineering { key } => Some(key.clone()),
                _ => None,
            };
            self.uncertain.insert(UncertainImpactRecord {
                occurrence_key: None,
                prim_path,
                owning_engineering_key: owning_key,
                reason,
            });
            return;
        }

        let mut emitted_canonicals: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
        for raw_key in raw_occurrences {
            let canon_key = self.catalog.canonicalize(&raw_key).clone();
            if !emitted_canonicals.insert(canon_key.clone()) {
                continue;
            }
            if let Some(entry) = self.catalog.entry(&canon_key) {
                self.uncertain.insert(UncertainImpactRecord {
                    occurrence_key: Some(canon_key),
                    prim_path: entry.preferred.prim_path.clone(),
                    owning_engineering_key: entry.preferred.owning_engineering_key.clone(),
                    reason: reason.clone(),
                });
            }
        }
    }

    fn node_is_touched(&self, node: &DependencyNodeRef) -> bool {
        if self.touched_nodes.contains(node) {
            return true;
        }
        if let Some(prim_path) =
            node_prim_path(node, self.input.baseline, self.input.target, &self.catalog)
            && self
                .touched_nodes
                .contains(&DependencyNodeRef::StagePrim { prim_path })
        {
            return true;
        }
        false
    }

    fn node_is_directly_changed(&self, node: &DependencyNodeRef) -> bool {
        if self.directly_changed_nodes.contains(node) {
            return true;
        }
        if let Some(prim_path) =
            node_prim_path(node, self.input.baseline, self.input.target, &self.catalog)
            && self
                .directly_changed_nodes
                .contains(&DependencyNodeRef::StagePrim { prim_path })
        {
            return true;
        }
        false
    }

    fn display_node_prim_path(&self, node: &DependencyNodeRef) -> String {
        if let Some(path) =
            node_prim_path(node, self.input.baseline, self.input.target, &self.catalog)
        {
            return path;
        }
        match node {
            DependencyNodeRef::Engineering { key } => {
                engineering_prim_path(key, self.input.baseline, self.input.target)
                    .unwrap_or_else(|| key.to_entity_key().as_str().to_owned())
            }
            DependencyNodeRef::Asset { identifier } => identifier.clone(),
            other => other.to_canonical_key(),
        }
    }
}
