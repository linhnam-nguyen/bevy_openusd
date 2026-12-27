//! Rollup of technical change records into engineering instances, engineering types,
//! shared materials, stage/layer metadata, generic technical buckets, and summary counters.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonDiagnostic, ComparisonSummary,
    DerivedSemanticIndex, EngineeringEntityChange, EngineeringEntityKey,
    EngineeringIdentityProvenance, EngineeringRole, FieldMetadataDelta, GenericTechnicalChange,
    GeometrySignature, SharedMaterialChange, StageLayerChange, TechnicalChangeKind,
    TechnicalChangeRecord, TechnicalScopeKind, TechnicalSpecKind, TechnicalSpecRecord,
    TemporalQualifier, TypeAttributionStatus, TypedAuthoredField,
};

use crate::classification::geometry_signature_eq;
use crate::config::TypedDiffConfig;
use crate::typed_engine::technical::{SideIndex, TechnicalDiffOutput};
use crate::typed_engine::values::canonical_field_eq;
use crate::typed_engine::{CollisionContext, is_same_or_descendant_prim};

/// Aggregated buckets, summary counts, and rename diagnostics produced from technical changes.
pub(crate) struct AggregatedComparison {
    pub(crate) summary: ComparisonSummary,
    pub(crate) engineering_instances: Vec<EngineeringEntityChange>,
    pub(crate) engineering_types: Vec<EngineeringEntityChange>,
    pub(crate) shared_materials: Vec<SharedMaterialChange>,
    pub(crate) stage_and_layer_changes: Vec<StageLayerChange>,
    pub(crate) generic_technical_changes: Vec<GenericTechnicalChange>,
    pub(crate) extra_diagnostics: Vec<ComparisonDiagnostic>,
}

/// Aggregates technical diff records into engineering and non-engineering buckets.
pub(crate) fn aggregate_comparison(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
    collisions: &CollisionContext,
    technical: &TechnicalDiffOutput<'_>,
) -> AggregatedComparison {
    let mut summary = ComparisonSummary {
        technical_change_count: technical.records.len(),
        representation_only_change_count: technical
            .records
            .iter()
            .filter(|rec| rec.change_kind == TechnicalChangeKind::RepresentationOrderOnly)
            .count(),
        unresolved_identity_count: collisions.colliding_keys.len(),
        migration_only_change_count: technical.migration_only_change_count,
        ..ComparisonSummary::default()
    };

    let mut records_by_entity: BTreeMap<EngineeringEntityKey, Vec<&TechnicalChangeRecord>> =
        BTreeMap::new();
    let mut material_groups: BTreeMap<(String, String), Vec<&TechnicalChangeRecord>> =
        BTreeMap::new();
    let mut stage_layer_groups: BTreeMap<String, Vec<&TechnicalChangeRecord>> = BTreeMap::new();
    let mut generic_groups: BTreeMap<(String, String), Vec<&TechnicalChangeRecord>> =
        BTreeMap::new();

    for record in &technical.records {
        match record.scope {
            TechnicalScopeKind::EngineeringInstance | TechnicalScopeKind::EngineeringType => {
                if let Some(key) = &record.attributed_engineering_key {
                    records_by_entity
                        .entry(key.clone())
                        .or_default()
                        .push(record);
                }
            }
            TechnicalScopeKind::SharedMaterial => {
                if !record.engineering_suppressed {
                    let material_root = technical
                        .shared_material_roots
                        .get(&record.id)
                        .cloned()
                        .unwrap_or_else(|| record.prim_path.clone());
                    material_groups
                        .entry((record.spec_key.logical_layer_id().to_owned(), material_root))
                        .or_default()
                        .push(record);
                }
            }
            TechnicalScopeKind::StageOrLayerMetadata => {
                if !record.engineering_suppressed {
                    stage_layer_groups
                        .entry(record.spec_key.logical_layer_id().to_owned())
                        .or_default()
                        .push(record);
                }
            }
            TechnicalScopeKind::GenericTechnical => {
                if !record.engineering_suppressed {
                    generic_groups
                        .entry((
                            record.spec_key.logical_layer_id().to_owned(),
                            record.prim_path.clone(),
                        ))
                        .or_default()
                        .push(record);
                }
            }
            TechnicalScopeKind::UnresolvedIdentity => {}
        }
    }

    let engineering_instances = aggregate_instances(
        baseline,
        target,
        config,
        collisions,
        &records_by_entity,
        &mut summary,
    );

    let engineering_types = aggregate_types(
        baseline,
        target,
        config,
        collisions,
        &records_by_entity,
        &mut summary,
    );

    let shared_materials = aggregate_shared_materials(
        baseline,
        target,
        &technical.base_side,
        &technical.target_side,
        collisions,
        material_groups,
        &mut summary,
    );

    let stage_and_layer_changes =
        aggregate_stage_and_layers(baseline, target, stage_layer_groups, &mut summary);

    let generic_technical_changes = aggregate_generic_technical(
        baseline,
        target,
        &technical.base_side,
        &technical.target_side,
        collisions,
        generic_groups,
        &mut summary,
    );

    let extra_diagnostics =
        detect_generic_path_renames(baseline, target, &generic_technical_changes);

    AggregatedComparison {
        summary,
        engineering_instances,
        engineering_types,
        shared_materials,
        stage_and_layer_changes,
        generic_technical_changes,
        extra_diagnostics,
    }
}

