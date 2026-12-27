//! Per-spec addition, removal, metadata, sibling-order, field, and temporal diffing.

use std::collections::BTreeSet;

use usd_model::{
    CanonicalValue, ChangeCategory, TechnicalChangeKind, TechnicalChangeRecord, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord, TemporalChangeDetail, TemporalQualifier,
    TypedAuthoredField,
};

use crate::config::TypedDiffConfig;
use crate::schema_classifier::{
    ClassificationContext, FieldClassification, classify_container_spec_presence, classify_field,
};
use crate::typed_engine::CollisionContext;
use crate::typed_engine::technical::{
    ResolvedScope, SideIndex, TechnicalDiffContext, TechnicalEmitter,
};
use crate::typed_engine::values::{
    custom_data_diff_is_nemeton_only, diff_time_samples, extract_text_value, opt_canonical_value_eq,
};

const ORDERED_LIST_FIELDS: [&str; 11] = [
    "primOrder",
    "propertyOrder",
    "displayGroupOrder",
    "xformOpOrder",
    "subLayers",
    "references",
    "payload",
    "inheritPaths",
    "specializes",
    "variantSetNames",
    "clipSets",
];

const STAGE_TIMING_FIELDS: [&str; 4] = [
    "timeCodesPerSecond",
    "framesPerSecond",
    "startTimeCode",
    "endTimeCode",
];

struct SpecFieldContext<'a> {
    old_spec: &'a TechnicalSpecRecord,
    new_spec: &'a TechnicalSpecRecord,
    scope: &'a ResolvedScope,
    prim_type: Option<&'a str>,
    api_schemas: &'a [String],
    owning_prop: Option<&'a str>,
    owning_attr_field: Option<&'a TypedAuthoredField>,
    collisions: &'a CollisionContext,
    profile_active: bool,
    migrated_prims: &'a BTreeSet<(String, String)>,
}

impl<'a> SpecFieldContext<'a> {
    fn is_migration_only_custom_data_change(
        &self,
        logical_name: &str,
        old_field: Option<&TypedAuthoredField>,
        new_field: Option<&TypedAuthoredField>,
    ) -> bool {
        if logical_name != "customData"
            || !self.profile_active
            || !matches!(
                self.new_spec.key.spec_kind(),
                TechnicalSpecKind::Prim | TechnicalSpecKind::Variant
            )
        {
            return false;
        }
        let old_lookup = (
            self.old_spec.key.logical_layer_id().to_owned(),
            self.old_spec.prim_path.clone(),
        );
        let new_lookup = (
            self.new_spec.key.logical_layer_id().to_owned(),
            self.new_spec.prim_path.clone(),
        );
        if !self.migrated_prims.contains(&old_lookup) && !self.migrated_prims.contains(&new_lookup)
        {
            return false;
        }
        if old_field.is_some_and(|f| !f.time_samples.is_empty() || !f.ordered_targets.is_empty())
            || new_field
                .is_some_and(|f| !f.time_samples.is_empty() || !f.ordered_targets.is_empty())
        {
            return false;
        }
        custom_data_diff_is_nemeton_only(
            old_field.and_then(|f| f.default_value.as_ref()),
            new_field.and_then(|f| f.default_value.as_ref()),
        )
    }

    fn classify(
        &self,
        logical_name: &str,
        is_temporal_meta: bool,
        current_field: &TypedAuthoredField,
        has_ordered_targets: bool,
        connection_targets_changed: bool,
        is_unsupported: bool,
    ) -> FieldClassification {
        if is_temporal_meta && let Some(prop_name) = self.owning_prop {
            let mut classification = classify_field(&ClassificationContext {
                spec_kind: TechnicalSpecKind::Attribute,
                prim_type_name: self.prim_type,
                prim_api_schemas: self.api_schemas,
                field_name: prop_name,
                usd_type_name: self
                    .owning_attr_field
                    .and_then(|f| f.usd_type_name.as_deref()),
                is_custom: self.owning_attr_field.is_some_and(|f| f.is_custom),
                has_ordered_targets: false,
                connection_targets_changed: false,
                is_unsupported_value: is_unsupported,
                is_type_record_owner: self.scope.is_type_record_owner,
                verified_type_attribute: self.scope.verified_type_attribute.as_deref(),
            });
            classification.reason = format!(
                "temporal attribute metadata '{logical_name}' classified under originating attribute '{prop_name}': {}",
                classification.reason
            );
            return classification;
        }

        classify_field(&ClassificationContext {
            spec_kind: self.new_spec.key.spec_kind(),
            prim_type_name: self.prim_type,
            prim_api_schemas: self.api_schemas,
            field_name: logical_name,
            usd_type_name: current_field.usd_type_name.as_deref(),
            is_custom: current_field.is_custom,
            has_ordered_targets,
            connection_targets_changed,
            is_unsupported_value: is_unsupported,
            is_type_record_owner: self.scope.is_type_record_owner,
            verified_type_attribute: self.scope.verified_type_attribute.as_deref(),
        })
    }
}

