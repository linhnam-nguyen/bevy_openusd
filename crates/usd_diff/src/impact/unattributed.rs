//! Detection of identical verified geometry edits across instances lacking shared type proof.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    CanonicalValue, ChangeCategory, ChangePresence, ComparisonDiagnostic, EngineeringEntityChange,
    EngineeringEntityKey, HashDigest, PhysicalOccurrenceKey, TechnicalChangeKind,
    UncertainImpactReason, UncertainImpactRecord,
};

use super::propagation::PropagationState;

impl PropagationState<'_, '_> {
    pub(super) fn detect_unattributed_shared_geometry_changes(&mut self) {
        let mut candidates_by_fingerprint: BTreeMap<
            GeometryDeltaFingerprint,
            BTreeSet<EngineeringEntityKey>,
        > = BTreeMap::new();
        let mut prim_path_by_instance: BTreeMap<EngineeringEntityKey, String> = BTreeMap::new();

        let instances = self.input.engineering_instances;
        for change in instances {
            if change.presence != ChangePresence::Modified
                || change.old_type_key.is_some()
                || change.new_type_key.is_some()
                || self.input.collisions.colliding_keys.contains(&change.key)
            {
                continue;
            }
            if !self
                .verified_entity_categories(change)
                .contains(ChangeCategory::Geometry)
            {
                continue;
            }

            if let Some(fingerprint) = self.compute_geometry_delta_fingerprint(change) {
                candidates_by_fingerprint
                    .entry(fingerprint)
                    .or_default()
                    .insert(change.key.clone());
                let prim_path = change
                    .new_prim_path
                    .clone()
                    .or_else(|| change.old_prim_path.clone())
                    .unwrap_or_else(|| change.key.to_entity_key().as_str().to_owned());
                prim_path_by_instance.insert(change.key.clone(), prim_path);
            }
        }

        for instance_keys_set in candidates_by_fingerprint.into_values() {
            if instance_keys_set.len() < 2 {
                continue;
            }
            let instance_keys: Vec<EngineeringEntityKey> = instance_keys_set.into_iter().collect();
            let detail = format!(
                "{} instances without verified engineering type attribution share an identical physical geometry change; shared type origin remains unverified",
                instance_keys.len()
            );

            self.extra_diagnostics
                .push(ComparisonDiagnostic::UnattributedSharedGeometryChange {
                    instance_keys: instance_keys.clone(),
                    detail: detail.clone(),
                });

            let reason = UncertainImpactReason::UnknownTypeOrigin { detail };
            for inst_key in instance_keys {
                let raw_occurrences: Vec<PhysicalOccurrenceKey> = self
                    .graph
                    .instance_to_occurrences
                    .get(&inst_key)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();

                let mut canonical_keys: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
                for raw in raw_occurrences {
                    canonical_keys.insert(self.catalog.canonicalize(&raw).clone());
                }

                if canonical_keys.is_empty() {
                    let prim_path = prim_path_by_instance
                        .get(&inst_key)
                        .cloned()
                        .unwrap_or_else(|| inst_key.to_entity_key().as_str().to_owned());
                    self.uncertain.insert(UncertainImpactRecord {
                        occurrence_key: None,
                        prim_path,
                        owning_engineering_key: Some(inst_key),
                        reason: reason.clone(),
                    });
                } else {
                    for canon_key in canonical_keys {
                        let prim_path = self.catalog.entry(&canon_key).map_or_else(
                            || canon_key.anchor_prim_path().to_owned(),
                            |entry| entry.preferred.prim_path.clone(),
                        );
                        self.uncertain.insert(UncertainImpactRecord {
                            occurrence_key: Some(canon_key),
                            prim_path,
                            owning_engineering_key: Some(inst_key.clone()),
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }
    }

    fn compute_geometry_delta_fingerprint(
        &self,
        change: &EngineeringEntityChange,
    ) -> Option<GeometryDeltaFingerprint> {
        let mut tech_deltas: Vec<TechnicalGeometryDeltaEntry> = Vec::new();
        let mut has_value_payload = false;

        for record in self.input.technical_records {
            if record.engineering_suppressed
                || record.category != ChangeCategory::Geometry
                || record.attributed_engineering_key.as_ref() != Some(&change.key)
                || self.uncertain_tech_ids.contains(&record.id)
            {
                continue;
            }
            if record.old_value.is_some()
                || record.new_value.is_some()
                || !record.old_ordered_targets.is_empty()
                || !record.new_ordered_targets.is_empty()
            {
                has_value_payload = true;
            }

            let relative_suffix = relative_prim_suffix(
                &record.prim_path,
                change.new_prim_path.as_deref(),
                change.old_prim_path.as_deref(),
            );
            tech_deltas.push(TechnicalGeometryDeltaEntry {
                relative_suffix,
                change_kind: record.change_kind,
                field_name: record.field_name.clone(),
                old_value_canonical: canonicalize_opt_value(record.old_value.as_ref()),
                new_value_canonical: canonicalize_opt_value(record.new_value.as_ref()),
                old_targets: record.old_ordered_targets.clone(),
                new_targets: record.new_ordered_targets.clone(),
            });
        }

        if has_value_payload && !tech_deltas.is_empty() {
            tech_deltas.sort();
            return Some(GeometryDeltaFingerprint::TechnicalDeltas(tech_deltas));
        }

        let mut geom_signatures: Vec<GeometrySignatureFingerprintEntry> = Vec::new();
        let raw_occurrences: Vec<PhysicalOccurrenceKey> = self
            .graph
            .instance_to_occurrences
            .get(&change.key)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();

        let mut inspected: BTreeSet<PhysicalOccurrenceKey> = BTreeSet::new();
        for raw_occ in raw_occurrences {
            let canon = self.catalog.canonicalize(&raw_occ);
            for member in self.catalog.raw_occurrences_for_canonical(canon) {
                if !inspected.insert(member.clone()) {
                    continue;
                }
                if let Some(entry) = self.catalog.entry(member)
                    && let Some(target_occ) = entry.target
                    && let Some(geom) = &target_occ.geometry
                {
                    let relative_suffix = relative_prim_suffix(
                        &target_occ.prim_path,
                        change.new_prim_path.as_deref(),
                        change.old_prim_path.as_deref(),
                    );
                    geom_signatures.push(GeometrySignatureFingerprintEntry {
                        relative_suffix,
                        vertex_count: geom.vertex_count,
                        index_count: geom.index_count,
                        local_centroid: geom.local_centroid.0,
                        topology_hash: geom.topology_hash,
                        shape_hash: geom.shape_hash,
                    });
                }
            }
        }

        if !geom_signatures.is_empty() {
            geom_signatures.sort();
            return Some(GeometryDeltaFingerprint::TargetGeometrySignatures(
                geom_signatures,
            ));
        }

        None
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct TechnicalGeometryDeltaEntry {
    relative_suffix: String,
    change_kind: TechnicalChangeKind,
    field_name: Option<String>,
    old_value_canonical: String,
    new_value_canonical: String,
    old_targets: Vec<String>,
    new_targets: Vec<String>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct GeometrySignatureFingerprintEntry {
    relative_suffix: String,
    vertex_count: u32,
    index_count: u32,
    local_centroid: [i64; 3],
    topology_hash: HashDigest,
    shape_hash: HashDigest,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum GeometryDeltaFingerprint {
    TechnicalDeltas(Vec<TechnicalGeometryDeltaEntry>),
    TargetGeometrySignatures(Vec<GeometrySignatureFingerprintEntry>),
}

fn relative_prim_suffix(
    record_prim_path: &str,
    new_root: Option<&str>,
    old_root: Option<&str>,
) -> String {
    for root in [new_root, old_root].into_iter().flatten() {
        if record_prim_path == root {
            return String::new();
        }
        if let Some(rest) = record_prim_path.strip_prefix(root)
            && (rest.starts_with('/') || rest.starts_with('{'))
        {
            return rest.to_owned();
        }
    }
    record_prim_path.to_owned()
}

fn canonicalize_opt_value(value: Option<&CanonicalValue>) -> String {
    match value {
        None => "none".to_owned(),
        Some(val) => canonicalize_value(val),
    }
}

fn canonicalize_value(value: &CanonicalValue) -> String {
    use std::fmt::Write;

    match value {
        CanonicalValue::Null => "null".to_owned(),
        CanonicalValue::Bool(b) => format!("bool:{b}"),
        CanonicalValue::Integer(i) => format!("int:{i}"),
        CanonicalValue::Real(r) => format!("real:{}", canonical_f64_bits(*r)),
        CanonicalValue::Text(s) => format!("text:{}:{s}", s.len()),
        CanonicalValue::TextArray(items) => {
            let mut out = format!("text_array:{}:", items.len());
            for item in items {
                let _ = write!(out, "{}:{item};", item.len());
            }
            out
        }
        CanonicalValue::NumberArray(items) => {
            let mut out = format!("num_array:{}:", items.len());
            for item in items {
                let _ = write!(out, "{},", canonical_f64_bits(*item));
            }
            out
        }
        CanonicalValue::Json(raw) => format!("json:{}:{raw}", raw.len()),
    }
}

fn canonical_f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0_f64.to_bits()
    } else if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    }
}
