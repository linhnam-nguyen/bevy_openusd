//! Propagation engine partitioning verified impacted occurrences from uncertain impacts.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonDiagnostic, DependencyNodeRef,
    EngineeringEntityChange, EngineeringEntityKey, EngineeringRole, GenericTechnicalChange,
    GeometryEquivalenceOutcome, ImpactCause, ImpactCauseKind, ImpactedOccurrence,
    OccurrenceEngineeringBinding, PhysicalOccurrenceKey, TechnicalChangeKind,
    TechnicalChangeRecord, TechnicalScopeKind, TechnicalSpecKind, TypeAttributionStatus,
    UncertainImpactRecord,
};

use super::catalog::OccurrenceCatalog;
use super::graph::{DependencyGraph, MaterialBindingEntry};
use super::{
    ImpactPropagationInput, ImpactPropagationOutput, resolve_node_to_raw_occurrences_basic,
};
use crate::typed_engine::is_same_or_descendant_prim;

const STRONGER_THAN_DESCENDANTS: &str = "strongerThanDescendants";

#[derive(Default)]
struct OccurrenceImpactAccumulator {
    causes: BTreeMap<(ImpactCauseKind, bool), u32>,
    effective_material_changed: bool,
}

impl OccurrenceImpactAccumulator {
    fn add_cause(&mut self, kind: ImpactCauseKind, is_direct: bool, hop_depth: u32) {
        self.causes
            .entry((kind, is_direct))
            .and_modify(|existing| {
                if hop_depth < *existing {
                    *existing = hop_depth;
                }
            })
            .or_insert(hop_depth);
    }
}

pub(super) struct PropagationState<'i, 'a> {
    pub(super) input: &'i ImpactPropagationInput<'a>,
    pub(super) catalog: OccurrenceCatalog<'a>,
    pub(super) graph: DependencyGraph<'a>,
    pub(super) uncertain_tech_ids: BTreeSet<u32>,
    tech_by_id: BTreeMap<u32, &'a TechnicalChangeRecord>,
    impacts: BTreeMap<PhysicalOccurrenceKey, OccurrenceImpactAccumulator>,
    pub(super) uncertain: BTreeSet<UncertainImpactRecord>,
    pub(super) extra_diagnostics: Vec<ComparisonDiagnostic>,
    pub(super) reverse_queue: BTreeMap<u32, BTreeSet<DependencyNodeRef>>,
    pub(super) directly_changed_nodes: BTreeSet<DependencyNodeRef>,
    pub(super) touched_nodes: BTreeSet<DependencyNodeRef>,
    pub(super) changed_material_paths: BTreeSet<String>,
    pub(super) type_prim_skip_instances: BTreeMap<String, BTreeSet<PhysicalOccurrenceKey>>,
}

impl<'i, 'a> PropagationState<'i, 'a> {
    pub(super) fn new(input: &'i ImpactPropagationInput<'a>) -> Self {
        let catalog = OccurrenceCatalog::build(input.baseline, input.target, input.collisions);
        let graph =
            DependencyGraph::build(input.baseline, input.target, input.collisions, &catalog);

        let mut uncertain_tech_ids = BTreeSet::new();
        for eval in input.geometry_evaluations {
            if matches!(eval.outcome, GeometryEquivalenceOutcome::Uncertain { .. }) {
                uncertain_tech_ids.extend(eval.technical_change_ids.iter().copied());
            }
        }
        let tech_by_id: BTreeMap<u32, &'a TechnicalChangeRecord> = input
            .technical_records
            .iter()
            .map(|rec| (rec.id, rec))
            .collect();

        Self {
            input,
            catalog,
            graph,
            uncertain_tech_ids,
            tech_by_id,
            impacts: BTreeMap::new(),
            uncertain: BTreeSet::new(),
            extra_diagnostics: Vec::new(),
            reverse_queue: BTreeMap::new(),
            directly_changed_nodes: BTreeSet::new(),
            touched_nodes: BTreeSet::new(),
            changed_material_paths: BTreeSet::new(),
            type_prim_skip_instances: BTreeMap::new(),
        }
    }

    pub(super) fn occurrence_world_transform_changed(
        &self,
        occ_key: &PhysicalOccurrenceKey,
    ) -> bool {
        self.catalog.entry(occ_key).is_some_and(|entry| {
            entry.world_transform_changed(
                self.input.baseline.stage_units.meters_per_unit,
                self.input.target.stage_units.meters_per_unit,
            )
        })
    }