fn aggregate_instances(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
    collisions: &CollisionContext,
    records_by_entity: &BTreeMap<EngineeringEntityKey, Vec<&TechnicalChangeRecord>>,
    summary: &mut ComparisonSummary,
) -> Vec<EngineeringEntityChange> {
    let mut keys: BTreeSet<&EngineeringEntityKey> = BTreeSet::new();
    keys.extend(baseline.engineering_entities.keys());
    keys.extend(target.engineering_entities.keys());

    let mut result = Vec::new();
    for key in keys {
        if collisions.colliding_keys.contains(key) {
            continue;
        }
        let old_rec = baseline.engineering_entities.get(key);
        let new_rec = target.engineering_entities.get(key);
        let entity_records = records_by_entity.get(key).map_or(&[][..], Vec::as_slice);

        let change = match (old_rec, new_rec) {
            (None, Some(new_entity)) => {
                summary.instances.record(ChangePresence::Created);
                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Instance,
                    presence: ChangePresence::Created,
                    categories: ChangeCategorySet::empty(),
                    temporal_qualifiers: Vec::new(),
                    old_display_name: None,
                    new_display_name: new_entity.display_name.clone(),
                    old_prim_path: None,
                    new_prim_path: Some(instance_prim_path(&new_entity.provenance).to_owned()),
                    old_type_key: None,
                    new_type_key: new_entity.type_key.clone(),
                    technical_change_ids: entity_records.iter().map(|r| r.id).collect(),
                    metadata_changes: Vec::new(),
                }
            }
            (Some(old_entity), None) => {
                summary.instances.record(ChangePresence::Deleted);
                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Instance,
                    presence: ChangePresence::Deleted,
                    categories: ChangeCategorySet::empty(),
                    temporal_qualifiers: Vec::new(),
                    old_display_name: old_entity.display_name.clone(),
                    new_display_name: None,
                    old_prim_path: Some(instance_prim_path(&old_entity.provenance).to_owned()),
                    new_prim_path: None,
                    old_type_key: old_entity.type_key.clone(),
                    new_type_key: None,
                    technical_change_ids: entity_records.iter().map(|r| r.id).collect(),
                    metadata_changes: Vec::new(),
                }
            }
            (Some(old_entity), Some(new_entity)) => {
                let (mut categories, temporal_qualifiers, technical_change_ids, metadata_changes) =
                    collect_entity_technical_rollup(entity_records, config.collect_field_details);

                if old_entity.type_key != new_entity.type_key {
                    categories.insert(ChangeCategory::Type);
                }
                if old_entity.display_name != new_entity.display_name {
                    categories.insert(ChangeCategory::Properties);
                }
                if old_entity.provenance != new_entity.provenance {
                    categories.insert(ChangeCategory::Hierarchy);
                }

                let presence = if categories.is_empty() {
                    ChangePresence::Unchanged
                } else {
                    ChangePresence::Modified
                };
                summary.instances.record(presence);
                if presence == ChangePresence::Modified {
                    summary
                        .instance_categories
                        .record_categories(categories, !temporal_qualifiers.is_empty());
                }

                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Instance,
                    presence,
                    categories,
                    temporal_qualifiers,
                    old_display_name: old_entity.display_name.clone(),
                    new_display_name: new_entity.display_name.clone(),
                    old_prim_path: Some(instance_prim_path(&old_entity.provenance).to_owned()),
                    new_prim_path: Some(instance_prim_path(&new_entity.provenance).to_owned()),
                    old_type_key: old_entity.type_key.clone(),
                    new_type_key: new_entity.type_key.clone(),
                    technical_change_ids,
                    metadata_changes,
                }
            }
            (None, None) => continue,
        };
        result.push(change);
    }

    result
}