pub(crate) fn emit_spec_added(
    spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
    emitter: &mut TechnicalEmitter<'_>,
) {
    emit_one_sided_spec(spec, scope, side, collisions, true, emitter);
}

pub(crate) fn emit_spec_removed(
    spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
    emitter: &mut TechnicalEmitter<'_>,
) {
    emit_one_sided_spec(spec, scope, side, collisions, false, emitter);
}

pub(crate) fn diff_spec_pair(
    ctx: &TechnicalDiffContext<'_>,
    old_spec: &TechnicalSpecRecord,
    new_spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let target_prim_schema = ctx
        .target_side
        .prim_schema(new_spec.key.logical_layer_id(), &new_spec.prim_path);
    let base_prim_schema = ctx
        .base_side
        .prim_schema(old_spec.key.logical_layer_id(), &old_spec.prim_path);

    let prim_type = target_prim_schema
        .and_then(|info| info.type_name.as_deref())
        .or_else(|| base_prim_schema.and_then(|info| info.type_name.as_deref()))
        .or(new_spec.type_name.as_deref())
        .or(old_spec.type_name.as_deref());

    let mut merged_api_schemas: Vec<String> = Vec::new();
    if let Some(info) = base_prim_schema {
        merged_api_schemas.extend(info.api_schemas.iter().cloned());
    }
    if let Some(info) = target_prim_schema {
        for schema in &info.api_schemas {
            if !merged_api_schemas.contains(schema) {
                merged_api_schemas.push(schema.clone());
            }
        }
    }

    diff_spec_metadata_pair(
        old_spec,
        new_spec,
        scope,
        prim_type,
        &merged_api_schemas,
        emitter,
    );
    diff_authored_prim_children(old_spec, new_spec, scope, ctx.config, emitter);

    let mut field_keys: BTreeSet<&str> = BTreeSet::new();
    field_keys.extend(old_spec.fields.keys().map(String::as_str));
    field_keys.extend(new_spec.fields.keys().map(String::as_str));

    let owning_prop = owning_property_name(&new_spec.key);
    let owning_attr_field = owning_prop.as_deref().and_then(|prop| {
        new_spec
            .fields
            .get(prop)
            .or_else(|| old_spec.fields.get(prop))
    });

    let field_ctx = SpecFieldContext {
        old_spec,
        new_spec,
        scope,
        prim_type,
        api_schemas: &merged_api_schemas,
        owning_prop: owning_prop.as_deref(),
        owning_attr_field,
        collisions: ctx.collisions,
        profile_active: ctx.baseline.provenance.profile_hash.is_some(),
        migrated_prims: ctx.migrated_prims,
    };

    for field_key in field_keys {
        diff_field_entry(
            &field_ctx,
            old_spec.fields.get(field_key),
            new_spec.fields.get(field_key),
            field_key,
            emitter,
        );
    }
}