    pub(super) fn verified_entity_categories(
        &self,
        change: &EngineeringEntityChange,
    ) -> ChangeCategorySet {
        if change.presence != ChangePresence::Modified {
            return change.categories;
        }
        if !change
            .technical_change_ids
            .iter()
            .any(|id| self.uncertain_tech_ids.contains(id))
        {
            return change.categories;
        }

        let mut verified = ChangeCategorySet::empty();
        for id in &change.technical_change_ids {
            if self.uncertain_tech_ids.contains(id) {
                continue;
            }
            if let Some(rec) = self.tech_by_id.get(id)
                && !rec.engineering_suppressed
            {
                verified.insert(rec.category);
            }
        }

        match change.role {
            EngineeringRole::Instance => {
                if change.old_type_key != change.new_type_key {
                    verified.insert(ChangeCategory::Type);
                }
                if change.old_display_name != change.new_display_name {
                    verified.insert(ChangeCategory::Properties);
                }
                if let (Some(old_e), Some(new_e)) = (
                    self.input.baseline.engineering_entities.get(&change.key),
                    self.input.target.engineering_entities.get(&change.key),
                ) && old_e.provenance != new_e.provenance
                {
                    verified.insert(ChangeCategory::Hierarchy);
                }
            }
            EngineeringRole::Type => {
                if change.old_display_name != change.new_display_name {
                    verified.insert(ChangeCategory::Type);
                }
                if let (Some(old_t), Some(new_t)) = (
                    self.input.baseline.engineering_types.get(&change.key),
                    self.input.target.engineering_types.get(&change.key),
                ) {
                    let old_origin = match &old_t.attribution {
                        TypeAttributionStatus::VerifiedAuthoredTypePrim {
                            layer_id,
                            prim_path,
                        } => Some((layer_id.as_str(), prim_path.as_str())),
                        _ => None,
                    };
                    let new_origin = match &new_t.attribution {
                        TypeAttributionStatus::VerifiedAuthoredTypePrim {
                            layer_id,
                            prim_path,
                        } => Some((layer_id.as_str(), prim_path.as_str())),
                        _ => None,
                    };
                    if old_origin != new_origin && old_origin.is_some() && new_origin.is_some() {
                        verified.insert(ChangeCategory::Hierarchy);
                    }
                }
            }
        }

        verified
    }

    fn verified_generic_categories(&self, change: &GenericTechnicalChange) -> ChangeCategorySet {
        if change.presence != ChangePresence::Modified {
            return change.categories;
        }
        if !change
            .technical_change_ids
            .iter()
            .any(|id| self.uncertain_tech_ids.contains(id))
        {
            return change.categories;
        }
        let mut verified = ChangeCategorySet::empty();
        for id in &change.technical_change_ids {
            if self.uncertain_tech_ids.contains(id) {
                continue;
            }
            if let Some(rec) = self.tech_by_id.get(id)
                && !rec.engineering_suppressed
            {
                verified.insert(rec.category);
            }
        }
        verified
    }

    pub(super) fn record_impact(
        &mut self,
        raw_occ_key: &PhysicalOccurrenceKey,
        kind: ImpactCauseKind,
        is_direct: bool,
        hop_depth: u32,
        marks_material_changed: bool,
    ) -> Option<PhysicalOccurrenceKey> {
        let canonical = self.catalog.canonicalize(raw_occ_key).clone();
        if self.catalog.is_collision(&canonical) {
            return None;
        }
        let acc = self.impacts.entry(canonical.clone()).or_default();
        acc.add_cause(kind, is_direct, hop_depth);
        if marks_material_changed {
            acc.effective_material_changed = true;
        }
        Some(canonical)
    }

    fn mark_direct_node(&mut self, node: DependencyNodeRef) {
        self.touched_nodes.insert(node.clone());
        self.directly_changed_nodes.insert(node);
    }

    pub(super) fn enqueue_reverse(&mut self, depth: u32, node: DependencyNodeRef) {
        self.touched_nodes.insert(node.clone());
        self.reverse_queue.entry(depth).or_default().insert(node);
    }