fn aggregate_types(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    config: &TypedDiffConfig,
    collisions: &CollisionContext,
    records_by_entity: &BTreeMap<EngineeringEntityKey, Vec<&TechnicalChangeRecord>>,
    summary: &mut ComparisonSummary,
) -> Vec<EngineeringEntityChange> {
    let mut keys: BTreeSet<&EngineeringEntityKey> = BTreeSet::new();
    keys.extend(baseline.engineering_types.keys());
    keys.extend(target.engineering_types.keys());

    let mut result = Vec::new();
    for key in keys {
        if collisions.colliding_keys.contains(key) {
            continue;
        }
        let old_rec = baseline.engineering_types.get(key);
        let new_rec = target.engineering_types.get(key);
        let entity_records = records_by_entity.get(key).map_or(&[][..], Vec::as_slice);

        let change = match (old_rec, new_rec) {
            (None, Some(new_type)) => {
                summary.types.record(ChangePresence::Created);
                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Type,
                    presence: ChangePresence::Created,
                    categories: ChangeCategorySet::empty(),
                    temporal_qualifiers: Vec::new(),
                    old_display_name: None,
                    new_display_name: new_type.type_name.clone(),
                    old_prim_path: None,
                    new_prim_path: type_prim_path(&new_type.attribution).map(str::to_owned),
                    old_type_key: None,
                    new_type_key: None,
                    technical_change_ids: entity_records.iter().map(|r| r.id).collect(),
                    metadata_changes: Vec::new(),
                }
            }
            (Some(old_type), None) => {
                summary.types.record(ChangePresence::Deleted);
                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Type,
                    presence: ChangePresence::Deleted,
                    categories: ChangeCategorySet::empty(),
                    temporal_qualifiers: Vec::new(),
                    old_display_name: old_type.type_name.clone(),
                    new_display_name: None,
                    old_prim_path: type_prim_path(&old_type.attribution).map(str::to_owned),
                    new_prim_path: None,
                    old_type_key: None,
                    new_type_key: None,
                    technical_change_ids: entity_records.iter().map(|r| r.id).collect(),
                    metadata_changes: Vec::new(),
                }
            }
            (Some(old_type), Some(new_type)) => {
                let (mut categories, temporal_qualifiers, technical_change_ids, metadata_changes) =
                    collect_entity_technical_rollup(entity_records, config.collect_field_details);

                if old_type.type_name != new_type.type_name {
                    categories.insert(ChangeCategory::Type);
                }
                if type_origin(&old_type.attribution) != type_origin(&new_type.attribution)
                    && type_origin(&old_type.attribution).is_some()
                    && type_origin(&new_type.attribution).is_some()
                {
                    categories.insert(ChangeCategory::Hierarchy);
                }

                let presence = if categories.is_empty() {
                    ChangePresence::Unchanged
                } else {
                    ChangePresence::Modified
                };
                summary.types.record(presence);
                if presence == ChangePresence::Modified {
                    summary
                        .type_categories
                        .record_categories(categories, !temporal_qualifiers.is_empty());
                }

                EngineeringEntityChange {
                    key: key.clone(),
                    role: EngineeringRole::Type,
                    presence,
                    categories,
                    temporal_qualifiers,
                    old_display_name: old_type.type_name.clone(),
                    new_display_name: new_type.type_name.clone(),
                    old_prim_path: type_prim_path(&old_type.attribution).map(str::to_owned),
                    new_prim_path: type_prim_path(&new_type.attribution).map(str::to_owned),
                    old_type_key: None,
                    new_type_key: None,
                    technical_change_ids,
                    metadata_changes,
                }
            }
            (None, None) => continue,
        };
        result.push(change);
    }

    result
}