fn emit_one_sided_spec(
    spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    side: &SideIndex<'_>,
    collisions: &CollisionContext,
    is_added: bool,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let change_kind = if is_added {
        TechnicalChangeKind::SpecAdded
    } else {
        TechnicalChangeKind::SpecRemoved
    };
    let prim_schema = side.prim_schema(spec.key.logical_layer_id(), &spec.prim_path);
    let prim_type = prim_schema
        .and_then(|info| info.type_name.as_deref())
        .or(spec.type_name.as_deref());
    let api_schemas: &[String] = prim_schema.map_or(&[], |info| info.api_schemas.as_slice());

    match spec.key.spec_kind() {
        TechnicalSpecKind::Attribute | TechnicalSpecKind::Relationship => {
            let prop_name = owning_property_name(&spec.key);
            let field = prop_name
                .as_deref()
                .and_then(|name| spec.fields.get(name))
                .or_else(|| spec.fields.values().next());
            let field_name = field
                .map(|f| f.name.as_str())
                .or(prop_name.as_deref())
                .unwrap_or(spec.key.spec_path());
            let has_targets = field.is_some_and(|f| !f.ordered_targets.is_empty());

            let classification = classify_field(&ClassificationContext {
                spec_kind: spec.key.spec_kind(),
                prim_type_name: prim_type,
                prim_api_schemas: api_schemas,
                field_name,
                usd_type_name: field.and_then(|f| f.usd_type_name.as_deref()),
                is_custom: field.is_some_and(|f| f.is_custom),
                has_ordered_targets: has_targets,
                connection_targets_changed: spec.key.spec_kind() == TechnicalSpecKind::Attribute
                    && has_targets,
                is_unsupported_value: collisions.is_field_unsupported(&spec.key, field_name),
                is_type_record_owner: scope.is_type_record_owner,
                verified_type_attribute: scope.verified_type_attribute.as_deref(),
            });

            let mut temporal = field.and_then(|f| {
                if is_added {
                    diff_time_samples(&[], &f.time_samples)
                } else {
                    diff_time_samples(&f.time_samples, &[])
                }
            });
            if let Some(detail) = temporal.as_mut()
                && let Some(interp) = spec
                    .fields
                    .get("interpolation")
                    .and_then(|f| extract_text_value(f.default_value.as_ref()))
            {
                if is_added {
                    detail.new_interpolation = Some(interp);
                } else {
                    detail.old_interpolation = Some(interp);
                }
            }

            let mut record = base_record(
                spec,
                scope,
                Some(field_name.to_owned()),
                change_kind,
                &classification,
                temporal,
            );
            if let Some(f) = field {
                attach_one_sided_field(&mut record, f, is_added);
            }
            emitter.push(
                record,
                classification.is_unclassified,
                scope.shared_material_root.clone(),
            );
        }
        TechnicalSpecKind::PseudoRoot
        | TechnicalSpecKind::Prim
        | TechnicalSpecKind::Variant
        | TechnicalSpecKind::VariantSet => {
            let classification = classify_container_spec_presence(
                spec.key.spec_kind(),
                prim_type,
                scope.is_type_record_owner,
            );
            let record = base_record(spec, scope, None, change_kind, &classification, None);
            emitter.push(
                record,
                classification.is_unclassified,
                scope.shared_material_root.clone(),
            );
        }
    }
}

fn diff_spec_metadata_pair(
    old_spec: &TechnicalSpecRecord,
    new_spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    prim_type: Option<&str>,
    api_schemas: &[String],
    emitter: &mut TechnicalEmitter<'_>,
) {
    let pairs = [
        (
            "specifier",
            old_spec.specifier.as_deref(),
            new_spec.specifier.as_deref(),
        ),
        (
            "typeName",
            old_spec.type_name.as_deref(),
            new_spec.type_name.as_deref(),
        ),
        ("kind", old_spec.kind.as_deref(), new_spec.kind.as_deref()),
    ];

    for (field_name, old_val, new_val) in pairs {
        if old_val == new_val {
            continue;
        }
        let classification = classify_field(&ClassificationContext {
            spec_kind: new_spec.key.spec_kind(),
            prim_type_name: prim_type,
            prim_api_schemas: api_schemas,
            field_name,
            usd_type_name: None,
            is_custom: false,
            has_ordered_targets: false,
            connection_targets_changed: false,
            is_unsupported_value: false,
            is_type_record_owner: scope.is_type_record_owner,
            verified_type_attribute: scope.verified_type_attribute.as_deref(),
        });
        let mut record = base_record(
            new_spec,
            scope,
            Some(field_name.to_owned()),
            TechnicalChangeKind::SpecMetadataChanged,
            &classification,
            None,
        );
        record.old_value = old_val.map(|v| CanonicalValue::Text(v.to_owned()));
        record.new_value = new_val.map(|v| CanonicalValue::Text(v.to_owned()));
        emitter.push(
            record,
            classification.is_unclassified,
            scope.shared_material_root.clone(),
        );
    }
}

