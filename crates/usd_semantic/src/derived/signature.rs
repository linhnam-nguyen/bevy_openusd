//! Pass 4: domain-separated framed BLAKE3 signatures for technical specs,
//! engineering records, physical occurrences, and the root derived index.

use std::collections::BTreeMap;

use usd_model::{
    Bounds3, CanonicalValue, CompositionArcKind, DependencyEdge, DependencyEdgeKind,
    DependencyNodeRef, EdgeProvenance, EngineeringEntityKey, EngineeringIdentityProvenance,
    EngineeringRecord, EngineeringRole, EngineeringTypeRecord, ExtractionDiagnostic,
    GeometrySignature, HashDigest, MeasurementMetadata, OccurrenceEngineeringBinding,
    PhysicalOccurrenceKey, PhysicalOccurrenceRecord, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, RuntimeOccurrenceRef, SemanticIndexProvenance, StageUnitContext,
    TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord, TimedValueSample, TransformSignature,
    TypeAttributionStatus, TypedAuthoredField,
};

const TECHNICAL_SPEC_DOMAIN: &[u8] = b"nemeton.technical-spec.v1\0";
const ENGINEERING_ENTITY_DOMAIN: &[u8] = b"nemeton.engineering-entity.v1\0";
const ENGINEERING_TYPE_DOMAIN: &[u8] = b"nemeton.engineering-type.v1\0";
const PHYSICAL_OCCURRENCE_DOMAIN: &[u8] = b"nemeton.physical-occurrence.v1\0";
const DERIVED_INDEX_DOMAIN: &[u8] = b"nemeton.derived-semantic-index.v1\0";

const CANONICAL_F64_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;
const FRAME_HASHER_BUFFER_LEN: usize = 16 * 1024;

pub(super) struct DerivedIndexSections<'a> {
    pub(super) provenance: &'a SemanticIndexProvenance,
    pub(super) stage_units: &'a StageUnitContext,
    pub(super) technical_specs: &'a mut BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
    pub(super) engineering_entities: &'a mut BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    pub(super) engineering_types: &'a mut BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
    pub(super) physical_occurrences:
        &'a mut BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceRecord>,
    pub(super) dependencies: &'a [DependencyEdge],
    pub(super) diagnostics: &'a [ExtractionDiagnostic],
    pub(super) migration_entries: &'a [ProfileMigrationEntry],
    pub(super) prior_profile_hash: Option<HashDigest>,
}

pub(super) fn finalize_derived_signatures(sections: &mut DerivedIndexSections<'_>) -> HashDigest {
    for record in sections.technical_specs.values_mut() {
        record.signature = compute_technical_spec_signature(record, sections.stage_units);
    }

    for record in sections.engineering_entities.values_mut() {
        record.signature = compute_engineering_entity_signature(record, sections.technical_specs);
    }

    for record in sections.engineering_types.values_mut() {
        record.signature = compute_engineering_type_signature(record, sections.technical_specs);
    }

    for record in sections.physical_occurrences.values_mut() {
        record.signature = compute_physical_occurrence_signature(record);
    }

    compute_derived_index_signature(sections)
}

pub(super) fn compute_technical_spec_signature(
    record: &TechnicalSpecRecord,
    stage_units: &StageUnitContext,
) -> HashDigest {
    let mut h = FrameHasher::new(TECHNICAL_SPEC_DOMAIN);
    h.technical_spec_key(&record.key);
    h.str(&record.prim_path);
    h.opt_str(record.specifier.as_deref());
    h.opt_str(record.type_name.as_deref());
    h.opt_str(record.kind.as_deref());
    h.u64(record.authored_prim_children.len() as u64);
    for child in &record.authored_prim_children {
        h.str(child);
    }
    h.u64(record.fields.len() as u64);
    for (field_key, field) in &record.fields {
        h.str(field_key);
        h.typed_field(field);
    }
    h.stage_units(stage_units);
    h.finish()
}