fn collect_entity_technical_rollup(
    records: &[&TechnicalChangeRecord],
    collect_field_details: bool,
) -> (
    ChangeCategorySet,
    Vec<TemporalQualifier>,
    Vec<u32>,
    Vec<FieldMetadataDelta>,
) {
    let mut categories = ChangeCategorySet::empty();
    let mut qualifiers: BTreeSet<TemporalQualifier> = BTreeSet::new();
    let mut technical_change_ids = Vec::new();
    let mut metadata_changes = Vec::new();

    for record in records {
        if record.engineering_suppressed {
            continue;
        }
        technical_change_ids.push(record.id);
        categories.insert(record.category);
        if let Some(temporal) = &record.temporal {
            qualifiers.extend(temporal.qualifiers.iter().copied());
        }
        if collect_field_details
            && matches!(
                record.category,
                ChangeCategory::Properties | ChangeCategory::Type
            )
            && let Some(field_name) = &record.field_name
        {
            metadata_changes.push(FieldMetadataDelta {
                field_name: field_name.clone(),
                old_value: record.old_value.clone(),
                new_value: record.new_value.clone(),
                old_measurement: record.old_measurement.clone(),
                new_measurement: record.new_measurement.clone(),
            });
        }
    }

    (
        categories,
        qualifiers.into_iter().collect(),
        technical_change_ids,
        metadata_changes,
    )
}

fn aggregate_shared_materials(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    base_side: &SideIndex<'_>,
    target_side: &SideIndex<'_>,
    collisions: &CollisionContext,
    groups: BTreeMap<(String, String), Vec<&TechnicalChangeRecord>>,
    summary: &mut ComparisonSummary,
) -> Vec<SharedMaterialChange> {
    let mut result = Vec::with_capacity(groups.len());
    for ((layer_id, material_prim_path), records) in groups {
        let in_baseline = index_has_unowned_shared_material_subtree(
            baseline,
            base_side,
            collisions,
            &layer_id,
            &material_prim_path,
        );
        let in_target = index_has_unowned_shared_material_subtree(
            target,
            target_side,
            collisions,
            &layer_id,
            &material_prim_path,
        );
        let presence = presence_from_existence(in_baseline, in_target);
        let (categories, temporal_qualifiers, technical_change_ids) =
            collect_bucket_rollup(&records);
        summary.shared_materials.record(presence);
        result.push(SharedMaterialChange {
            layer_id,
            material_prim_path,
            presence,
            categories,
            temporal_qualifiers,
            technical_change_ids,
        });
    }
    result
}

fn aggregate_stage_and_layers(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    groups: BTreeMap<String, Vec<&TechnicalChangeRecord>>,
    summary: &mut ComparisonSummary,
) -> Vec<StageLayerChange> {
    let mut result = Vec::with_capacity(groups.len());
    for (layer_id, records) in groups {
        let presence = if layer_id == "<stage>" {
            ChangePresence::Modified
        } else {
            let in_baseline = index_has_layer(baseline, &layer_id);
            let in_target = index_has_layer(target, &layer_id);
            presence_from_existence(in_baseline, in_target)
        };
        let (categories, temporal_qualifiers, technical_change_ids) =
            collect_bucket_rollup(&records);
        summary.stage_and_layers.record(presence);
        result.push(StageLayerChange {
            layer_id,
            presence,
            categories,
            temporal_qualifiers,
            technical_change_ids,
        });
    }
    result
}