    pub(super) fn enqueue_occurrence_for_reverse(
        &mut self,
        depth: u32,
        raw_occ_key: &PhysicalOccurrenceKey,
        mark_direct: bool,
    ) {
        let occ_node = DependencyNodeRef::PhysicalOccurrence {
            key: raw_occ_key.clone(),
        };
        if mark_direct {
            self.mark_direct_node(occ_node.clone());
        }
        self.enqueue_reverse(depth, occ_node);

        let prim_paths = self.catalog.entry(raw_occ_key).map(|entry| {
            let preferred = entry.preferred.prim_path.clone();
            let old = entry
                .baseline
                .filter(|base| base.prim_path != preferred)
                .map(|base| base.prim_path.clone());
            (preferred, old)
        });
        if let Some((preferred_path, old_path)) = prim_paths {
            let prim_node = DependencyNodeRef::StagePrim {
                prim_path: preferred_path,
            };
            if mark_direct {
                self.mark_direct_node(prim_node.clone());
            }
            self.enqueue_reverse(depth, prim_node);

            if let Some(old_prim_path) = old_path {
                let old_prim_node = DependencyNodeRef::StagePrim {
                    prim_path: old_prim_path,
                };
                if mark_direct {
                    self.mark_direct_node(old_prim_node.clone());
                }
                self.enqueue_reverse(depth, old_prim_node);
            }
        }
    }

    pub(super) fn seed_direct_instance_changes(&mut self) {
        let instances = self.input.engineering_instances;
        for change in instances {
            if change.presence == ChangePresence::Unchanged
                || self.input.collisions.colliding_keys.contains(&change.key)
            {
                continue;
            }

            let verified_cats = self.verified_entity_categories(change);
            if change.presence == ChangePresence::Modified && verified_cats.is_empty() {
                continue;
            }

            let eng_node = DependencyNodeRef::Engineering {
                key: change.key.clone(),
            };
            self.mark_direct_node(eng_node.clone());
            self.enqueue_reverse(0, eng_node);

            for prim_path in change
                .new_prim_path
                .iter()
                .chain(change.old_prim_path.iter())
            {
                let prim_node = DependencyNodeRef::StagePrim {
                    prim_path: prim_path.clone(),
                };
                self.mark_direct_node(prim_node.clone());
                self.enqueue_reverse(0, prim_node);
            }

            let raw_occurrences: Vec<PhysicalOccurrenceKey> = self
                .graph
                .instance_to_occurrences
                .get(&change.key)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();

            let propagates_to_descendants =
                matches!(
                    change.presence,
                    ChangePresence::Created | ChangePresence::Deleted
                ) || instance_categories_propagate_to_descendants(verified_cats);
            let transform_only = change.presence == ChangePresence::Modified
                && verified_cats == ChangeCategorySet::from_category(ChangeCategory::Transform);

            let direct_cause = ImpactCauseKind::DirectInstanceChange {
                instance_key: change.key.clone(),
                categories: verified_cats,
            };

            for raw_occ_key in raw_occurrences {
                let Some(canon_key) =
                    self.record_impact(&raw_occ_key, direct_cause.clone(), true, 0, false)
                else {
                    continue;
                };

                self.enqueue_occurrence_for_reverse(0, &raw_occ_key, true);

                let owned_raw_keys: Vec<PhysicalOccurrenceKey> = self
                    .catalog
                    .raw_occurrences_for_canonical(&canon_key)
                    .to_vec();
                for sub_raw in owned_raw_keys {
                    if sub_raw != raw_occ_key {
                        self.enqueue_occurrence_for_reverse(0, &sub_raw, true);
                    }
                }

                if propagates_to_descendants {
                    let parent_prim = self.catalog.entry(&raw_occ_key).map_or_else(
                        || {
                            change
                                .new_prim_path
                                .clone()
                                .or_else(|| change.old_prim_path.clone())
                                .unwrap_or_else(|| raw_occ_key.anchor_prim_path().to_owned())
                        },
                        |entry| entry.preferred.prim_path.clone(),
                    );
                    self.propagate_parent_group_bfs(
                        &raw_occ_key,
                        &canon_key,
                        &parent_prim,
                        verified_cats,
                        transform_only,
                    );
                }
            }
        }
    }

