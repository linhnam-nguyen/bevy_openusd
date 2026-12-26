//! Indexed dependency graph spanning type, occurrence, hierarchy, material, and reverse edges.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    CompositionArcKind, DependencyEdge, DependencyEdgeKind, DependencyNodeRef,
    DerivedSemanticIndex, EdgeProvenance, EngineeringEntityKey, OccurrenceEngineeringBinding,
    PhysicalOccurrenceKey,
};

use super::catalog::OccurrenceCatalog;
use super::{node_prim_path, resolve_node_to_raw_occurrences_basic, spec_prim_path};
use crate::typed_engine::{CollisionContext, is_same_or_descendant_prim};

#[derive(Clone, Debug)]
pub(super) struct LocalMaterialBinding {
    pub(super) purpose: Option<String>,
    pub(super) target_prim_path: String,
}

#[derive(Clone, Debug)]
pub(super) struct MaterialBindingEntry {
    pub(super) source_node: DependencyNodeRef,
    pub(super) target_prim_path: String,
    pub(super) purpose: Option<String>,
    pub(super) strength: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) enum ReverseEdgeKind {
    Relationship(String),
    Composition(CompositionArcKind),
}

#[derive(Clone, Debug)]
pub(super) struct ReverseEdge {
    pub(super) dependent: DependencyNodeRef,
    pub(super) kind: ReverseEdgeKind,
}

pub(super) struct DependencyGraph<'a> {
    pub(super) type_to_instances: BTreeMap<EngineeringEntityKey, BTreeSet<EngineeringEntityKey>>,
    pub(super) instance_to_occurrences:
        BTreeMap<EngineeringEntityKey, BTreeSet<PhysicalOccurrenceKey>>,
    pub(super) parent_to_children: BTreeMap<PhysicalOccurrenceKey, BTreeSet<PhysicalOccurrenceKey>>,
    pub(super) verified_material_bindings: Vec<MaterialBindingEntry>,
    local_material_bindings_target: BTreeMap<PhysicalOccurrenceKey, Vec<LocalMaterialBinding>>,
    local_material_bindings_baseline: BTreeMap<PhysicalOccurrenceKey, Vec<LocalMaterialBinding>>,
    pub(super) reverse_edges_by_node: BTreeMap<DependencyNodeRef, Vec<ReverseEdge>>,
    pub(super) uncertain_edges: Vec<&'a DependencyEdge>,
}

impl<'a> DependencyGraph<'a> {
    pub(super) fn build(
        baseline: &'a DerivedSemanticIndex,
        target: &'a DerivedSemanticIndex,
        collisions: &CollisionContext,
        catalog: &OccurrenceCatalog<'a>,
    ) -> Self {
        let mut graph = Self {
            type_to_instances: BTreeMap::new(),
            instance_to_occurrences: BTreeMap::new(),
            parent_to_children: BTreeMap::new(),
            verified_material_bindings: Vec::new(),
            local_material_bindings_target: BTreeMap::new(),
            local_material_bindings_baseline: BTreeMap::new(),
            reverse_edges_by_node: BTreeMap::new(),
            uncertain_edges: Vec::new(),
        };

        graph.seed_record_links(baseline, target, collisions, catalog);
        let verified_edges = graph.partition_dependency_edges(baseline, target, catalog);
        graph.index_verified_edges(&verified_edges, baseline, target, collisions, catalog);
        graph.uncertain_edges.sort();
        graph
    }

    fn seed_record_links(
        &mut self,
        baseline: &'a DerivedSemanticIndex,
        target: &'a DerivedSemanticIndex,
        collisions: &CollisionContext,
        catalog: &OccurrenceCatalog<'a>,
    ) {
        for index in [target, baseline] {
            for (type_key, type_rec) in &index.engineering_types {
                if collisions.colliding_keys.contains(type_key) {
                    continue;
                }
                for inst_key in &type_rec.instance_keys {
                    if !collisions.colliding_keys.contains(inst_key) {
                        self.type_to_instances
                            .entry(type_key.clone())
                            .or_default()
                            .insert(inst_key.clone());
                    }
                }
            }
            for (inst_key, inst_rec) in &index.engineering_entities {
                if collisions.colliding_keys.contains(inst_key) {
                    continue;
                }
                if let Some(type_key) = &inst_rec.type_key
                    && !collisions.colliding_keys.contains(type_key)
                {
                    self.type_to_instances
                        .entry(type_key.clone())
                        .or_default()
                        .insert(inst_key.clone());
                }
            }
        }

        for (occ_key, entry) in &catalog.entries {
            if catalog.is_collision(occ_key) {
                continue;
            }
            if let OccurrenceEngineeringBinding::VerifiedInstance { key: inst_key } =
                &entry.preferred.binding
                && !collisions.colliding_keys.contains(inst_key)
            {
                self.instance_to_occurrences
                    .entry(inst_key.clone())
                    .or_default()
                    .insert(occ_key.clone());
            }
        }
    }

