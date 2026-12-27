//! Spec-level pairing, verified-ID rename/reparent reconciliation, scope resolution,
//! and stage unit context diffing.

use std::collections::{BTreeMap, BTreeSet};

use usd_model::{
    CanonicalValue, ChangeCategory, ComparisonDiagnostic, DerivedSemanticIndex,
    EngineeringEntityKey, EngineeringIdentityProvenance, EngineeringRole,
    GeometryEquivalenceRecord, StageUnitContext, TechnicalChangeKind, TechnicalChangeRecord,
    TechnicalScopeKind, TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord,
    TemporalChangeDetail, TemporalQualifier, TypeAttributionStatus,
};

use crate::config::TypedDiffConfig;
use crate::schema_classifier::is_shared_material_prim;
use crate::typed_engine::CollisionContext;
use crate::typed_engine::geometry_pass::{
    PairedPrim, PairedPrimKey, evaluate_progressive_geometry_equivalence, record_paired_prim,
};
use crate::typed_engine::spec_diff::{diff_spec_pair, emit_spec_added, emit_spec_removed};
use crate::typed_engine::values::{canonical_f64_eq, extract_api_schemas, opt_canonical_f64_eq};

/// Output of the technical spec diff pass consumed by engineering and bucket aggregation.
pub(crate) struct TechnicalDiffOutput<'a> {
    pub(crate) records: Vec<TechnicalChangeRecord>,
    pub(crate) diagnostics: Vec<ComparisonDiagnostic>,
    pub(crate) geometry_evaluations: Vec<GeometryEquivalenceRecord>,
    pub(crate) shared_material_roots: BTreeMap<u32, String>,
    pub(crate) migration_only_change_count: usize,
    pub(crate) base_side: SideIndex<'a>,
    pub(crate) target_side: SideIndex<'a>,
}

#[derive(Clone, Debug)]
pub(crate) struct PrimSchemaInfo {
    pub(crate) type_name: Option<String>,
    pub(crate) api_schemas: Vec<String>,
}

pub(crate) struct SideIndex<'a> {
    spec_owner: BTreeMap<&'a TechnicalSpecKey, EngineeringEntityKey>,
    prim_schemas: BTreeMap<(String, String), PrimSchemaInfo>,
    verified_type_attr_by_instance: BTreeMap<EngineeringEntityKey, String>,
}

impl<'a> SideIndex<'a> {
    fn build(index: &'a DerivedSemanticIndex, collisions: &CollisionContext) -> Self {
        let mut spec_owner = BTreeMap::new();
        let mut verified_type_attr_by_instance = BTreeMap::new();

        for (key, record) in &index.engineering_entities {
            if collisions.colliding_keys.contains(key) {
                continue;
            }
            for spec_key in &record.owned_technical_specs {
                spec_owner.insert(spec_key, key.clone());
            }
            if let TypeAttributionStatus::VerifiedInstanceMetadata { attribute } =
                &record.type_attribution
            {
                verified_type_attr_by_instance.insert(key.clone(), attribute.clone());
            }
        }

        for (key, record) in &index.engineering_types {
            if collisions.colliding_keys.contains(key) {
                continue;
            }
            for spec_key in &record.owned_technical_specs {
                spec_owner.insert(spec_key, key.clone());
            }
        }

        let mut prim_schemas = BTreeMap::new();
        for (spec_key, record) in &index.technical_specs {
            if matches!(
                spec_key.spec_kind(),
                TechnicalSpecKind::Prim | TechnicalSpecKind::Variant
            ) {
                let info = PrimSchemaInfo {
                    type_name: record.type_name.clone(),
                    api_schemas: extract_api_schemas(record),
                };
                prim_schemas
                    .entry((
                        spec_key.logical_layer_id().to_owned(),
                        record.prim_path.clone(),
                    ))
                    .or_insert(info);
            }
        }

        Self {
            spec_owner,
            prim_schemas,
            verified_type_attr_by_instance,
        }
    }

    pub(crate) fn is_owned_spec(&self, spec_key: &TechnicalSpecKey) -> bool {
        self.spec_owner.contains_key(spec_key)
    }