    pub(super) fn seed_shared_type_changes(&mut self) {
        let types = self.input.engineering_types;
        for change in types {
            if change.presence == ChangePresence::Unchanged
                || self.input.collisions.colliding_keys.contains(&change.key)
            {
                continue;
            }

            let verified_cats = self.verified_entity_categories(change);
            if change.presence == ChangePresence::Modified && verified_cats.is_empty() {
                continue;
            }

            let type_node = DependencyNodeRef::Engineering {
                key: change.key.clone(),
            };
            self.mark_direct_node(type_node.clone());
            self.enqueue_reverse(0, type_node);

            let linked_instances: Vec<EngineeringEntityKey> = self
                .graph
                .type_to_instances
                .get(&change.key)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();

            let shared_cause = ImpactCauseKind::SharedTypeChange {
                type_key: change.key.clone(),
                categories: verified_cats,
            };

            let mut linked_canonical_occurrences: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();

            for inst_key in linked_instances {
                let inst_node = DependencyNodeRef::Engineering {
                    key: inst_key.clone(),
                };
                self.touched_nodes.insert(inst_node.clone());
                self.enqueue_reverse(1, inst_node);

                let raw_occurrences: Vec<PhysicalOccurrenceKey> = self
                    .graph
                    .instance_to_occurrences
                    .get(&inst_key)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();

                for raw_occ_key in raw_occurrences {
                    if let Some(canon_key) =
                        self.record_impact(&raw_occ_key, shared_cause.clone(), false, 1, false)
                    {
                        linked_canonical_occurrences.insert(canon_key);
                        self.enqueue_occurrence_for_reverse(1, &raw_occ_key, false);
                    }
                }
            }

            for prim_path in change
                .new_prim_path
                .iter()
                .chain(change.old_prim_path.iter())
            {
                self.type_prim_skip_instances
                    .entry(prim_path.clone())
                    .or_default()
                    .extend(linked_canonical_occurrences.iter().cloned());
                let prim_node = DependencyNodeRef::StagePrim {
                    prim_path: prim_path.clone(),
                };
                self.mark_direct_node(prim_node.clone());
                self.enqueue_reverse(0, prim_node);
            }
        }
    }

    pub(super) fn seed_shared_material_changes(&mut self) {
        let shared_materials = self.input.shared_materials;
        for mat_change in shared_materials {
            if mat_change.presence == ChangePresence::Unchanged {
                continue;
            }
            self.changed_material_paths
                .insert(mat_change.material_prim_path.clone());
        }

        for mat_change in shared_materials {
            if mat_change.presence == ChangePresence::Unchanged {
                continue;
            }

            let mat_node = DependencyNodeRef::StagePrim {
                prim_path: mat_change.material_prim_path.clone(),
            };
            self.mark_direct_node(mat_node.clone());
            self.enqueue_reverse(0, mat_node);

            let cause = ImpactCauseKind::SharedMaterialChange {
                layer_id: mat_change.layer_id.clone(),
                material_prim_path: mat_change.material_prim_path.clone(),
                categories: mat_change.categories,
            };

            let matching_bindings: Vec<MaterialBindingEntry> = self
                .graph
                .verified_material_bindings
                .iter()
                .filter(|binding| {
                    is_same_or_descendant_prim(
                        &binding.target_prim_path,
                        &mat_change.material_prim_path,
                    )
                })
                .cloned()
                .collect();

            let mut seeds: BTreeMap<(PhysicalOccurrenceKey, Option<String>), bool> =
                BTreeMap::new();
            for binding in matching_bindings {
                let stronger = binding.strength.as_deref() == Some(STRONGER_THAN_DESCENDANTS);
                let bound_occurrences = self.resolve_node_to_raw_occurrences(&binding.source_node);
                for occ_key in bound_occurrences {
                    seeds
                        .entry((occ_key, binding.purpose.clone()))
                        .and_modify(|existing| *existing |= stronger)
                        .or_insert(stronger);
                }
            }

            for ((root_occ_key, purpose), stronger_than_descendants) in seeds {
                if self
                    .record_impact(&root_occ_key, cause.clone(), false, 1, true)
                    .is_some()
                {
                    self.enqueue_occurrence_for_reverse(1, &root_occ_key, false);
                }

                self.propagate_material_bfs(
                    &root_occ_key,
                    &cause,
                    &purpose,
                    stronger_than_descendants,
                    &mat_change.material_prim_path,
                );
            }
        }
    }