pub(super) fn compute_engineering_entity_signature(
    record: &EngineeringRecord,
    technical_specs: &BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
) -> HashDigest {
    let mut h = FrameHasher::new(ENGINEERING_ENTITY_DOMAIN);
    h.engineering_key(&record.key);
    h.opt_str(record.display_name.as_deref());
    h.identity_provenance(&record.provenance);
    h.opt_engineering_key(record.type_key.as_ref());
    h.type_attribution(&record.type_attribution);
    h.owned_spec_signatures(&record.owned_technical_specs, technical_specs);
    h.finish()
}

pub(super) fn compute_engineering_type_signature(
    record: &EngineeringTypeRecord,
    technical_specs: &BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
) -> HashDigest {
    let mut h = FrameHasher::new(ENGINEERING_TYPE_DOMAIN);
    h.engineering_key(&record.key);
    h.opt_str(record.type_name.as_deref());
    h.type_attribution(&record.attribution);
    h.u64(record.instance_keys.len() as u64);
    for instance_key in &record.instance_keys {
        h.engineering_key(instance_key);
    }
    h.owned_spec_signatures(&record.owned_technical_specs, technical_specs);
    h.finish()
}

pub(super) fn compute_physical_occurrence_signature(
    record: &PhysicalOccurrenceRecord,
) -> HashDigest {
    let mut h = FrameHasher::new(PHYSICAL_OCCURRENCE_DOMAIN);
    h.physical_occurrence_key(&record.key);
    h.str(&record.prim_path);
    h.occurrence_binding(&record.binding);
    h.opt_engineering_key(record.owning_engineering_key.as_ref());
    h.opt_engineering_key(record.type_key.as_ref());
    h.opt_str(record.prototype_path.as_deref());
    h.bool(record.is_instance);
    h.bool(record.is_instance_proxy);
    h.transform(&record.local_transform);
    h.transform(&record.world_transform);
    h.geometry(record.geometry.as_ref());
    h.u64(record.runtime_occurrences.len() as u64);
    for runtime_ref in &record.runtime_occurrences {
        h.runtime_occurrence_ref(runtime_ref);
    }
    h.finish()
}

pub(super) fn compute_derived_index_signature(sections: &DerivedIndexSections<'_>) -> HashDigest {
    let mut h = FrameHasher::new(DERIVED_INDEX_DOMAIN);
    h.provenance(sections.provenance);
    h.stage_units(sections.stage_units);

    h.u64(sections.technical_specs.len() as u64);
    for (key, record) in sections.technical_specs.iter() {
        h.technical_spec_key(key);
        h.digest(record.signature);
    }

    h.u64(sections.engineering_entities.len() as u64);
    for (key, record) in sections.engineering_entities.iter() {
        h.engineering_key(key);
        h.digest(record.signature);
    }

    h.u64(sections.engineering_types.len() as u64);
    for (key, record) in sections.engineering_types.iter() {
        h.engineering_key(key);
        h.digest(record.signature);
    }

    h.u64(sections.physical_occurrences.len() as u64);
    for (key, record) in sections.physical_occurrences.iter() {
        h.physical_occurrence_key(key);
        h.digest(record.signature);
    }

    h.u64(sections.dependencies.len() as u64);
    for edge in sections.dependencies {
        h.dependency_edge(edge);
    }

    h.u64(sections.diagnostics.len() as u64);
    for diagnostic in sections.diagnostics {
        h.diagnostic(diagnostic);
    }

    h.u64(sections.migration_entries.len() as u64);
    for entry in sections.migration_entries {
        h.migration_entry(entry);
    }

    h.opt_digest(sections.prior_profile_hash);

    h.finish()
}

struct FrameHasher {
    hasher: blake3::Hasher,
    buf: [u8; FRAME_HASHER_BUFFER_LEN],
    len: usize,
}

impl FrameHasher {
    fn new(domain: &[u8]) -> Self {
        let mut frame = Self {
            hasher: blake3::Hasher::new(),
            buf: [0u8; FRAME_HASHER_BUFFER_LEN],
            len: 0,
        };
        frame.write_bytes(domain);
        frame
    }