fn aggregate_generic_technical(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    base_side: &SideIndex<'_>,
    target_side: &SideIndex<'_>,
    collisions: &CollisionContext,
    groups: BTreeMap<(String, String), Vec<&TechnicalChangeRecord>>,
    summary: &mut ComparisonSummary,
) -> Vec<GenericTechnicalChange> {
    let mut result = Vec::with_capacity(groups.len());
    for ((layer_id, prim_path), records) in groups {
        let in_baseline =
            index_has_unowned_generic_prim(baseline, base_side, collisions, &layer_id, &prim_path);
        let in_target =
            index_has_unowned_generic_prim(target, target_side, collisions, &layer_id, &prim_path);
        let presence = presence_from_existence(in_baseline, in_target);
        let (categories, temporal_qualifiers, technical_change_ids) =
            collect_bucket_rollup(&records);
        summary.generic_technical.record(presence);
        result.push(GenericTechnicalChange {
            layer_id,
            prim_path,
            presence,
            categories,
            temporal_qualifiers,
            technical_change_ids,
        });
    }
    result
}

fn collect_bucket_rollup(
    records: &[&TechnicalChangeRecord],
) -> (ChangeCategorySet, Vec<TemporalQualifier>, Vec<u32>) {
    let mut categories = ChangeCategorySet::empty();
    let mut qualifiers: BTreeSet<TemporalQualifier> = BTreeSet::new();
    let mut ids = Vec::with_capacity(records.len());

    for record in records {
        ids.push(record.id);
        categories.insert(record.category);
        if let Some(temporal) = &record.temporal {
            qualifiers.extend(temporal.qualifiers.iter().copied());
        }
    }

    (categories, qualifiers.into_iter().collect(), ids)
}

fn detect_generic_path_renames(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    generic_changes: &[GenericTechnicalChange],
) -> Vec<ComparisonDiagnostic> {
    let removed: Vec<&GenericTechnicalChange> = generic_changes
        .iter()
        .filter(|entry| entry.presence == ChangePresence::Deleted)
        .collect();
    let added: Vec<&GenericTechnicalChange> = generic_changes
        .iter()
        .filter(|entry| entry.presence == ChangePresence::Created)
        .collect();

    if removed.is_empty() || added.is_empty() {
        return Vec::new();
    }

    let base_geometries = index_occurrence_geometries(baseline);
    let target_geometries = index_occurrence_geometries(target);

    let mut diagnostics = Vec::new();
    for rem in &removed {
        let old_prim = find_prim_record(baseline, &rem.layer_id, &rem.prim_path);
        let Some(old_prim) = old_prim else {
            continue;
        };
        let old_geom = base_geometries.get(&rem.prim_path).copied();
        let old_fields = collect_prim_field_snapshot(baseline, &rem.layer_id, &rem.prim_path);

        for add in &added {
            if add.layer_id != rem.layer_id || add.prim_path == rem.prim_path {
                continue;
            }
            let Some(new_prim) = find_prim_record(target, &add.layer_id, &add.prim_path) else {
                continue;
            };
            if old_prim.type_name != new_prim.type_name {
                continue;
            }

            let geom_matches = match (old_geom, target_geometries.get(&add.prim_path).copied()) {
                (Some(g_old), Some(g_new)) => geometry_signature_eq(g_old, g_new),
                _ => false,
            };
            let fields_match = if geom_matches {
                false
            } else {
                let new_fields = collect_prim_field_snapshot(target, &add.layer_id, &add.prim_path);
                !old_fields.is_empty() && field_snapshots_equal(&old_fields, &new_fields)
            };

            if geom_matches || fields_match {
                let basis = if geom_matches {
                    "matching physical geometry signature"
                } else {
                    "identical authored field values"
                };
                diagnostics.push(ComparisonDiagnostic::GenericPathRenameNotAutoMatched {
                    removed_prim_path: rem.prim_path.clone(),
                    added_prim_path: add.prim_path.clone(),
                    detail: format!(
                        "generic prims without stable engineering identity in layer '{}' share type '{:?}' and {basis}; kept as separate deleted and created entries",
                        rem.layer_id, old_prim.type_name
                    ),
                });
            }
        }
    }

    diagnostics
}

fn index_occurrence_geometries(
    index: &DerivedSemanticIndex,
) -> BTreeMap<String, &GeometrySignature> {
    let mut map = BTreeMap::new();
    for record in index.physical_occurrences.values() {
        if let Some(geometry) = &record.geometry {
            map.entry(record.prim_path.clone()).or_insert(geometry);
        }
    }
    map
}