fn diff_authored_prim_children(
    old_spec: &TechnicalSpecRecord,
    new_spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    config: &TypedDiffConfig,
    emitter: &mut TechnicalEmitter<'_>,
) {
    if !config.include_representation_order_changes
        || old_spec.authored_prim_children == new_spec.authored_prim_children
        || !is_pure_permutation(
            &old_spec.authored_prim_children,
            &new_spec.authored_prim_children,
        )
        || prim_order_field_changed(old_spec, new_spec)
    {
        return;
    }

    let classification = FieldClassification {
        category: ChangeCategory::Hierarchy,
        is_unclassified: false,
        reason: "sibling prim declaration order changed without explicit primOrder edit".to_owned(),
    };
    let mut record = base_record(
        new_spec,
        scope,
        Some("primChildren".to_owned()),
        TechnicalChangeKind::RepresentationOrderOnly,
        &classification,
        None,
    );
    record.old_ordered_targets = old_spec.authored_prim_children.clone();
    record.new_ordered_targets = new_spec.authored_prim_children.clone();
    record.engineering_suppressed = true;
    emitter.push(record, false, scope.shared_material_root.clone());
}

fn diff_field_entry(
    ctx: &SpecFieldContext<'_>,
    old_field: Option<&TypedAuthoredField>,
    new_field: Option<&TypedAuthoredField>,
    field_key: &str,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let logical_name = new_field
        .or(old_field)
        .map_or(field_key, |f| f.name.as_str());
    let is_temporal_meta = ctx.new_spec.key.spec_kind() == TechnicalSpecKind::Attribute
        && matches!(logical_name, "interpolation" | "spline" | "variability")
        && ctx.owning_prop != Some(logical_name);
    let is_unsupported = ctx
        .collisions
        .is_field_unsupported(&ctx.old_spec.key, logical_name)
        || ctx
            .collisions
            .is_field_unsupported(&ctx.new_spec.key, logical_name);

    match (old_field, new_field) {
        (None, Some(new_f)) => emit_one_sided_field(
            ctx,
            new_f,
            logical_name,
            true,
            is_temporal_meta,
            is_unsupported,
            emitter,
        ),
        (Some(old_f), None) => emit_one_sided_field(
            ctx,
            old_f,
            logical_name,
            false,
            is_temporal_meta,
            is_unsupported,
            emitter,
        ),
        (Some(old_f), Some(new_f)) => diff_existing_field_pair(
            ctx,
            old_f,
            new_f,
            logical_name,
            is_temporal_meta,
            is_unsupported,
            emitter,
        ),
        (None, None) => {}
    }
}

fn emit_one_sided_field(
    ctx: &SpecFieldContext<'_>,
    authored: &TypedAuthoredField,
    logical_name: &str,
    is_added: bool,
    is_temporal_meta: bool,
    is_unsupported: bool,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let has_targets = !authored.ordered_targets.is_empty();
    let conn_only = ctx.new_spec.key.spec_kind() == TechnicalSpecKind::Attribute
        && has_targets
        && authored.default_value.is_none()
        && authored.time_samples.is_empty();
    let classification = ctx.classify(
        logical_name,
        is_temporal_meta,
        authored,
        has_targets,
        conn_only,
        is_unsupported,
    );
    let temporal = if is_added {
        build_added_or_removed_temporal(
            logical_name,
            is_temporal_meta,
            ctx.new_spec.key.spec_kind(),
            None,
            Some(authored),
        )
    } else {
        build_added_or_removed_temporal(
            logical_name,
            is_temporal_meta,
            ctx.new_spec.key.spec_kind(),
            Some(authored),
            None,
        )
    };
    let change_kind = if !is_temporal_meta
        && !authored.time_samples.is_empty()
        && authored.default_value.is_none()
        && authored.ordered_targets.is_empty()
    {
        TechnicalChangeKind::TimeSamplesChanged
    } else if ORDERED_LIST_FIELDS.contains(&logical_name)
        || (has_targets && authored.default_value.is_none() && authored.time_samples.is_empty())
    {
        TechnicalChangeKind::OrderedListChanged
    } else if is_added {
        TechnicalChangeKind::FieldAdded
    } else {
        TechnicalChangeKind::FieldRemoved
    };

    let mut record = base_record(
        ctx.new_spec,
        ctx.scope,
        Some(logical_name.to_owned()),
        change_kind,
        &classification,
        temporal,
    );
    attach_one_sided_field(&mut record, authored, is_added);
    let migration_only = if is_added {
        ctx.is_migration_only_custom_data_change(logical_name, None, Some(authored))
    } else {
        ctx.is_migration_only_custom_data_change(logical_name, Some(authored), None)
    };
    if migration_only {
        record.engineering_suppressed = true;
        record.classification_reason =
            "profile migration metadata-only customData.nemeton change (suppressed from engineering delta)"
                .to_owned();
        emitter.record_migration_only_change();
        emitter.push(record, false, ctx.scope.shared_material_root.clone());
    } else {
        emitter.push(
            record,
            classification.is_unclassified,
            ctx.scope.shared_material_root.clone(),
        );
    }
}