    pub(super) fn seed_generic_technical_changes(&mut self) {
        let generic_changes = self.input.generic_technical_changes;
        for change in generic_changes {
            if change.presence == ChangePresence::Unchanged {
                continue;
            }

            let verified_cats = self.verified_generic_categories(change);
            if change.presence == ChangePresence::Modified && verified_cats.is_empty() {
                continue;
            }

            let prim_node = DependencyNodeRef::StagePrim {
                prim_path: change.prim_path.clone(),
            };
            self.mark_direct_node(prim_node.clone());
            self.enqueue_reverse(0, prim_node);

            let occurrences: Vec<PhysicalOccurrenceKey> =
                self.catalog.occurrences_at_prim(&change.prim_path).to_vec();

            let transform_only = change.presence == ChangePresence::Modified
                && verified_cats == ChangeCategorySet::from_category(ChangeCategory::Transform);
            let propagates_to_descendants =
                matches!(
                    change.presence,
                    ChangePresence::Created | ChangePresence::Deleted
                ) || generic_categories_propagate_to_descendants(verified_cats);

            for raw_occ_key in occurrences {
                let has_descendants = self.graph.has_children(&raw_occ_key);
                let has_geometry = self.catalog.entry(&raw_occ_key).is_some_and(|entry| {
                    entry.preferred.geometry.is_some()
                        || entry.baseline.is_some_and(|base| base.geometry.is_some())
                });

                self.enqueue_occurrence_for_reverse(0, &raw_occ_key, true);

                let canon_key = self.catalog.canonicalize(&raw_occ_key).clone();
                if has_geometry || !has_descendants {
                    let direct_cause = ImpactCauseKind::DirectGenericChange {
                        layer_id: change.layer_id.clone(),
                        prim_path: change.prim_path.clone(),
                        categories: verified_cats,
                    };
                    self.record_impact(&raw_occ_key, direct_cause, true, 0, false);
                }

                if has_descendants && propagates_to_descendants {
                    self.propagate_parent_group_bfs(
                        &raw_occ_key,
                        &canon_key,
                        &change.prim_path,
                        verified_cats,
                        transform_only,
                    );
                }
            }
        }
    }

    pub(super) fn seed_stage_unit_context_changes(&mut self) {
        let has_stage_layer_change = self
            .input
            .stage_and_layer_changes
            .iter()
            .any(|change| change.presence != ChangePresence::Unchanged);
        if !has_stage_layer_change {
            return;
        }

        let mut changed_unit_fields: BTreeSet<String> = BTreeSet::new();
        for record in self.input.technical_records {
            if record.engineering_suppressed
                || record.scope != TechnicalScopeKind::StageOrLayerMetadata
            {
                continue;
            }
            let Some(field_name) = record.field_name.as_deref() else {
                continue;
            };
            if !matches!(field_name, "metersPerUnit" | "upAxis") {
                continue;
            }
            if record.change_kind == TechnicalChangeKind::StageUnitContextChanged
                || record.spec_key.spec_kind() == TechnicalSpecKind::PseudoRoot
            {
                changed_unit_fields.insert(field_name.to_owned());
            }
        }

        if changed_unit_fields.is_empty() {
            return;
        }

        let up_axis_changed = changed_unit_fields.contains("upAxis");
        let verified_unit_geom_occs = self.collect_verified_stage_unit_geometry_occurrences();
        let canonical_keys: Vec<PhysicalOccurrenceKey> =
            self.catalog.raw_by_canonical.keys().cloned().collect();

        for canon_key in canonical_keys {
            if self.catalog.is_collision(&canon_key) {
                continue;
            }
            let world_changed = self.occurrence_world_transform_changed(&canon_key);
            let geom_unit_changed = verified_unit_geom_occs.contains(&canon_key);
            if !up_axis_changed && !world_changed && !geom_unit_changed {
                continue;
            }
            for field_name in &changed_unit_fields {
                self.record_impact(
                    &canon_key,
                    ImpactCauseKind::StageUnitContextChange {
                        field_name: field_name.clone(),
                    },
                    false,
                    1,
                    false,
                );
            }
        }
    }