    #[inline]
    fn flush(&mut self) {
        if self.len > 0 {
            self.hasher.update(&self.buf[..self.len]);
            self.len = 0;
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        let remaining = FRAME_HASHER_BUFFER_LEN - self.len;
        if bytes.len() <= remaining {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
            return;
        }
        self.flush();
        if bytes.len() >= FRAME_HASHER_BUFFER_LEN {
            self.hasher.update(bytes);
        } else {
            self.buf[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
        }
    }

    #[inline]
    fn tag(&mut self, value: u8) {
        if self.len == FRAME_HASHER_BUFFER_LEN {
            self.flush();
        }
        self.buf[self.len] = value;
        self.len += 1;
    }

    #[inline]
    fn bool(&mut self, value: bool) {
        self.tag(u8::from(value));
    }

    #[inline]
    fn u32(&mut self, value: u32) {
        self.write_bytes(&value.to_le_bytes());
    }

    #[inline]
    fn u64(&mut self, value: u64) {
        self.write_bytes(&value.to_le_bytes());
    }

    #[inline]
    fn i32(&mut self, value: i32) {
        self.write_bytes(&value.to_le_bytes());
    }

    #[inline]
    fn i64(&mut self, value: i64) {
        self.write_bytes(&value.to_le_bytes());
    }

    #[inline]
    fn f64(&mut self, value: f64) {
        self.write_bytes(&canonical_f64_bits(value).to_le_bytes());
    }

    fn opt<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        match value {
            Some(inner) => {
                self.tag(1);
                write(self, inner);
            }
            None => self.tag(0),
        }
    }

    fn opt_f64(&mut self, value: Option<f64>) {
        self.opt(value, Self::f64);
    }

    fn opt_i64(&mut self, value: Option<i64>) {
        self.opt(value, Self::i64);
    }

    #[inline]
    fn str(&mut self, value: &str) {
        self.u64(value.len() as u64);
        self.write_bytes(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        self.opt(value, Self::str);
    }

    #[inline]
    fn digest(&mut self, value: HashDigest) {
        self.write_bytes(value.as_bytes());
    }

    fn opt_digest(&mut self, value: Option<HashDigest>) {
        self.opt(value, Self::digest);
    }

    fn provenance(&mut self, provenance: &SemanticIndexProvenance) {
        self.digest(provenance.source_proof_hash);
        self.str(&provenance.revision_id);
        self.bool(provenance.is_dirty_working);
        self.opt_str(provenance.profile_id.as_deref());
        self.opt_str(provenance.profile_version.as_deref());
        self.opt_digest(provenance.profile_hash);
        self.digest(provenance.config_hash);
        self.u32(provenance.extraction_recipe_version);
        self.u32(provenance.schema_version);
    }

    fn stage_units(&mut self, units: &StageUnitContext) {
        self.f64(units.meters_per_unit);
        self.str(&units.up_axis);
        self.opt_f64(units.time_codes_per_second);
        self.opt_f64(units.frames_per_second);
        self.opt_f64(units.start_time_code);
        self.opt_f64(units.end_time_code);
    }

    fn typed_field(&mut self, field: &TypedAuthoredField) {
        self.str(&field.name);
        self.opt_str(field.usd_type_name.as_deref());
        match &field.default_value {
            Some(value) => {
                self.tag(1);
                self.canonical_value(value);
            }
            None => self.tag(0),
        }
        self.u64(field.time_samples.len() as u64);
        for sample in &field.time_samples {
            self.timed_sample(sample);
        }
        self.u64(field.ordered_targets.len() as u64);
        for target in &field.ordered_targets {
            self.str(target);
        }
        self.measurement(field.measurement.as_ref());
        self.opt_str(field.display_name.as_deref());
        self.bool(field.is_custom);
    }

    fn timed_sample(&mut self, sample: &TimedValueSample) {
        self.f64(sample.time_code);
        self.canonical_value(&sample.value);
    }

    fn measurement(&mut self, measurement: Option<&MeasurementMetadata>) {
        let Some(measurement) = measurement else {
            self.tag(0);
            return;
        };
        self.tag(1);
        self.str(measurement.quantity.as_str());
        self.str(measurement.canonical_unit.as_str());
        self.opt_str(measurement.source_unit.as_ref().map(|unit| unit.as_str()));
    }

    fn canonical_value(&mut self, value: &CanonicalValue) {
        match value {
            CanonicalValue::Null => self.tag(0),
            CanonicalValue::Bool(flag) => {
                self.tag(1);
                self.bool(*flag);
            }
            CanonicalValue::Integer(number) => {
                self.tag(2);
                self.i64(*number);
            }
            CanonicalValue::Real(number) => {
                self.tag(3);
                self.f64(*number);
            }
            CanonicalValue::Text(text) => {
                self.tag(4);
                self.str(text);
            }
            CanonicalValue::TextArray(items) => {
                self.tag(5);
                self.u64(items.len() as u64);
                for item in items {
                    self.str(item);
                }
            }
            CanonicalValue::NumberArray(items) => {
                self.tag(6);
                self.u64(items.len() as u64);
                for item in items {
                    self.f64(*item);
                }
            }
            CanonicalValue::Json(text) => {
                self.tag(7);
                self.str(text);
            }
        }
    }

    fn technical_spec_key(&mut self, key: &TechnicalSpecKey) {
        self.str(key.logical_layer_id());
        self.str(key.spec_path());
        self.tag(match key.spec_kind() {
            TechnicalSpecKind::PseudoRoot => 0,
            TechnicalSpecKind::Prim => 1,
            TechnicalSpecKind::Attribute => 2,
            TechnicalSpecKind::Relationship => 3,
            TechnicalSpecKind::Variant => 4,
            TechnicalSpecKind::VariantSet => 5,
        });
    }

    fn engineering_key(&mut self, key: &EngineeringEntityKey) {
        self.str(key.source_scope().as_str());
        self.str(key.source_system());
        self.tag(match key.role() {
            EngineeringRole::Instance => 0,
            EngineeringRole::Type => 1,
        });
        self.str(key.native_id());
    }

    fn opt_engineering_key(&mut self, key: Option<&EngineeringEntityKey>) {
        self.opt(key, Self::engineering_key);
    }

    fn identity_provenance(&mut self, provenance: &EngineeringIdentityProvenance) {
        match provenance {
            EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                layer_id,
                prim_path,
            } => {
                self.tag(0);
                self.str(layer_id);
                self.str(prim_path);
            }
        }
    }

    fn type_attribution(&mut self, status: &TypeAttributionStatus) {
        match status {
            TypeAttributionStatus::VerifiedAuthoredTypePrim {
                layer_id,
                prim_path,
            } => {
                self.tag(0);
                self.str(layer_id);
                self.str(prim_path);
            }
            TypeAttributionStatus::VerifiedInstanceMetadata { attribute } => {
                self.tag(1);
                self.str(attribute);
            }
            TypeAttributionStatus::Unknown { reason } => {
                self.tag(2);
                self.str(reason);
            }
        }
    }

    fn owned_spec_signatures(
        &mut self,
        owned_specs: &[TechnicalSpecKey],
        technical_specs: &BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
    ) {
        self.u64(owned_specs.len() as u64);
        for spec_key in owned_specs {
            self.technical_spec_key(spec_key);
            self.opt_digest(technical_specs.get(spec_key).map(|spec| spec.signature));
        }
    }

    fn physical_occurrence_key(&mut self, key: &PhysicalOccurrenceKey) {
        self.u64(key.placement_chain().len() as u64);
        for segment in key.placement_chain() {
            self.str(segment);
        }
        self.str(key.anchor_prim_path());
        self.opt_i64(key.point_instance_id());
    }

    fn occurrence_binding(&mut self, binding: &OccurrenceEngineeringBinding) {
        match binding {
            OccurrenceEngineeringBinding::VerifiedInstance { key } => {
                self.tag(0);
                self.engineering_key(key);
            }
            OccurrenceEngineeringBinding::VerifiedType { key } => {
                self.tag(1);
                self.engineering_key(key);
            }
            OccurrenceEngineeringBinding::GenericTechnical => self.tag(2),
            OccurrenceEngineeringBinding::UnresolvedCollision {
                conflicting_key,
                reason,
            } => {
                self.tag(3);
                self.engineering_key(conflicting_key);
                self.str(reason);
            }
        }
    }

    fn runtime_occurrence_ref(&mut self, runtime_ref: &RuntimeOccurrenceRef) {
        match runtime_ref {
            RuntimeOccurrenceRef::PrimPath { prim_path } => {
                self.tag(0);
                self.str(prim_path);
            }
            RuntimeOccurrenceRef::SceneMember {
                member_id,
                local_prim_path,
            } => {
                self.tag(1);
                self.str(member_id);
                self.str(local_prim_path);
            }
            RuntimeOccurrenceRef::PointInstance {
                instancer_path,
                instance_index,
                authored_id,
            } => {
                self.tag(2);
                self.str(instancer_path);
                self.u32(*instance_index);
                self.opt_i64(*authored_id);
            }
        }
    }

    fn transform(&mut self, transform: &TransformSignature) {
        for value in transform.translation_mm {
            self.i64(value);
        }
        for value in transform.rotation_quantized {
            self.i32(value);
        }
        for value in transform.scale_quantized {
            self.i32(value);
        }
        self.digest(transform.hash);
    }

    fn geometry(&mut self, geometry: Option<&GeometrySignature>) {
        let Some(geometry) = geometry else {
            self.tag(0);
            return;
        };
        self.tag(1);
        self.u32(geometry.vertex_count);
        self.u32(geometry.index_count);
        self.bounds(geometry.local_bounds);
        for value in geometry.local_centroid.0 {
            self.i64(value);
        }
        self.digest(geometry.topology_hash);
        self.digest(geometry.shape_hash);
        self.opt_str(geometry.render_blob.as_ref().map(|blob| blob.0.as_str()));
    }

    fn bounds(&mut self, bounds: Bounds3) {
        for value in bounds.min.into_iter().chain(bounds.max) {
            self.f64(value);
        }
    }

    fn dependency_edge(&mut self, edge: &DependencyEdge) {
        self.dependency_node(&edge.source);
        self.dependency_node(&edge.target);
        self.dependency_kind(&edge.kind);
        self.edge_provenance(&edge.provenance);
    }

    fn dependency_node(&mut self, node: &DependencyNodeRef) {
        match node {
            DependencyNodeRef::Engineering { key } => {
                self.tag(0);
                self.engineering_key(key);
            }
            DependencyNodeRef::TechnicalSpec { key } => {
                self.tag(1);
                self.technical_spec_key(key);
            }
            DependencyNodeRef::PhysicalOccurrence { key } => {
                self.tag(2);
                self.physical_occurrence_key(key);
            }
            DependencyNodeRef::StagePrim { prim_path } => {
                self.tag(3);
                self.str(prim_path);
            }
            DependencyNodeRef::Asset { identifier } => {
                self.tag(4);
                self.str(identifier);
            }
        }
    }

    fn dependency_kind(&mut self, kind: &DependencyEdgeKind) {
        match kind {
            DependencyEdgeKind::EngineeringOwnsSpec => self.tag(0),
            DependencyEdgeKind::TypeToInstance => self.tag(1),
            DependencyEdgeKind::InstanceToOccurrence => self.tag(2),
            DependencyEdgeKind::ParentChild => self.tag(3),
            DependencyEdgeKind::MaterialBinding {
                purpose,
                strength,
                order_index,
            } => {
                self.tag(4);
                self.opt_str(purpose.as_deref());
                self.opt_str(strength.as_deref());
                self.u32(*order_index);
            }
            DependencyEdgeKind::Relationship { name, order_index } => {
                self.tag(5);
                self.str(name);
                self.u32(*order_index);
            }
            DependencyEdgeKind::Composition {
                arc_kind,
                order_index,
            } => {
                self.tag(6);
                match arc_kind {
                    CompositionArcKind::SubLayer => self.tag(0),
                    CompositionArcKind::Reference => self.tag(1),
                    CompositionArcKind::Payload => self.tag(2),
                    CompositionArcKind::Inherits => self.tag(3),
                    CompositionArcKind::Specializes => self.tag(4),
                    CompositionArcKind::VariantSelection {
                        set_name,
                        selection,
                    } => {
                        self.tag(5);
                        self.str(set_name);
                        self.str(selection);
                    }
                }
                self.u32(*order_index);
            }
        }
    }

    fn edge_provenance(&mut self, provenance: &EdgeProvenance) {
        match provenance {
            EdgeProvenance::Authored {
                layer_id,
                spec_path,
            } => {
                self.tag(0);
                self.str(layer_id);
                self.str(spec_path);
            }
            EdgeProvenance::Composed { stage_path } => {
                self.tag(1);
                self.str(stage_path);
            }
            EdgeProvenance::Derived { rule } => {
                self.tag(2);
                self.str(rule);
            }
            EdgeProvenance::Uncertain { reason } => {
                self.tag(3);
                self.str(reason);
            }
        }
    }

    fn diagnostic(&mut self, diagnostic: &ExtractionDiagnostic) {
        match diagnostic {
            ExtractionDiagnostic::DuplicateEngineeringIdentity {
                key,
                first_layer,
                first_prim_path,
                duplicate_layer,
                duplicate_prim_path,
            } => {
                self.tag(0);
                self.engineering_key(key);
                self.str(first_layer);
                self.str(first_prim_path);
                self.str(duplicate_layer);
                self.str(duplicate_prim_path);
            }
            ExtractionDiagnostic::InvalidNemetonCustomData {
                layer_id,
                prim_path,
                reason,
            } => {
                self.tag(1);
                self.str(layer_id);
                self.str(prim_path);
                self.str(reason);
            }
            ExtractionDiagnostic::UnknownTypeAttribution {
                instance_key,
                prim_path,
                reason,
            } => {
                self.tag(2);
                self.engineering_key(instance_key);
                self.str(prim_path);
                self.str(reason);
            }
            ExtractionDiagnostic::UncertainDependency { prim_path, detail } => {
                self.tag(3);
                self.str(prim_path);
                self.str(detail);
            }
            ExtractionDiagnostic::UnsupportedFieldValue {
                layer_id,
                spec_path,
                field,
                detail,
            } => {
                self.tag(4);
                self.str(layer_id);
                self.str(spec_path);
                self.str(field);
                self.str(detail);
            }
        }
    }

    fn migration_entry(&mut self, entry: &ProfileMigrationEntry) {
        self.str(&entry.layer_id);
        self.str(&entry.prim_path);
        self.tag(match entry.status {
            ProfileMigrationMappingStatus::Preserved => 0,
            ProfileMigrationMappingStatus::Reconciled => 1,
            ProfileMigrationMappingStatus::BoundaryAdded => 2,
            ProfileMigrationMappingStatus::BoundaryRemoved => 3,
            ProfileMigrationMappingStatus::Unresolved => 4,
        });
        self.opt_engineering_key(entry.prior_key.as_ref());
        self.opt_engineering_key(entry.current_key.as_ref());
        self.opt_engineering_key(entry.prior_type_key.as_ref());
        self.opt_engineering_key(entry.current_type_key.as_ref());
        self.str(&entry.reason);
    }

    fn finish(mut self) -> HashDigest {
        self.flush();
        HashDigest::new(*self.hasher.finalize().as_bytes())
    }
}

fn canonical_f64_bits(value: f64) -> u64 {
    if value.is_nan() {
        CANONICAL_F64_NAN_BITS
    } else if value == 0.0 {
        0.0_f64.to_bits()
    } else {
        value.to_bits()
    }
}