fn find_prim_record<'a>(
    index: &'a DerivedSemanticIndex,
    layer_id: &str,
    prim_path: &str,
) -> Option<&'a TechnicalSpecRecord> {
    index.technical_specs.values().find(|spec| {
        spec.key.logical_layer_id() == layer_id
            && spec.prim_path == prim_path
            && spec.key.spec_kind() == TechnicalSpecKind::Prim
    })
}

fn collect_prim_field_snapshot<'a>(
    index: &'a DerivedSemanticIndex,
    layer_id: &str,
    prim_path: &str,
) -> BTreeMap<(TechnicalSpecKind, String, String), &'a TypedAuthoredField> {
    let mut snapshot = BTreeMap::new();
    for (spec_key, spec) in &index.technical_specs {
        if spec_key.logical_layer_id() != layer_id || spec.prim_path != prim_path {
            continue;
        }
        let prop_suffix = spec_key
            .spec_path()
            .strip_prefix(prim_path)
            .unwrap_or("")
            .to_owned();
        for (field_key, field) in &spec.fields {
            snapshot.insert(
                (spec_key.spec_kind(), prop_suffix.clone(), field_key.clone()),
                field,
            );
        }
    }
    snapshot
}

fn field_snapshots_equal(
    left: &BTreeMap<(TechnicalSpecKind, String, String), &TypedAuthoredField>,
    right: &BTreeMap<(TechnicalSpecKind, String, String), &TypedAuthoredField>,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|((k1, f1), (k2, f2))| k1 == k2 && canonical_field_eq(f1, f2))
}

fn index_has_unowned_shared_material_subtree(
    index: &DerivedSemanticIndex,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
    layer_id: &str,
    material_prim_path: &str,
) -> bool {
    index.technical_specs.values().any(|spec| {
        spec.key.logical_layer_id() == layer_id
            && is_same_or_descendant_prim(&spec.prim_path, material_prim_path)
            && !collisions.is_spec_colliding(layer_id, &spec.prim_path)
            && !side.is_owned_spec(&spec.key)
            && side
                .resolve_shared_material_root(layer_id, &spec.prim_path)
                .as_deref()
                == Some(material_prim_path)
    })
}

fn index_has_layer(index: &DerivedSemanticIndex, layer_id: &str) -> bool {
    index
        .technical_specs
        .keys()
        .any(|key| key.logical_layer_id() == layer_id)
}

fn index_has_unowned_generic_prim(
    index: &DerivedSemanticIndex,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
    layer_id: &str,
    prim_path: &str,
) -> bool {
    index.technical_specs.values().any(|spec| {
        spec.key.logical_layer_id() == layer_id
            && spec.prim_path == prim_path
            && !collisions.is_spec_colliding(layer_id, prim_path)
            && !side.is_owned_spec(&spec.key)
            && side
                .resolve_shared_material_root(layer_id, prim_path)
                .is_none()
    })
}

fn presence_from_existence(in_baseline: bool, in_target: bool) -> ChangePresence {
    match (in_baseline, in_target) {
        (false, true) => ChangePresence::Created,
        (true, false) => ChangePresence::Deleted,
        _ => ChangePresence::Modified,
    }
}

fn instance_prim_path(provenance: &EngineeringIdentityProvenance) -> &str {
    match provenance {
        EngineeringIdentityProvenance::AuthoredNemetonCustomData { prim_path, .. } => {
            prim_path.as_str()
        }
    }
}

fn type_prim_path(attribution: &TypeAttributionStatus) -> Option<&str> {
    match attribution {
        TypeAttributionStatus::VerifiedAuthoredTypePrim { prim_path, .. } => {
            Some(prim_path.as_str())
        }
        TypeAttributionStatus::VerifiedInstanceMetadata { .. }
        | TypeAttributionStatus::Unknown { .. } => None,
    }
}

fn type_origin(attribution: &TypeAttributionStatus) -> Option<(&str, &str)> {
    match attribution {
        TypeAttributionStatus::VerifiedAuthoredTypePrim {
            layer_id,
            prim_path,
        } => Some((layer_id.as_str(), prim_path.as_str())),
        TypeAttributionStatus::VerifiedInstanceMetadata { .. }
        | TypeAttributionStatus::Unknown { .. } => None,
    }
}
