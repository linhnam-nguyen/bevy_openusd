//! Progressive physical geometry equivalence pass over paired technical prims.

use std::collections::BTreeMap;

use usd_model::{
    ChangeCategory, ComparisonDiagnostic, DerivedSemanticIndex, EngineeringEntityKey,
    GeometryComparisonMode, GeometryEquivalenceOutcome, GeometryEquivalenceRecord,
    TechnicalChangeKind, TechnicalChangeRecord, TechnicalScopeKind, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord,
};

use crate::geometry_equivalence::{
    GeometryPrimPair, evaluate_prim_geometry_equivalence, is_suppressible_geometry_field,
};
use crate::schema_classifier::{is_geometry_field, is_usd_geom_shape_prim};
use crate::typed_engine::technical::{ResolvedScope, TechnicalDiffContext, TechnicalEmitter};
use crate::typed_engine::values::canonical_f64_eq;

pub(super) type PairedPrimKey = (String, String, String, String);

/// Tracks one paired baseline/target prim eligible for progressive geometry evaluation.
#[derive(Clone, Debug)]
pub(super) struct PairedPrim {
    baseline_layer_id: String,
    target_layer_id: String,
    baseline_prim_path: String,
    target_prim_path: String,
    scope: TechnicalScopeKind,
    attributed_key: Option<EngineeringEntityKey>,
    shared_material_root: Option<String>,
}

/// Records a paired non-colliding, non-pseudo-root prim across baseline and target.
pub(super) fn record_paired_prim(
    paired_prims: &mut BTreeMap<PairedPrimKey, PairedPrim>,
    old_spec: &TechnicalSpecRecord,
    new_spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
) {
    if scope.scope == TechnicalScopeKind::UnresolvedIdentity
        || old_spec.key.spec_kind() == TechnicalSpecKind::PseudoRoot
        || new_spec.key.spec_kind() == TechnicalSpecKind::PseudoRoot
    {
        return;
    }
    let key = (
        new_spec.key.logical_layer_id().to_owned(),
        new_spec.prim_path.clone(),
        old_spec.key.logical_layer_id().to_owned(),
        old_spec.prim_path.clone(),
    );
    paired_prims.entry(key).or_insert_with(|| PairedPrim {
        baseline_layer_id: old_spec.key.logical_layer_id().to_owned(),
        target_layer_id: new_spec.key.logical_layer_id().to_owned(),
        baseline_prim_path: old_spec.prim_path.clone(),
        target_prim_path: new_spec.prim_path.clone(),
        scope: scope.scope,
        attributed_key: scope.attributed_key.clone(),
        shared_material_root: scope.shared_material_root.clone(),
    });
}

/// Evaluates progressive geometry equivalence across all paired geometry-bearing prims
/// (including shared `EngineeringType`-owned geometry specs and stage-unit-affected shapes).
pub(super) fn evaluate_progressive_geometry_equivalence(
    ctx: &TechnicalDiffContext<'_>,
    paired_prims: &BTreeMap<PairedPrimKey, PairedPrim>,
    emitter: &mut TechnicalEmitter<'_>,
) -> Vec<GeometryEquivalenceRecord> {
    if ctx.config.geometry.mode != GeometryComparisonMode::ProgressiveEquivalence {
        return Vec::new();
    }

    let stage_units_changed = !canonical_f64_eq(
        ctx.baseline.stage_units.meters_per_unit,
        ctx.target.stage_units.meters_per_unit,
    ) || ctx.baseline.stage_units.up_axis
        != ctx.target.stage_units.up_axis;

    let mut evaluations = Vec::new();

    for pair in paired_prims.values() {
        let base_schema = ctx
            .base_side
            .prim_schema(&pair.baseline_layer_id, &pair.baseline_prim_path)
            .and_then(|info| info.type_name.as_deref());
        let target_schema = ctx
            .target_side
            .prim_schema(&pair.target_layer_id, &pair.target_prim_path)
            .and_then(|info| info.type_name.as_deref());

        let geom_record_indices: Vec<usize> = emitter
            .records
            .iter()
            .enumerate()
            .filter_map(|(idx, rec)| {
                (record_belongs_to_pair(rec, pair)
                    && is_geometry_equivalence_record(rec, base_schema, target_schema))
                .then_some(idx)
            })
            .collect();

        let has_geometry_records = !geom_record_indices.is_empty();
        let is_unit_affected_geometry_prim = stage_units_changed
            && (is_usd_geom_shape_prim(base_schema) || is_usd_geom_shape_prim(target_schema));

        if !has_geometry_records && !is_unit_affected_geometry_prim {
            continue;
        }

        let technical_change_ids: Vec<u32> = geom_record_indices
            .iter()
            .map(|&idx| emitter.records[idx].id)
            .collect();
        let geom_pair = GeometryPrimPair {
            baseline_layer_id: &pair.baseline_layer_id,
            target_layer_id: &pair.target_layer_id,
            baseline_prim_path: &pair.baseline_prim_path,
            target_prim_path: &pair.target_prim_path,
            attributed_engineering_key: pair.attributed_key.as_ref(),
            technical_change_ids,
        };
        let mut eval = evaluate_prim_geometry_equivalence(
            ctx.baseline,
            ctx.target,
            &geom_pair,
            ctx.config.geometry.tolerance_nanometers,
        );

        match &eval.outcome {
            GeometryEquivalenceOutcome::ExactEqual => {
                for &idx in &geom_record_indices {
                    let rec = &mut emitter.records[idx];
                    if is_suppressible_geometry_field(rec.field_name.as_deref()) {
                        rec.engineering_suppressed = true;
                    }
                }
            }
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method,
                max_observed_deviation_nanometers,
            } => {
                for &idx in &geom_record_indices {
                    let rec = &mut emitter.records[idx];
                    if is_suppressible_geometry_field(rec.field_name.as_deref()) {
                        rec.engineering_suppressed = true;
                        rec.classification_reason = format!(
                            "{} (proven physically equivalent via {}, max deviation {} nm)",
                            rec.classification_reason, method, max_observed_deviation_nanometers
                        );
                    }
                }
            }
            GeometryEquivalenceOutcome::Changed { reason, .. } => {
                if geom_record_indices.is_empty() {
                    let new_id = emit_stage_unit_geometry_change(
                        ctx.baseline,
                        ctx.target,
                        pair,
                        reason.clone(),
                        emitter,
                    );
                    eval.technical_change_ids.push(new_id);
                }
            }
            GeometryEquivalenceOutcome::Uncertain { reason } => {
                if geom_record_indices.is_empty() {
                    let new_id = emit_stage_unit_geometry_change(
                        ctx.baseline,
                        ctx.target,
                        pair,
                        format!("uncertain physical geometry equivalence: {reason}"),
                        emitter,
                    );
                    eval.technical_change_ids.push(new_id);
                }
                emitter
                    .diagnostics
                    .push(ComparisonDiagnostic::GeometryEquivalenceUncertain {
                        layer_id: eval.layer_id.clone(),
                        baseline_prim_path: eval.baseline_prim_path.clone(),
                        target_prim_path: eval.target_prim_path.clone(),
                        reason: reason.clone(),
                    });
            }
        }

        evaluations.push(eval);
    }

    evaluations
}