fn diff_existing_field_pair(
    ctx: &SpecFieldContext<'_>,
    old_f: &TypedAuthoredField,
    new_f: &TypedAuthoredField,
    logical_name: &str,
    is_temporal_meta: bool,
    is_unsupported: bool,
    emitter: &mut TechnicalEmitter<'_>,
) {
    let default_changed =
        !opt_canonical_value_eq(old_f.default_value.as_ref(), new_f.default_value.as_ref());
    let usd_type_changed = old_f.usd_type_name != new_f.usd_type_name;
    let measurement_changed = old_f.measurement != new_f.measurement;
    let display_name_changed = old_f.display_name != new_f.display_name;
    let is_custom_changed = old_f.is_custom != new_f.is_custom;
    let ordered_targets_changed = old_f.ordered_targets != new_f.ordered_targets;
    let time_samples_detail = diff_time_samples(&old_f.time_samples, &new_f.time_samples);
    let value_changed =
        default_changed || usd_type_changed || measurement_changed || is_custom_changed;

    if is_temporal_meta {
        if value_changed || display_name_changed {
            let classification =
                ctx.classify(logical_name, true, new_f, false, false, is_unsupported);
            let temporal = build_temporal_metadata_detail(
                logical_name,
                old_f.default_value.as_ref(),
                new_f.default_value.as_ref(),
            );
            let mut record = base_record(
                ctx.new_spec,
                ctx.scope,
                Some(logical_name.to_owned()),
                TechnicalChangeKind::FieldValueChanged,
                &classification,
                Some(temporal),
            );
            attach_value_deltas(&mut record, old_f, new_f, true);
            emitter.push(
                record,
                classification.is_unclassified,
                ctx.scope.shared_material_root.clone(),
            );
        }
        return;
    }

    if display_name_changed {
        let classification = classify_field(&ClassificationContext {
            spec_kind: ctx.new_spec.key.spec_kind(),
            prim_type_name: ctx.prim_type,
            prim_api_schemas: ctx.api_schemas,
            field_name: "displayName",
            usd_type_name: None,
            is_custom: false,
            has_ordered_targets: false,
            connection_targets_changed: false,
            is_unsupported_value: false,
            is_type_record_owner: ctx.scope.is_type_record_owner,
            verified_type_attribute: ctx.scope.verified_type_attribute.as_deref(),
        });
        let mut record = base_record(
            ctx.new_spec,
            ctx.scope,
            Some("displayName".to_owned()),
            TechnicalChangeKind::FieldValueChanged,
            &classification,
            None,
        );
        record.old_value = old_f.display_name.clone().map(CanonicalValue::Text);
        record.new_value = new_f.display_name.clone().map(CanonicalValue::Text);
        emitter.push(
            record,
            classification.is_unclassified,
            ctx.scope.shared_material_root.clone(),
        );
    }

    let is_ordered = ORDERED_LIST_FIELDS.contains(&logical_name);
    let container_ordered_list = is_ordered
        && !matches!(
            ctx.new_spec.key.spec_kind(),
            TechnicalSpecKind::Attribute | TechnicalSpecKind::Relationship
        );
    let has_any_targets = !old_f.ordered_targets.is_empty() || !new_f.ordered_targets.is_empty();

    let mut targets_emitted = false;
    if value_changed || (container_ordered_list && ordered_targets_changed) {
        let change_kind = if is_ordered {
            TechnicalChangeKind::OrderedListChanged
        } else {
            TechnicalChangeKind::FieldValueChanged
        };
        let classification = ctx.classify(
            logical_name,
            false,
            new_f,
            has_any_targets,
            false,
            is_unsupported,
        );
        let mut record = base_record(
            ctx.new_spec,
            ctx.scope,
            Some(logical_name.to_owned()),
            change_kind,
            &classification,
            stage_timing_detail(ctx.new_spec.key.spec_kind(), logical_name),
        );
        attach_value_deltas(&mut record, old_f, new_f, true);
        if container_ordered_list && ordered_targets_changed {
            targets_emitted = true;
            record.old_ordered_targets = old_f.ordered_targets.clone();
            record.new_ordered_targets = new_f.ordered_targets.clone();
        }
        if ctx.is_migration_only_custom_data_change(logical_name, Some(old_f), Some(new_f)) {
            record.engineering_suppressed = true;
            record.classification_reason =
                "profile migration metadata-only customData.nemeton change (suppressed from engineering delta)"
                    .to_owned();
            emitter.record_migration_only_change();
            emitter.push(record, false, ctx.scope.shared_material_root.clone());
        } else {
            emitter.push(
                record,
                classification.is_unclassified,
                ctx.scope.shared_material_root.clone(),
            );
        }
    }

    if let Some(temporal_detail) = time_samples_detail {
        let classification = ctx.classify(
            logical_name,
            false,
            new_f,
            has_any_targets,
            false,
            is_unsupported,
        );
        let mut record = base_record(
            ctx.new_spec,
            ctx.scope,
            Some(logical_name.to_owned()),
            TechnicalChangeKind::TimeSamplesChanged,
            &classification,
            Some(temporal_detail),
        );
        attach_value_deltas(&mut record, old_f, new_f, false);
        emitter.push(
            record,
            classification.is_unclassified,
            ctx.scope.shared_material_root.clone(),
        );
    }

    if ordered_targets_changed && !targets_emitted {
        let classification = ctx.classify(
            logical_name,
            false,
            new_f,
            true,
            ctx.new_spec.key.spec_kind() == TechnicalSpecKind::Attribute,
            is_unsupported,
        );
        let mut record = base_record(
            ctx.new_spec,
            ctx.scope,
            Some(logical_name.to_owned()),
            TechnicalChangeKind::OrderedListChanged,
            &classification,
            None,
        );
        attach_value_deltas(&mut record, old_f, new_f, false);
        record.old_ordered_targets = old_f.ordered_targets.clone();
        record.new_ordered_targets = new_f.ordered_targets.clone();
        emitter.push(
            record,
            classification.is_unclassified,
            ctx.scope.shared_material_root.clone(),
        );
    }
}