    pub(crate) fn prim_schema(&self, layer_id: &str, prim_path: &str) -> Option<&PrimSchemaInfo> {
        self.prim_schemas
            .get(&(layer_id.to_owned(), prim_path.to_owned()))
    }

    pub(crate) fn resolve_shared_material_root(
        &self,
        layer_id: &str,
        prim_path: &str,
    ) -> Option<String> {
        let mut cursor = prim_path;
        let mut material_ancestor: Option<String> = None;

        loop {
            if let Some(info) = self.prim_schema(layer_id, cursor)
                && info.type_name.as_deref() == Some("Material")
            {
                material_ancestor = Some(cursor.to_owned());
            }
            match parent_prim_path(cursor) {
                Some(parent) => cursor = parent,
                None => break,
            }
        }

        if material_ancestor.is_some() {
            return material_ancestor;
        }

        if let Some(info) = self.prim_schema(layer_id, prim_path)
            && is_shared_material_prim(info.type_name.as_deref())
        {
            return Some(prim_path.to_owned());
        }

        None
    }
}

/// Shared read-only comparison context passed across technical diffing passes.
pub(crate) struct TechnicalDiffContext<'a> {
    pub(crate) baseline: &'a DerivedSemanticIndex,
    pub(crate) target: &'a DerivedSemanticIndex,
    pub(crate) base_side: SideIndex<'a>,
    pub(crate) target_side: SideIndex<'a>,
    pub(crate) collisions: &'a CollisionContext,
    pub(crate) migrated_prims: &'a BTreeSet<(String, String)>,
    pub(crate) config: &'a TypedDiffConfig,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedScope {
    pub(crate) scope: TechnicalScopeKind,
    pub(crate) attributed_key: Option<EngineeringEntityKey>,
    pub(crate) is_type_record_owner: bool,
    pub(crate) verified_type_attribute: Option<String>,
    pub(crate) engineering_suppressed: bool,
    pub(crate) shared_material_root: Option<String>,
}

pub(crate) struct TechnicalEmitter<'a> {
    config: &'a TypedDiffConfig,
    pub(super) records: Vec<TechnicalChangeRecord>,
    pub(super) diagnostics: Vec<ComparisonDiagnostic>,
    shared_material_roots: BTreeMap<u32, String>,
    captured_pseudo_root_fields: BTreeSet<String>,
    migration_only_change_count: usize,
    next_id: u32,
}

impl<'a> TechnicalEmitter<'a> {
    fn new(config: &'a TypedDiffConfig) -> Self {
        Self {
            config,
            records: Vec::new(),
            diagnostics: Vec::new(),
            shared_material_roots: BTreeMap::new(),
            captured_pseudo_root_fields: BTreeSet::new(),
            migration_only_change_count: 0,
            next_id: 1,
        }
    }

    pub(crate) fn record_migration_only_change(&mut self) {
        self.migration_only_change_count += 1;
    }

    pub(crate) fn push(
        &mut self,
        mut record: TechnicalChangeRecord,
        is_unclassified: bool,
        shared_material_root: Option<String>,
    ) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        record.id = id;

        if !self.config.collect_field_details {
            record.old_value = None;
            record.new_value = None;
            record.old_ordered_targets.clear();
            record.new_ordered_targets.clear();
            record.old_measurement = None;
            record.new_measurement = None;
        }

        if record.spec_key.spec_kind() == TechnicalSpecKind::PseudoRoot
            && let Some(field_name) = &record.field_name
        {
            self.captured_pseudo_root_fields.insert(field_name.clone());
        }

        if is_unclassified {
            let field_name = record
                .field_name
                .clone()
                .unwrap_or_else(|| record.spec_key.spec_path().to_owned());
            self.diagnostics
                .push(ComparisonDiagnostic::UnclassifiedField {
                    spec_key: record.spec_key.clone(),
                    field_name,
                    reason: record.classification_reason.clone(),
                });
        }

        if record.scope == TechnicalScopeKind::SharedMaterial
            && let Some(root) = shared_material_root
        {
            self.shared_material_roots.insert(id, root);
        }