    fn partition_dependency_edges(
        &mut self,
        baseline: &'a DerivedSemanticIndex,
        target: &'a DerivedSemanticIndex,
        catalog: &OccurrenceCatalog<'a>,
    ) -> Vec<&'a DependencyEdge> {
        let mut verified_edges: Vec<&'a DependencyEdge> = Vec::new();
        let mut seen_verified: BTreeSet<&'a DependencyEdge> = BTreeSet::new();
        let mut seen_uncertain: BTreeSet<&'a DependencyEdge> = BTreeSet::new();

        for (is_target, index) in [(true, target), (false, baseline)] {
            for edge in &index.dependencies {
                if matches!(edge.provenance, EdgeProvenance::Uncertain { .. }) {
                    if seen_uncertain.insert(edge) {
                        self.uncertain_edges.push(edge);
                    }
                    continue;
                }

                if let DependencyEdgeKind::MaterialBinding { purpose, .. } = &edge.kind
                    && let Some(target_prim_path) =
                        node_prim_path(&edge.target, baseline, target, catalog)
                {
                    let local_map = if is_target {
                        &mut self.local_material_bindings_target
                    } else {
                        &mut self.local_material_bindings_baseline
                    };
                    for occ_key in resolve_node_to_raw_occurrences_basic(
                        &edge.source,
                        baseline,
                        target,
                        catalog,
                    ) {
                        local_map
                            .entry(occ_key)
                            .or_default()
                            .push(LocalMaterialBinding {
                                purpose: purpose.clone(),
                                target_prim_path: target_prim_path.clone(),
                            });
                    }
                }

                if seen_verified.insert(edge) {
                    verified_edges.push(edge);
                }
            }
        }