fn is_geometry_equivalence_record(
    rec: &TechnicalChangeRecord,
    base_schema: Option<&str>,
    target_schema: Option<&str>,
) -> bool {
    if rec.engineering_suppressed {
        return false;
    }
    if rec.category == ChangeCategory::Geometry {
        return true;
    }
    // EngineeringType-owned specs carry ChangeCategory::Type even when authoring
    // physical UsdGeom attributes; match them via canonical schema_classifier rules.
    if rec.scope == TechnicalScopeKind::EngineeringType && rec.category == ChangeCategory::Type {
        return match rec.field_name.as_deref() {
            Some(field) => {
                is_geometry_field(base_schema, field) || is_geometry_field(target_schema, field)
            }
            None => is_usd_geom_shape_prim(base_schema) || is_usd_geom_shape_prim(target_schema),
        };
    }
    false
}

fn record_belongs_to_pair(rec: &TechnicalChangeRecord, pair: &PairedPrim) -> bool {
    if rec.scope != pair.scope || rec.attributed_engineering_key != pair.attributed_key {
        return false;
    }
    let layer = rec.spec_key.logical_layer_id();
    if rec.change_kind == TechnicalChangeKind::SpecRemoved {
        layer == pair.baseline_layer_id && rec.prim_path == pair.baseline_prim_path
    } else {
        layer == pair.target_layer_id && rec.prim_path == pair.target_prim_path
    }
}

fn emit_stage_unit_geometry_change(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    pair: &PairedPrim,
    classification_reason: String,
    emitter: &mut TechnicalEmitter<'_>,
) -> u32 {
    let spec_key = resolve_prim_spec_key(baseline, target, pair);
    let category = if pair.scope == TechnicalScopeKind::EngineeringType {
        ChangeCategory::Type
    } else {
        ChangeCategory::Geometry
    };
    emitter.push(
        TechnicalChangeRecord {
            id: 0,
            scope: pair.scope,
            spec_key,
            prim_path: pair.target_prim_path.clone(),
            field_name: None,
            change_kind: TechnicalChangeKind::StageUnitContextChanged,
            category,
            temporal: None,
            usd_type_name_before: None,
            usd_type_name_after: None,
            old_value: None,
            new_value: None,
            old_ordered_targets: Vec::new(),
            new_ordered_targets: Vec::new(),
            old_measurement: None,
            new_measurement: None,
            attributed_engineering_key: pair.attributed_key.clone(),
            engineering_suppressed: false,
            classification_reason,
        },
        false,
        pair.shared_material_root.clone(),
    )
}

fn resolve_prim_spec_key(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    pair: &PairedPrim,
) -> TechnicalSpecKey {
    if let Ok(key) = TechnicalSpecKey::try_new(
        &pair.target_layer_id,
        &pair.target_prim_path,
        TechnicalSpecKind::Prim,
    ) && target.technical_specs.contains_key(&key)
    {
        return key;
    }
    if let Ok(key) = TechnicalSpecKey::try_new(
        &pair.baseline_layer_id,
        &pair.baseline_prim_path,
        TechnicalSpecKind::Prim,
    ) && baseline.technical_specs.contains_key(&key)
    {
        return key;
    }
    target
        .technical_specs
        .values()
        .find(|spec| {
            spec.key.logical_layer_id() == pair.target_layer_id
                && spec.prim_path == pair.target_prim_path
        })
        .or_else(|| {
            baseline.technical_specs.values().find(|spec| {
                spec.key.logical_layer_id() == pair.baseline_layer_id
                    && spec.prim_path == pair.baseline_prim_path
            })
        })
        .map(|spec| spec.key.clone())
        .unwrap_or_else(|| {
            TechnicalSpecKey::try_new(
                &pair.target_layer_id,
                &pair.target_prim_path,
                TechnicalSpecKind::Prim,
            )
            .expect("paired prim path must produce a valid TechnicalSpecKey")
        })
}
