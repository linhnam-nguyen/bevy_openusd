//! Physical occurrence catalog, canonical sub-mesh rollup, and unit-normalized transform checks.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    DerivedSemanticIndex, EngineeringEntityKey, OccurrenceEngineeringBinding,
    PhysicalOccurrenceKey, PhysicalOccurrenceRecord,
};

use crate::typed_engine::values::canonical_f64_eq;
use crate::typed_engine::{CollisionContext, is_same_or_descendant_prim};

pub(super) struct OccurrenceEntry<'a> {
    pub(super) baseline: Option<&'a PhysicalOccurrenceRecord>,
    pub(super) target: Option<&'a PhysicalOccurrenceRecord>,
    pub(super) preferred: &'a PhysicalOccurrenceRecord,
}

impl<'a> OccurrenceEntry<'a> {
    /// Returns `true` when this surviving occurrence's physical world transform changed,
    /// normalizing stage-unit translations by `baseline_meters_per_unit` vs `target_meters_per_unit`.
    pub(super) fn world_transform_changed(
        &self,
        baseline_meters_per_unit: f64,
        target_meters_per_unit: f64,
    ) -> bool {
        let (Some(base), Some(targ)) = (self.baseline, self.target) else {
            return false;
        };
        if !baseline_meters_per_unit.is_finite()
            || baseline_meters_per_unit <= 0.0
            || !target_meters_per_unit.is_finite()
            || target_meters_per_unit <= 0.0
        {
            return true;
        }
        if canonical_f64_eq(baseline_meters_per_unit, target_meters_per_unit) {
            return base.world_transform != targ.world_transform;
        }
        if base.world_transform.rotation_quantized != targ.world_transform.rotation_quantized
            || base.world_transform.scale_quantized != targ.world_transform.scale_quantized
        {
            return true;
        }
        let quant_eps = 0.5 * (baseline_meters_per_unit + target_meters_per_unit) + 1e-9;
        for axis in 0..3 {
            let b_phys =
                (base.world_transform.translation_mm[axis] as f64) * baseline_meters_per_unit;
            let t_phys =
                (targ.world_transform.translation_mm[axis] as f64) * target_meters_per_unit;
            if !b_phys.is_finite() || !t_phys.is_finite() || (b_phys - t_phys).abs() > quant_eps {
                return true;
            }
        }
        false
    }

    pub(super) fn is_surviving(&self) -> bool {
        self.baseline.is_some() && self.target.is_some()
    }

    pub(super) fn unresolved_collision(&self) -> Option<(&'a EngineeringEntityKey, &'a str)> {
        if let Some(record) = self.target
            && let OccurrenceEngineeringBinding::UnresolvedCollision {
                conflicting_key,
                reason,
            } = &record.binding
        {
            return Some((conflicting_key, reason.as_str()));
        }
        if let Some(record) = self.baseline
            && let OccurrenceEngineeringBinding::UnresolvedCollision {
                conflicting_key,
                reason,
            } = &record.binding
        {
            return Some((conflicting_key, reason.as_str()));
        }
        None
    }
}

pub(super) struct OccurrenceCatalog<'a> {
    pub(super) entries: BTreeMap<PhysicalOccurrenceKey, OccurrenceEntry<'a>>,
    canonical_by_raw: BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceKey>,
    pub(super) raw_by_canonical: BTreeMap<PhysicalOccurrenceKey, Vec<PhysicalOccurrenceKey>>,
    by_prim_path: BTreeMap<String, Vec<PhysicalOccurrenceKey>>,
    collision_keys: BTreeSet<PhysicalOccurrenceKey>,
}