    fn collect_verified_stage_unit_geometry_occurrences(&self) -> BTreeSet<PhysicalOccurrenceKey> {
        let mut affected = BTreeSet::new();
        for record in self.input.technical_records {
            if record.engineering_suppressed
                || record.scope == TechnicalScopeKind::StageOrLayerMetadata
                || record.change_kind != TechnicalChangeKind::StageUnitContextChanged
                || self.uncertain_tech_ids.contains(&record.id)
            {
                continue;
            }

            if let Some(eng_key) = &record.attributed_engineering_key {
                match eng_key.role() {
                    EngineeringRole::Instance => {
                        if let Some(occs) = self.graph.instance_to_occurrences.get(eng_key) {
                            for raw in occs {
                                affected.insert(self.catalog.canonicalize(raw).clone());
                            }
                        }
                    }
                    EngineeringRole::Type => {
                        if let Some(instances) = self.graph.type_to_instances.get(eng_key) {
                            for inst_key in instances {
                                if let Some(occs) = self.graph.instance_to_occurrences.get(inst_key)
                                {
                                    for raw in occs {
                                        affected.insert(self.catalog.canonicalize(raw).clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }

            for raw in self.catalog.occurrences_at_prim(&record.prim_path) {
                affected.insert(self.catalog.canonicalize(raw).clone());
            }
        }
        affected
    }

    pub(super) fn resolve_node_to_raw_occurrences(
        &self,
        node: &DependencyNodeRef,
    ) -> Vec<PhysicalOccurrenceKey> {
        match node {
            DependencyNodeRef::Engineering { key } => self
                .graph
                .instance_to_occurrences
                .get(key)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default(),
            other => resolve_node_to_raw_occurrences_basic(
                other,
                self.input.baseline,
                self.input.target,
                &self.catalog,
            ),
        }
    }

    pub(super) fn finish(self) -> ImpactPropagationOutput {
        let base_mpu = self.input.baseline.stage_units.meters_per_unit;
        let target_mpu = self.input.target.stage_units.meters_per_unit;
        let mut impacted_occurrences = Vec::with_capacity(self.impacts.len());

        for (key, acc) in self.impacts {
            if self.catalog.is_collision(&key) {
                continue;
            }
            let Some(entry) = self.catalog.entry(&key) else {
                continue;
            };
            let mut causes: Vec<ImpactCause> = acc
                .causes
                .into_iter()
                .map(|((kind, is_direct), hop_depth)| ImpactCause {
                    kind,
                    is_direct,
                    hop_depth,
                })
                .collect();
            causes.sort();
            if causes.is_empty() {
                continue;
            }

            let is_direct = causes.iter().any(|cause| cause.is_direct);
            let is_indirect = causes.iter().any(|cause| !cause.is_direct);
            let effective_world_transform_changed =
                entry.world_transform_changed(base_mpu, target_mpu);
            let effective_material_changed =
                acc.effective_material_changed || causes.iter().any(cause_has_direct_appearance);

            let type_key = entry.preferred.type_key.clone().or_else(|| {
                if let OccurrenceEngineeringBinding::VerifiedInstance { key: inst_key } =
                    &entry.preferred.binding
                {
                    self.input
                        .target
                        .engineering_entities
                        .get(inst_key)
                        .or_else(|| self.input.baseline.engineering_entities.get(inst_key))
                        .and_then(|record| record.type_key.clone())
                } else {
                    None
                }
            });

            impacted_occurrences.push(ImpactedOccurrence {
                key,
                prim_path: entry.preferred.prim_path.clone(),
                binding: entry.preferred.binding.clone(),
                owning_engineering_key: entry.preferred.owning_engineering_key.clone(),
                type_key,
                is_direct,
                is_indirect,
                effective_world_transform_changed,
                effective_material_changed,
                causes,
            });
        }

        let mut extra_diagnostics = self.extra_diagnostics;
        extra_diagnostics.sort();
        extra_diagnostics.dedup();

        ImpactPropagationOutput {
            impacted_occurrences,
            uncertain_impacts: self.uncertain.into_iter().collect(),
            extra_diagnostics,
        }
    }
}

fn instance_categories_propagate_to_descendants(categories: ChangeCategorySet) -> bool {
    categories.contains(ChangeCategory::Transform)
        || categories.contains(ChangeCategory::VisibilityAndState)
        || categories.contains(ChangeCategory::Hierarchy)
        || categories.contains(ChangeCategory::Composition)
        || categories.contains(ChangeCategory::Appearance)
}

fn generic_categories_propagate_to_descendants(categories: ChangeCategorySet) -> bool {
    categories.contains(ChangeCategory::Transform)
        || categories.contains(ChangeCategory::VisibilityAndState)
        || categories.contains(ChangeCategory::Appearance)
        || categories.contains(ChangeCategory::Hierarchy)
        || categories.contains(ChangeCategory::Composition)
        || categories.contains(ChangeCategory::SchemaAndKind)
}

fn cause_has_direct_appearance(cause: &ImpactCause) -> bool {
    if !cause.is_direct {
        return false;
    }
    match &cause.kind {
        ImpactCauseKind::DirectInstanceChange { categories, .. }
        | ImpactCauseKind::DirectGenericChange { categories, .. } => {
            categories.contains(ChangeCategory::Appearance)
        }
        _ => false,
    }
}