        self.records.push(record);
        id
    }
}

struct MovedSubtreeOrigin<'a> {
    old_layer: &'a str,
    old_origin: &'a str,
    new_layer: &'a str,
    new_origin: &'a str,
    old_owned_specs: &'a [TechnicalSpecKey],
    new_owned_specs: &'a [TechnicalSpecKey],
}

/// Runs the complete technical spec and stage-unit comparison pass.
pub(crate) fn run_technical_diff<'a>(
    baseline: &'a DerivedSemanticIndex,
    target: &'a DerivedSemanticIndex,
    config: &'a TypedDiffConfig,
    collisions: &'a CollisionContext,
    migrated_prims: &'a BTreeSet<(String, String)>,
) -> TechnicalDiffOutput<'a> {
    let ctx = TechnicalDiffContext {
        baseline,
        target,
        base_side: SideIndex::build(baseline, collisions),
        target_side: SideIndex::build(target, collisions),
        collisions,
        migrated_prims,
        config,
    };

    let mut emitter = TechnicalEmitter::new(config);
    let mut handled_baseline: BTreeSet<TechnicalSpecKey> = BTreeSet::new();
    let mut handled_target: BTreeSet<TechnicalSpecKey> = BTreeSet::new();
    let mut paired_prims: BTreeMap<PairedPrimKey, PairedPrim> = BTreeMap::new();

    pair_moved_verified_entities(
        &ctx,
        &mut handled_baseline,
        &mut handled_target,
        &mut paired_prims,
        &mut emitter,
    );

    let mut all_spec_keys: BTreeSet<&TechnicalSpecKey> = BTreeSet::new();
    for key in baseline.technical_specs.keys() {
        if !handled_baseline.contains(key) {
            all_spec_keys.insert(key);
        }
    }
    for key in target.technical_specs.keys() {
        if !handled_target.contains(key) {
            all_spec_keys.insert(key);
        }
    }

    for spec_key in all_spec_keys {
        let old_spec = baseline
            .technical_specs
            .get(spec_key)
            .filter(|_| !handled_baseline.contains(spec_key));
        let new_spec = target
            .technical_specs
            .get(spec_key)
            .filter(|_| !handled_target.contains(spec_key));

        match (old_spec, new_spec) {
            (Some(old_record), None) => {
                let scope = resolve_single_side_scope(old_record, &ctx.base_side, ctx.collisions);
                emit_spec_removed(
                    old_record,
                    &scope,
                    &ctx.base_side,
                    ctx.collisions,
                    &mut emitter,
                );
            }
            (None, Some(new_record)) => {
                let scope = resolve_single_side_scope(new_record, &ctx.target_side, ctx.collisions);
                emit_spec_added(
                    new_record,
                    &scope,
                    &ctx.target_side,
                    ctx.collisions,
                    &mut emitter,
                );
            }
            (Some(old_record), Some(new_record)) => {
                let old_colliding = ctx
                    .collisions
                    .is_spec_colliding(old_record.key.logical_layer_id(), &old_record.prim_path);
                let new_colliding = ctx
                    .collisions
                    .is_spec_colliding(new_record.key.logical_layer_id(), &new_record.prim_path);
                let old_owner = (!old_colliding)
                    .then(|| ctx.base_side.spec_owner.get(&old_record.key))
                    .flatten();
                let new_owner = (!new_colliding)
                    .then(|| ctx.target_side.spec_owner.get(&new_record.key))
                    .flatten();

                let old_scope =
                    resolve_single_side_scope(old_record, &ctx.base_side, ctx.collisions);
                let mut new_scope =
                    resolve_single_side_scope(new_record, &ctx.target_side, ctx.collisions);

                if old_owner != new_owner || old_scope.scope != new_scope.scope {
                    emit_spec_removed(
                        old_record,
                        &old_scope,
                        &ctx.base_side,
                        ctx.collisions,
                        &mut emitter,
                    );
                    emit_spec_added(
                        new_record,
                        &new_scope,
                        &ctx.target_side,
                        ctx.collisions,
                        &mut emitter,
                    );
                } else {
                    if new_scope.verified_type_attribute.is_none() {
                        new_scope.verified_type_attribute = old_scope.verified_type_attribute;
                    }
                    if new_scope.shared_material_root.is_none() {
                        new_scope.shared_material_root = old_scope.shared_material_root;
                    }
                    record_paired_prim(&mut paired_prims, old_record, new_record, &new_scope);
                    diff_spec_pair(&ctx, old_record, new_record, &new_scope, &mut emitter);
                }
            }
            (None, None) => {}
        }
    }

    diff_stage_unit_context(baseline, target, &mut emitter);
    let geometry_evaluations =
        evaluate_progressive_geometry_equivalence(&ctx, &paired_prims, &mut emitter);

    TechnicalDiffOutput {
        records: emitter.records,
        diagnostics: emitter.diagnostics,
        geometry_evaluations,
        shared_material_roots: emitter.shared_material_roots,
        migration_only_change_count: emitter.migration_only_change_count,
        base_side: ctx.base_side,
        target_side: ctx.target_side,
    }
}