impl<'a> OccurrenceCatalog<'a> {
    pub(super) fn build(
        baseline: &'a DerivedSemanticIndex,
        target: &'a DerivedSemanticIndex,
        collisions: &CollisionContext,
    ) -> Self {
        let mut all_keys: BTreeSet<&'a PhysicalOccurrenceKey> = BTreeSet::new();
        all_keys.extend(baseline.physical_occurrences.keys());
        all_keys.extend(target.physical_occurrences.keys());

        let mut entries: BTreeMap<PhysicalOccurrenceKey, OccurrenceEntry<'a>> = BTreeMap::new();
        let mut by_prim_path: BTreeMap<String, Vec<PhysicalOccurrenceKey>> = BTreeMap::new();
        let mut collision_keys: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
        let mut verified_instances: BTreeMap<
            EngineeringEntityKey,
            Vec<&'a PhysicalOccurrenceRecord>,
        > = BTreeMap::new();

        for key in all_keys {
            let base_rec = baseline.physical_occurrences.get(key);
            let target_rec = target.physical_occurrences.get(key);
            let Some(preferred) = target_rec.or(base_rec) else {
                continue;
            };
            let entry = OccurrenceEntry {
                baseline: base_rec,
                target: target_rec,
                preferred,
            };

            let is_collision = entry.unresolved_collision().is_some()
                || match &preferred.binding {
                    OccurrenceEngineeringBinding::VerifiedInstance { key: eng_key }
                    | OccurrenceEngineeringBinding::VerifiedType { key: eng_key } => {
                        collisions.colliding_keys.contains(eng_key)
                    }
                    OccurrenceEngineeringBinding::GenericTechnical => preferred
                        .owning_engineering_key
                        .as_ref()
                        .is_some_and(|eng_key| collisions.colliding_keys.contains(eng_key)),
                    OccurrenceEngineeringBinding::UnresolvedCollision { .. } => true,
                };
            if is_collision {
                collision_keys.insert(key.clone());
            } else if let OccurrenceEngineeringBinding::VerifiedInstance { key: inst_key } =
                &preferred.binding
            {
                verified_instances
                    .entry(inst_key.clone())
                    .or_default()
                    .push(preferred);
            }

            by_prim_path
                .entry(preferred.prim_path.clone())
                .or_default()
                .push(key.clone());
            if let Some(base) = base_rec
                && base.prim_path != preferred.prim_path
            {
                by_prim_path
                    .entry(base.prim_path.clone())
                    .or_default()
                    .push(key.clone());
            }

            entries.insert(key.clone(), entry);
        }

        for keys in by_prim_path.values_mut() {
            keys.sort();
            keys.dedup();
        }

        let mut canonical_by_raw: BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceKey> =
            BTreeMap::new();
        let mut raw_by_canonical: BTreeMap<PhysicalOccurrenceKey, Vec<PhysicalOccurrenceKey>> =
            BTreeMap::new();

        for (raw_key, entry) in &entries {
            let canonical =
                resolve_canonical_occurrence(entry.preferred, &verified_instances, &collision_keys);
            canonical_by_raw.insert(raw_key.clone(), canonical.clone());
            raw_by_canonical
                .entry(canonical)
                .or_default()
                .push(raw_key.clone());
        }

        Self {
            entries,
            canonical_by_raw,
            raw_by_canonical,
            by_prim_path,
            collision_keys,
        }
    }

    pub(super) fn canonicalize<'b>(
        &'b self,
        raw: &'b PhysicalOccurrenceKey,
    ) -> &'b PhysicalOccurrenceKey {
        self.canonical_by_raw.get(raw).unwrap_or(raw)
    }

    pub(super) fn is_collision(&self, key: &PhysicalOccurrenceKey) -> bool {
        self.collision_keys.contains(key)
    }

    pub(super) fn entry(&self, key: &PhysicalOccurrenceKey) -> Option<&OccurrenceEntry<'a>> {
        self.entries.get(key)
    }

    pub(super) fn occurrences_at_prim(&self, prim_path: &str) -> &[PhysicalOccurrenceKey] {
        self.by_prim_path.get(prim_path).map_or(&[], Vec::as_slice)
    }

    pub(super) fn raw_occurrences_for_canonical(
        &self,
        canonical: &PhysicalOccurrenceKey,
    ) -> &[PhysicalOccurrenceKey] {
        self.raw_by_canonical
            .get(canonical)
            .map_or(&[], Vec::as_slice)
    }
}

fn resolve_canonical_occurrence(
    record: &PhysicalOccurrenceRecord,
    verified_instances: &BTreeMap<EngineeringEntityKey, Vec<&PhysicalOccurrenceRecord>>,
    collision_keys: &BTreeSet<PhysicalOccurrenceKey>,
) -> PhysicalOccurrenceKey {
    if collision_keys.contains(&record.key)
        || record.binding != OccurrenceEngineeringBinding::GenericTechnical
    {
        return record.key.clone();
    }
    let Some(owner_key) = &record.owning_engineering_key else {
        return record.key.clone();
    };
    let Some(candidates) = verified_instances.get(owner_key) else {
        return record.key.clone();
    };

    let mut best: Option<&PhysicalOccurrenceRecord> = None;
    for candidate in candidates {
        if candidate.key.placement_chain() != record.key.placement_chain() {
            continue;
        }
        if !is_same_or_descendant_prim(&record.prim_path, &candidate.prim_path) {
            continue;
        }
        let is_better = match best {
            None => true,
            Some(current) => {
                candidate.prim_path.len() > current.prim_path.len()
                    || (candidate.prim_path.len() == current.prim_path.len()
                        && candidate.key < current.key)
            }
        };
        if is_better {
            best = Some(candidate);
        }
    }

    best.map_or_else(|| record.key.clone(), |owner| owner.key.clone())
}