fn base_record(
    spec: &TechnicalSpecRecord,
    scope: &ResolvedScope,
    field_name: Option<String>,
    change_kind: TechnicalChangeKind,
    classification: &FieldClassification,
    temporal: Option<TemporalChangeDetail>,
) -> TechnicalChangeRecord {
    TechnicalChangeRecord {
        id: 0,
        scope: scope.scope,
        spec_key: spec.key.clone(),
        prim_path: spec.prim_path.clone(),
        field_name,
        change_kind,
        category: classification.category,
        temporal,
        usd_type_name_before: None,
        usd_type_name_after: None,
        old_value: None,
        new_value: None,
        old_ordered_targets: Vec::new(),
        new_ordered_targets: Vec::new(),
        old_measurement: None,
        new_measurement: None,
        attributed_engineering_key: scope.attributed_key.clone(),
        engineering_suppressed: scope.engineering_suppressed,
        classification_reason: classification.reason.clone(),
    }
}

fn attach_one_sided_field(
    record: &mut TechnicalChangeRecord,
    authored: &TypedAuthoredField,
    is_added: bool,
) {
    if is_added {
        record.usd_type_name_after = authored.usd_type_name.clone();
        record.new_value = authored.default_value.clone();
        record.new_ordered_targets = authored.ordered_targets.clone();
        record.new_measurement = authored.measurement.clone();
    } else {
        record.usd_type_name_before = authored.usd_type_name.clone();
        record.old_value = authored.default_value.clone();
        record.old_ordered_targets = authored.ordered_targets.clone();
        record.old_measurement = authored.measurement.clone();
    }
}