fn pair_moved_verified_entities(
    ctx: &TechnicalDiffContext<'_>,
    handled_baseline: &mut BTreeSet<TechnicalSpecKey>,
    handled_target: &mut BTreeSet<TechnicalSpecKey>,
    paired_prims: &mut BTreeMap<PairedPrimKey, PairedPrim>,
    emitter: &mut TechnicalEmitter<'_>,
) {
    for (key, old_entity) in &ctx.baseline.engineering_entities {
        if ctx.collisions.colliding_keys.contains(key) {
            continue;
        }
        let Some(new_entity) = ctx.target.engineering_entities.get(key) else {
            continue;
        };
        let (old_layer, old_origin) = instance_origin(&old_entity.provenance);
        let (new_layer, new_origin) = instance_origin(&new_entity.provenance);
        if old_layer == new_layer && old_origin == new_origin {
            continue;
        }

        let scope = ResolvedScope {
            scope: TechnicalScopeKind::EngineeringInstance,
            attributed_key: Some(key.clone()),
            is_type_record_owner: false,
            verified_type_attribute: ctx
                .target_side
                .verified_type_attr_by_instance
                .get(key)
                .or_else(|| ctx.base_side.verified_type_attr_by_instance.get(key))
                .cloned(),
            engineering_suppressed: false,
            shared_material_root: None,
        };
        let moved = MovedSubtreeOrigin {
            old_layer,
            old_origin,
            new_layer,
            new_origin,
            old_owned_specs: &old_entity.owned_technical_specs,
            new_owned_specs: &new_entity.owned_technical_specs,
        };
        pair_moved_entity_subtrees(
            ctx,
            &moved,
            &scope,
            handled_baseline,
            handled_target,
            paired_prims,
            emitter,
        );
    }

    for (key, old_type) in &ctx.baseline.engineering_types {
        if ctx.collisions.colliding_keys.contains(key) {
            continue;
        }
        let Some(new_type) = ctx.target.engineering_types.get(key) else {
            continue;
        };
        let (
            TypeAttributionStatus::VerifiedAuthoredTypePrim {
                layer_id: old_layer,
                prim_path: old_origin,
            },
            TypeAttributionStatus::VerifiedAuthoredTypePrim {
                layer_id: new_layer,
                prim_path: new_origin,
            },
        ) = (&old_type.attribution, &new_type.attribution)
        else {
            continue;
        };
        if old_layer == new_layer && old_origin == new_origin {
            continue;
        }

        let scope = ResolvedScope {
            scope: TechnicalScopeKind::EngineeringType,
            attributed_key: Some(key.clone()),
            is_type_record_owner: true,
            verified_type_attribute: None,
            engineering_suppressed: false,
            shared_material_root: None,
        };
        let moved = MovedSubtreeOrigin {
            old_layer,
            old_origin,
            new_layer,
            new_origin,
            old_owned_specs: &old_type.owned_technical_specs,
            new_owned_specs: &new_type.owned_technical_specs,
        };
        pair_moved_entity_subtrees(
            ctx,
            &moved,
            &scope,
            handled_baseline,
            handled_target,
            paired_prims,
            emitter,
        );
    }
}