        verified_edges
    }

    fn index_verified_edges(
        &mut self,
        verified_edges: &[&'a DependencyEdge],
        baseline: &'a DerivedSemanticIndex,
        target: &'a DerivedSemanticIndex,
        collisions: &CollisionContext,
        catalog: &OccurrenceCatalog<'a>,
    ) {
        let mut composed_relationships: BTreeSet<(String, String, String)> = BTreeSet::new();
        for edge in verified_edges {
            if let DependencyEdgeKind::Relationship { name, .. } = &edge.kind
                && matches!(edge.source, DependencyNodeRef::PhysicalOccurrence { .. })
                && let (Some(src_prim), Some(tgt_prim)) = (
                    node_prim_path(&edge.source, baseline, target, catalog),
                    node_prim_path(&edge.target, baseline, target, catalog),
                )
            {
                composed_relationships.insert((src_prim, tgt_prim, name.clone()));
            }
        }

        let mut seen_reverse: BTreeSet<(DependencyNodeRef, DependencyNodeRef, String)> =
            BTreeSet::new();

        for edge in verified_edges {
            match &edge.kind {
                DependencyEdgeKind::EngineeringOwnsSpec => {}
                DependencyEdgeKind::TypeToInstance => {
                    if let (
                        DependencyNodeRef::Engineering { key: type_key },
                        DependencyNodeRef::Engineering { key: inst_key },
                    ) = (&edge.source, &edge.target)
                        && !collisions.colliding_keys.contains(type_key)
                        && !collisions.colliding_keys.contains(inst_key)
                    {
                        self.type_to_instances
                            .entry(type_key.clone())
                            .or_default()
                            .insert(inst_key.clone());
                    }
                }
                DependencyEdgeKind::InstanceToOccurrence => {
                    if let (
                        DependencyNodeRef::Engineering { key: inst_key },
                        DependencyNodeRef::PhysicalOccurrence { key: occ_key },
                    ) = (&edge.source, &edge.target)
                        && !collisions.colliding_keys.contains(inst_key)
                        && !catalog.is_collision(occ_key)
                        && catalog.entry(occ_key).is_some()
                    {
                        self.instance_to_occurrences
                            .entry(inst_key.clone())
                            .or_default()
                            .insert(occ_key.clone());
                    }
                }
                DependencyEdgeKind::ParentChild => match (&edge.source, &edge.target) {
                    (
                        DependencyNodeRef::PhysicalOccurrence { key: parent_key },
                        DependencyNodeRef::PhysicalOccurrence { key: child_key },
                    ) => {
                        if catalog.entry(parent_key).is_some() && catalog.entry(child_key).is_some()
                        {
                            self.parent_to_children
                                .entry(parent_key.clone())
                                .or_default()
                                .insert(child_key.clone());
                        }
                    }
                    (
                        DependencyNodeRef::StagePrim {
                            prim_path: parent_prim,
                        },
                        DependencyNodeRef::StagePrim {
                            prim_path: child_prim,
                        },
                    ) => {
                        for parent_key in catalog.occurrences_at_prim(parent_prim) {
                            for child_key in catalog.occurrences_at_prim(child_prim) {
                                if parent_key.placement_chain() == child_key.placement_chain() {
                                    self.parent_to_children
                                        .entry(parent_key.clone())
                                        .or_default()
                                        .insert(child_key.clone());
                                }
                            }
                        }
                    }
                    _ => {}
                },
                DependencyEdgeKind::MaterialBinding {
                    purpose, strength, ..
                } => {
                    if let Some(target_prim_path) =
                        node_prim_path(&edge.target, baseline, target, catalog)
                    {
                        self.verified_material_bindings.push(MaterialBindingEntry {
                            source_node: edge.source.clone(),
                            target_prim_path,
                            purpose: purpose.clone(),
                            strength: strength.clone(),
                        });
                    }
                }
                DependencyEdgeKind::Relationship { name, .. } => {
                    if matches!(edge.source, DependencyNodeRef::TechnicalSpec { .. })
                        && let (Some(src_prim), Some(tgt_prim)) = (
                            node_prim_path(&edge.source, baseline, target, catalog),
                            node_prim_path(&edge.target, baseline, target, catalog),
                        )
                        && composed_relationships.contains(&(src_prim, tgt_prim, name.clone()))
                    {
                        continue;
                    }
                    self.insert_reverse_edge(
                        edge,
                        ReverseEdgeKind::Relationship(name.clone()),
                        &format!("rel:{name}"),
                        baseline,
                        target,
                        &mut seen_reverse,
                    );
                }
                DependencyEdgeKind::Composition { arc_kind, .. } => {
                    self.insert_reverse_edge(
                        edge,
                        ReverseEdgeKind::Composition(arc_kind.clone()),
                        &format!("comp:{arc_kind:?}"),
                        baseline,
                        target,
                        &mut seen_reverse,
                    );
                }
            }
        }
    }

    fn insert_reverse_edge(
        &mut self,
        edge: &DependencyEdge,
        kind: ReverseEdgeKind,
        dedup_tag: &str,
        baseline: &DerivedSemanticIndex,
        target: &DerivedSemanticIndex,
        seen_reverse: &mut BTreeSet<(DependencyNodeRef, DependencyNodeRef, String)>,
    ) {
        let dedup_key = (
            edge.target.clone(),
            edge.source.clone(),
            dedup_tag.to_owned(),
        );
        if seen_reverse.insert(dedup_key) {
            self.reverse_edges_by_node
                .entry(edge.target.clone())
                .or_default()
                .push(ReverseEdge {
                    dependent: edge.source.clone(),
                    kind: kind.clone(),
                });
        }
        if let DependencyNodeRef::TechnicalSpec { key } = &edge.target {
            let prim_path = spec_prim_path(key, baseline, target);
            let prim_node = DependencyNodeRef::StagePrim { prim_path };
            let prim_dedup = (prim_node.clone(), edge.source.clone(), dedup_tag.to_owned());
            if seen_reverse.insert(prim_dedup) {
                self.reverse_edges_by_node
                    .entry(prim_node)
                    .or_default()
                    .push(ReverseEdge {
                        dependent: edge.source.clone(),
                        kind,
                    });
            }
        }
    }

    pub(super) fn has_children(&self, occ_key: &PhysicalOccurrenceKey) -> bool {
        self.parent_to_children
            .get(occ_key)
            .is_some_and(|children| !children.is_empty())
    }

    pub(super) fn has_local_override_to_different_material(
        &self,
        occ_key: &PhysicalOccurrenceKey,
        ancestor_purpose: &Option<String>,
        changed_material_prim_path: &str,
        catalog: &OccurrenceCatalog<'_>,
    ) -> bool {
        let bindings = match catalog.entry(occ_key) {
            Some(entry) if entry.target.is_some() => {
                self.local_material_bindings_target.get(occ_key)
            }
            _ => self.local_material_bindings_baseline.get(occ_key),
        };
        let Some(bindings) = bindings else {
            return false;
        };
        bindings.iter().any(|local| {
            local.purpose == *ancestor_purpose
                && !is_same_or_descendant_prim(&local.target_prim_path, changed_material_prim_path)
        })
    }
}