fn attach_value_deltas(
    record: &mut TechnicalChangeRecord,
    old_f: &TypedAuthoredField,
    new_f: &TypedAuthoredField,
    include_defaults: bool,
) {
    record.usd_type_name_before = old_f.usd_type_name.clone();
    record.usd_type_name_after = new_f.usd_type_name.clone();
    record.old_measurement = old_f.measurement.clone();
    record.new_measurement = new_f.measurement.clone();
    if include_defaults {
        record.old_value = old_f.default_value.clone();
        record.new_value = new_f.default_value.clone();
    }
}

fn build_added_or_removed_temporal(
    logical_name: &str,
    is_temporal_meta: bool,
    spec_kind: TechnicalSpecKind,
    old_field: Option<&TypedAuthoredField>,
    new_field: Option<&TypedAuthoredField>,
) -> Option<TemporalChangeDetail> {
    if is_temporal_meta {
        return Some(build_temporal_metadata_detail(
            logical_name,
            old_field.and_then(|f| f.default_value.as_ref()),
            new_field.and_then(|f| f.default_value.as_ref()),
        ));
    }

    if let Some(detail) = stage_timing_detail(spec_kind, logical_name) {
        return Some(detail);
    }

    match (old_field, new_field) {
        (None, Some(new_f)) => diff_time_samples(&[], &new_f.time_samples),
        (Some(old_f), None) => diff_time_samples(&old_f.time_samples, &[]),
        _ => None,
    }
}

fn build_temporal_metadata_detail(
    logical_name: &str,
    old_value: Option<&CanonicalValue>,
    new_value: Option<&CanonicalValue>,
) -> TemporalChangeDetail {
    let qualifier = match logical_name {
        "interpolation" => TemporalQualifier::InterpolationModified,
        "spline" => TemporalQualifier::SplineModified,
        _ => TemporalQualifier::VariabilityModified,
    };
    let (old_interpolation, new_interpolation) = if logical_name == "interpolation" {
        (extract_text_value(old_value), extract_text_value(new_value))
    } else {
        (None, None)
    };
    TemporalChangeDetail {
        qualifiers: vec![qualifier],
        added_time_codes: Vec::new(),
        removed_time_codes: Vec::new(),
        modified_time_codes: Vec::new(),
        old_interpolation,
        new_interpolation,
    }
}

fn stage_timing_detail(
    spec_kind: TechnicalSpecKind,
    field_name: &str,
) -> Option<TemporalChangeDetail> {
    if spec_kind == TechnicalSpecKind::PseudoRoot && STAGE_TIMING_FIELDS.contains(&field_name) {
        Some(TemporalChangeDetail {
            qualifiers: vec![TemporalQualifier::StageTimingModified],
            added_time_codes: Vec::new(),
            removed_time_codes: Vec::new(),
            modified_time_codes: Vec::new(),
            old_interpolation: None,
            new_interpolation: None,
        })
    } else {
        None
    }
}

fn owning_property_name(spec_key: &TechnicalSpecKey) -> Option<String> {
    if !matches!(
        spec_key.spec_kind(),
        TechnicalSpecKind::Attribute | TechnicalSpecKind::Relationship
    ) {
        return None;
    }
    spec_key
        .spec_path()
        .rsplit_once('.')
        .map(|(_, prop)| prop.to_owned())
}

fn is_pure_permutation(left: &[String], right: &[String]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_sorted: Vec<&str> = left.iter().map(String::as_str).collect();
    let mut right_sorted: Vec<&str> = right.iter().map(String::as_str).collect();
    left_sorted.sort_unstable();
    right_sorted.sort_unstable();
    left_sorted == right_sorted
}

fn prim_order_field_changed(
    old_spec: &TechnicalSpecRecord,
    new_spec: &TechnicalSpecRecord,
) -> bool {
    match (
        old_spec.fields.get("primOrder"),
        new_spec.fields.get("primOrder"),
    ) {
        (None, None) => false,
        (Some(old_f), Some(new_f)) => {
            !opt_canonical_value_eq(old_f.default_value.as_ref(), new_f.default_value.as_ref())
                || old_f.ordered_targets != new_f.ordered_targets
        }
        _ => true,
    }
}