fn pair_moved_entity_subtrees(
    ctx: &TechnicalDiffContext<'_>,
    moved: &MovedSubtreeOrigin<'_>,
    scope: &ResolvedScope,
    handled_baseline: &mut BTreeSet<TechnicalSpecKey>,
    handled_target: &mut BTreeSet<TechnicalSpecKey>,
    paired_prims: &mut BTreeMap<PairedPrimKey, PairedPrim>,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let root_spec_key =
        TechnicalSpecKey::try_new(moved.new_layer, moved.new_origin, TechnicalSpecKind::Prim)
            .ok()
            .filter(|key| ctx.target.technical_specs.contains_key(key))
            .or_else(|| {
                TechnicalSpecKey::try_new(
                    moved.old_layer,
                    moved.old_origin,
                    TechnicalSpecKind::Prim,
                )
                .ok()
                .filter(|key| ctx.baseline.technical_specs.contains_key(key))
            })
            .or_else(|| moved.new_owned_specs.first().cloned())
            .or_else(|| moved.old_owned_specs.first().cloned());

    if let Some(spec_key) = root_spec_key {
        let reason = if moved.old_layer != moved.new_layer {
            format!(
                "verified engineering entity moved from layer '{}' path '{}' to layer '{}' path '{}'",
                moved.old_layer, moved.old_origin, moved.new_layer, moved.new_origin
            )
        } else {
            format!(
                "verified engineering entity renamed or reparented from '{}' to '{}'",
                moved.old_origin, moved.new_origin
            )
        };
        emitter.push(
            TechnicalChangeRecord {
                id: 0,
                scope: scope.scope,
                spec_key,
                prim_path: moved.new_origin.to_owned(),
                field_name: None,
                change_kind: TechnicalChangeKind::SpecMetadataChanged,
                category: ChangeCategory::Hierarchy,
                temporal: None,
                usd_type_name_before: None,
                usd_type_name_after: None,
                old_value: Some(CanonicalValue::Text(moved.old_origin.to_owned())),
                new_value: Some(CanonicalValue::Text(moved.new_origin.to_owned())),
                old_ordered_targets: Vec::new(),
                new_ordered_targets: Vec::new(),
                old_measurement: None,
                new_measurement: None,
                attributed_engineering_key: scope.attributed_key.clone(),
                engineering_suppressed: false,
                classification_reason: reason,
            },
            false,
            None,
        );
    }

    let mut old_by_rel: BTreeMap<(String, TechnicalSpecKind), &TechnicalSpecKey> = BTreeMap::new();
    for spec_key in moved.old_owned_specs {
        if spec_key.logical_layer_id() == moved.old_layer
            && let Some(suffix) = relative_spec_suffix(spec_key.spec_path(), moved.old_origin)
        {
            old_by_rel.insert((suffix, spec_key.spec_kind()), spec_key);
        }
    }

    let mut new_by_rel: BTreeMap<(String, TechnicalSpecKind), &TechnicalSpecKey> = BTreeMap::new();
    for spec_key in moved.new_owned_specs {
        if spec_key.logical_layer_id() == moved.new_layer
            && let Some(suffix) = relative_spec_suffix(spec_key.spec_path(), moved.new_origin)
        {
            new_by_rel.insert((suffix, spec_key.spec_kind()), spec_key);
        }
    }

    let mut all_rel_keys: BTreeSet<(String, TechnicalSpecKind)> = BTreeSet::new();
    all_rel_keys.extend(old_by_rel.keys().cloned());
    all_rel_keys.extend(new_by_rel.keys().cloned());

    for rel_key in all_rel_keys {
        match (
            old_by_rel.get(&rel_key).copied(),
            new_by_rel.get(&rel_key).copied(),
        ) {
            (Some(old_sk), Some(new_sk)) => {
                handled_baseline.insert(old_sk.clone());
                handled_target.insert(new_sk.clone());
                if let (Some(old_spec), Some(new_spec)) = (
                    ctx.baseline.technical_specs.get(old_sk),
                    ctx.target.technical_specs.get(new_sk),
                ) {
                    record_paired_prim(paired_prims, old_spec, new_spec, scope);
                    diff_spec_pair(ctx, old_spec, new_spec, scope, emitter);
                }
            }
            (Some(old_sk), None) => {
                handled_baseline.insert(old_sk.clone());
                if let Some(old_spec) = ctx.baseline.technical_specs.get(old_sk) {
                    emit_spec_removed(old_spec, scope, &ctx.base_side, ctx.collisions, emitter);
                }
            }
            (None, Some(new_sk)) => {
                handled_target.insert(new_sk.clone());
                if let Some(new_spec) = ctx.target.technical_specs.get(new_sk) {
                    emit_spec_added(new_spec, scope, &ctx.target_side, ctx.collisions, emitter);
                }
            }
            (None, None) => {}
        }
    }
}

fn resolve_single_side_scope(
    spec: &TechnicalSpecRecord,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
) -> ResolvedScope {
    let layer_id = spec.key.logical_layer_id();

    if collisions.is_spec_colliding(layer_id, &spec.prim_path) {
        return ResolvedScope {
            scope: TechnicalScopeKind::UnresolvedIdentity,
            attributed_key: None,
            is_type_record_owner: false,
            verified_type_attribute: None,
            engineering_suppressed: true,
            shared_material_root: None,
        };
    }

    if let Some(owner_key) = side.spec_owner.get(&spec.key).cloned() {
        let is_type = owner_key.role() == EngineeringRole::Type;
        let verified_type_attribute = if is_type {
            None
        } else {
            side.verified_type_attr_by_instance.get(&owner_key).cloned()
        };
        return ResolvedScope {
            scope: if is_type {
                TechnicalScopeKind::EngineeringType
            } else {
                TechnicalScopeKind::EngineeringInstance
            },
            attributed_key: Some(owner_key),
            is_type_record_owner: is_type,
            verified_type_attribute,
            engineering_suppressed: false,
            shared_material_root: None,
        };
    }

    if spec.key.spec_kind() == TechnicalSpecKind::PseudoRoot {
        return ResolvedScope {
            scope: TechnicalScopeKind::StageOrLayerMetadata,
            attributed_key: None,
            is_type_record_owner: false,
            verified_type_attribute: None,
            engineering_suppressed: false,
            shared_material_root: None,
        };
    }

    if let Some(root) = side.resolve_shared_material_root(layer_id, &spec.prim_path) {
        return ResolvedScope {
            scope: TechnicalScopeKind::SharedMaterial,
            attributed_key: None,
            is_type_record_owner: false,
            verified_type_attribute: None,
            engineering_suppressed: false,
            shared_material_root: Some(root),
        };
    }

    ResolvedScope {
        scope: TechnicalScopeKind::GenericTechnical,
        attributed_key: None,
        is_type_record_owner: false,
        verified_type_attribute: None,
        engineering_suppressed: false,
        shared_material_root: None,
    }
}

fn diff_stage_unit_context(
    baseline: &DerivedSemanticIndex,
    target: &DerivedSemanticIndex,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let old_units: &StageUnitContext = &baseline.stage_units;
    let new_units: &StageUnitContext = &target.stage_units;

    let pseudo_root_key = find_stage_pseudo_root_key(target)
        .or_else(|| find_stage_pseudo_root_key(baseline))
        .unwrap_or_else(|| {
            TechnicalSpecKey::try_new("<stage>", "/", TechnicalSpecKind::PseudoRoot)
                .expect("static stage pseudo-root key is always valid")
        });

    if !emitter
        .captured_pseudo_root_fields
        .contains("metersPerUnit")
        && !canonical_f64_eq(old_units.meters_per_unit, new_units.meters_per_unit)
    {
        emit_stage_unit_change(
            &pseudo_root_key,
            "metersPerUnit",
            Some(CanonicalValue::Real(old_units.meters_per_unit)),
            Some(CanonicalValue::Real(new_units.meters_per_unit)),
            false,
            emitter,
        );
    }

    if !emitter.captured_pseudo_root_fields.contains("upAxis")
        && old_units.up_axis != new_units.up_axis
    {
        emit_stage_unit_change(
            &pseudo_root_key,
            "upAxis",
            Some(CanonicalValue::Text(old_units.up_axis.clone())),
            Some(CanonicalValue::Text(new_units.up_axis.clone())),
            false,
            emitter,
        );
    }

    let timing_fields = [
        (
            "timeCodesPerSecond",
            old_units.time_codes_per_second,
            new_units.time_codes_per_second,
        ),
        (
            "framesPerSecond",
            old_units.frames_per_second,
            new_units.frames_per_second,
        ),
        (
            "startTimeCode",
            old_units.start_time_code,
            new_units.start_time_code,
        ),
        (
            "endTimeCode",
            old_units.end_time_code,
            new_units.end_time_code,
        ),
    ];

    for (field_name, old_opt, new_opt) in timing_fields {
        if !emitter.captured_pseudo_root_fields.contains(field_name)
            && !opt_canonical_f64_eq(old_opt, new_opt)
        {
            emit_stage_unit_change(
                &pseudo_root_key,
                field_name,
                old_opt.map(CanonicalValue::Real),
                new_opt.map(CanonicalValue::Real),
                true,
                emitter,
            );
        }
    }
}

fn emit_stage_unit_change(
    pseudo_root_key: &TechnicalSpecKey,
    field_name: &str,
    old_value: Option<CanonicalValue>,
    new_value: Option<CanonicalValue>,
    is_timing: bool,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let temporal = is_timing.then(|| TemporalChangeDetail {
        qualifiers: vec![TemporalQualifier::StageTimingModified],
        added_time_codes: Vec::new(),
        removed_time_codes: Vec::new(),
        modified_time_codes: Vec::new(),
        old_interpolation: None,
        new_interpolation: None,
    });
    emitter.push(
        TechnicalChangeRecord {
            id: 0,
            scope: TechnicalScopeKind::StageOrLayerMetadata,
            spec_key: pseudo_root_key.clone(),
            prim_path: "/".to_owned(),
            field_name: Some(field_name.to_owned()),
            change_kind: TechnicalChangeKind::StageUnitContextChanged,
            category: ChangeCategory::Properties,
            temporal,
            usd_type_name_before: None,
            usd_type_name_after: None,
            old_value,
            new_value,
            old_ordered_targets: Vec::new(),
            new_ordered_targets: Vec::new(),
            old_measurement: None,
            new_measurement: None,
            attributed_engineering_key: None,
            engineering_suppressed: false,
            classification_reason: format!(
                "stage unit or timing context field '{field_name}' changed"
            ),
        },
        false,
        None,
    );
}

fn find_stage_pseudo_root_key(index: &DerivedSemanticIndex) -> Option<TechnicalSpecKey> {
    index
        .technical_specs
        .keys()
        .find(|key| key.spec_kind() == TechnicalSpecKind::PseudoRoot)
        .cloned()
}

fn instance_origin(provenance: &EngineeringIdentityProvenance) -> (&str, &str) {
    match provenance {
        EngineeringIdentityProvenance::AuthoredNemetonCustomData {
            layer_id,
            prim_path,
        } => (layer_id.as_str(), prim_path.as_str()),
    }
}

fn relative_spec_suffix(spec_path: &str, origin_prim_path: &str) -> Option<String> {
    if spec_path == origin_prim_path {
        return Some(String::new());
    }
    let rest = spec_path.strip_prefix(origin_prim_path)?;
    if origin_prim_path.ends_with('}') && !rest.is_empty() {
        return Some(rest.to_owned());
    }
    let first = rest.as_bytes().first().copied()?;
    if matches!(first, b'/' | b'.' | b'{') {
        Some(rest.to_owned())
    } else {
        None
    }
}

fn parent_prim_path(prim_path: &str) -> Option<&str> {
    if prim_path == "/" || !prim_path.starts_with('/') {
        return None;
    }
    let idx = prim_path.rfind('/')?;
    if idx == 0 {
        None
    } else {
        Some(&prim_path[..idx])
    }
}
