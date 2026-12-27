use std::collections::BTreeMap;

use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_model::{
    BlobId, Bounds3, CanonicalValue, ChangeCategory, ChangePresence, ComparisonDiagnostic,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    EngineeringEntityKey, EngineeringIdentityProvenance, EngineeringRecord, EngineeringRole,
    EngineeringTypeRecord, GeometryComparisonMode, GeometryEquivalenceConfig,
    GeometryEquivalenceMethod, GeometryEquivalenceOutcome, GeometrySignature, HashDigest,
    OccurrenceEngineeringBinding, PhysicalOccurrenceKey, PhysicalOccurrenceRecord, QuantizedPoint3,
    SemanticIndexProvenance, SourceDocumentScope, StageUnitContext, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord, TransformSignature, TypeAttributionStatus,
    TypedAuthoredField,
};

const ROOT_LAYER: &str = "root.usda";

fn digest(seed: u8) -> HashDigest {
    HashDigest::new([seed; HashDigest::BYTE_LEN])
}

fn eng_key(id: &str) -> EngineeringEntityKey {
    let scope = SourceDocumentScope::try_new("model:main").expect("valid scope");
    EngineeringEntityKey::try_new(scope, "revit", EngineeringRole::Instance, id)
        .expect("valid engineering key")
}

fn spec_key(layer: &str, path: &str, kind: TechnicalSpecKind) -> TechnicalSpecKey {
    TechnicalSpecKey::try_new(layer, path, kind).expect("valid technical spec key")
}

fn field(name: &str, value: Option<CanonicalValue>) -> TypedAuthoredField {
    TypedAuthoredField {
        name: name.to_owned(),
        usd_type_name: None,
        default_value: value,
        time_samples: Vec::new(),
        ordered_targets: Vec::new(),
        measurement: None,
        display_name: None,
        is_custom: false,
    }
}

fn flatten_points(points: &[[f64; 3]]) -> CanonicalValue {
    let mut out = Vec::with_capacity(points.len() * 3);
    for pt in points {
        out.extend_from_slice(pt);
    }
    CanonicalValue::NumberArray(out)
}

fn usize_array(values: &[usize]) -> CanonicalValue {
    CanonicalValue::NumberArray(values.iter().map(|&v| v as f64).collect())
}

struct IndexBuilder {
    index: DerivedSemanticIndex,
}

impl IndexBuilder {
    fn new(id_seed: u8, proof_seed: u8, revision: &str) -> Self {
        let mut builder = Self {
            index: DerivedSemanticIndex {
                index_id: digest(id_seed),
                provenance: SemanticIndexProvenance {
                    source_proof_hash: digest(proof_seed),
                    revision_id: revision.to_owned(),
                    is_dirty_working: false,
                    profile_id: Some("revit".to_owned()),
                    profile_version: Some("1.0".to_owned()),
                    profile_hash: Some(digest(10)),
                    config_hash: digest(11),
                    extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
                    schema_version: DERIVED_INDEX_SCHEMA_VERSION,
                },
                stage_units: StageUnitContext {
                    meters_per_unit: 1.0,
                    up_axis: "Z".to_owned(),
                    time_codes_per_second: Some(24.0),
                    frames_per_second: Some(24.0),
                    start_time_code: Some(0.0),
                    end_time_code: Some(100.0),
                },
                technical_specs: BTreeMap::new(),
                engineering_entities: BTreeMap::new(),
                engineering_types: BTreeMap::new(),
                physical_occurrences: BTreeMap::new(),
                dependencies: Vec::new(),
                diagnostics: Vec::new(),
                migration_entries: Vec::new(),
                prior_profile_hash: None,
            },
        };
        builder.add_pseudo_root(ROOT_LAYER);
        builder
    }

    fn with_stage_units(mut self, meters_per_unit: f64, up_axis: &str) -> Self {
        self.index.stage_units.meters_per_unit = meters_per_unit;
        self.index.stage_units.up_axis = up_axis.to_owned();
        self
    }

    fn add_pseudo_root(&mut self, layer: &str) {
        let key = spec_key(layer, "/", TechnicalSpecKind::PseudoRoot);
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key,
                prim_path: "/".to_owned(),
                specifier: None,
                type_name: None,
                kind: None,
                authored_prim_children: Vec::new(),
                fields: BTreeMap::new(),
                signature: digest(1),
            },
        );
    }

    fn add_prim(&mut self, layer: &str, path: &str, type_name: Option<&str>) -> TechnicalSpecKey {
        let key = spec_key(layer, path, TechnicalSpecKind::Prim);
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key: key.clone(),
                prim_path: path.to_owned(),
                specifier: Some("def".to_owned()),
                type_name: type_name.map(str::to_owned),
                kind: None,
                authored_prim_children: Vec::new(),
                fields: BTreeMap::new(),
                signature: digest(2),
            },
        );
        key
    }

    fn add_attr(
        &mut self,
        layer: &str,
        prim_path: &str,
        attr_name: &str,
        value: CanonicalValue,
    ) -> TechnicalSpecKey {
        let path = format!("{prim_path}.{attr_name}");
        let key = spec_key(layer, &path, TechnicalSpecKind::Attribute);
        let mut fields = BTreeMap::new();
        fields.insert(attr_name.to_owned(), field(attr_name, Some(value)));
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key: key.clone(),
                prim_path: prim_path.to_owned(),
                specifier: None,
                type_name: None,
                kind: None,
                authored_prim_children: Vec::new(),
                fields,
                signature: digest(3),
            },
        );
        key
    }

    fn add_attr_meta(
        &mut self,
        layer: &str,
        prim_path: &str,
        attr_name: &str,
        meta_name: &str,
        meta_value: CanonicalValue,
    ) {
        let path = format!("{prim_path}.{attr_name}");
        let key = spec_key(layer, &path, TechnicalSpecKind::Attribute);
        let record = self
            .index
            .technical_specs
            .get_mut(&key)
            .expect("attribute spec must exist before adding metadata");
        record
            .fields
            .insert(meta_name.to_owned(), field(meta_name, Some(meta_value)));
    }

    fn add_mesh_instance(
        &mut self,
        id: &str,
        prim_path: &str,
        points: &[[f64; 3]],
        counts: &[usize],
        indices: &[usize],
        extra_attrs: &[(&str, CanonicalValue)],
    ) -> EngineeringEntityKey {
        let mut owned = vec![
            self.add_prim(ROOT_LAYER, prim_path, Some("Mesh")),
            self.add_attr(ROOT_LAYER, prim_path, "points", flatten_points(points)),
            self.add_attr(
                ROOT_LAYER,
                prim_path,
                "faceVertexCounts",
                usize_array(counts),
            ),
            self.add_attr(
                ROOT_LAYER,
                prim_path,
                "faceVertexIndices",
                usize_array(indices),
            ),
        ];
        for (name, val) in extra_attrs {
            owned.push(self.add_attr(ROOT_LAYER, prim_path, name, val.clone()));
        }
        self.add_instance(id, ROOT_LAYER, prim_path, owned)
    }

    fn add_instance(
        &mut self,
        id: &str,
        layer: &str,
        prim_path: &str,
        owned_specs: Vec<TechnicalSpecKey>,
    ) -> EngineeringEntityKey {
        let key = eng_key(id);
        self.index.engineering_entities.insert(
            key.clone(),
            EngineeringRecord {
                key: key.clone(),
                display_name: Some(id.to_owned()),
                provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                    layer_id: layer.to_owned(),
                    prim_path: prim_path.to_owned(),
                },
                type_key: None,
                type_attribution: TypeAttributionStatus::Unknown {
                    reason: "unassigned".to_owned(),
                },
                owned_technical_specs: owned_specs,
                signature: digest(5),
            },
        );
        key
    }

    fn add_occurrence_with_geometry_signature(
        &mut self,
        entity_key: &EngineeringEntityKey,
        prim_path: &str,
        geometry: GeometrySignature,
    ) {
        let occ_key =
            PhysicalOccurrenceKey::try_new(Vec::new(), prim_path, None).expect("valid occ key");
        self.index.physical_occurrences.insert(
            occ_key.clone(),
            PhysicalOccurrenceRecord {
                key: occ_key,
                prim_path: prim_path.to_owned(),
                binding: OccurrenceEngineeringBinding::VerifiedInstance {
                    key: entity_key.clone(),
                },
                owning_engineering_key: Some(entity_key.clone()),
                type_key: None,
                prototype_path: None,
                is_instance: false,
                is_instance_proxy: false,
                local_transform: TransformSignature {
                    translation_mm: [0, 0, 0],
                    rotation_quantized: [0, 0, 0, 1000],
                    scale_quantized: [1000, 1000, 1000],
                    hash: digest(7),
                },
                world_transform: TransformSignature {
                    translation_mm: [0, 0, 0],
                    rotation_quantized: [0, 0, 0, 1000],
                    scale_quantized: [1000, 1000, 1000],
                    hash: digest(7),
                },
                geometry: Some(geometry),
                runtime_occurrences: Vec::new(),
                signature: digest(8),
            },
        );
    }

    fn build(self) -> DerivedSemanticIndex {
        self.index
    }
}

fn unit_cube_geometry(scale: f64) -> (Vec<[f64; 3]>, Vec<usize>, Vec<usize>) {
    let s = scale;
    let points = vec![
        [0.0, 0.0, 0.0],
        [s, 0.0, 0.0],
        [s, s, 0.0],
        [0.0, s, 0.0],
        [0.0, 0.0, s],
        [s, 0.0, s],
        [s, s, s],
        [0.0, s, s],
    ];
    let counts = vec![4; 6];
    let indices = vec![
        0, 3, 2, 1, // -Z
        4, 5, 6, 7, // +Z
        0, 1, 5, 4, // -Y
        3, 7, 6, 2, // +Y
        0, 4, 7, 3, // -X
        1, 2, 6, 5, // +X
    ];
    (points, counts, indices)
}

fn quad_strip_mesh(quads: &[[[f64; 3]; 4]]) -> (Vec<[f64; 3]>, Vec<usize>, Vec<usize>) {
    let mut points = Vec::with_capacity(quads.len() * 4);
    let mut counts = Vec::with_capacity(quads.len());
    let mut indices = Vec::with_capacity(quads.len() * 4);
    for quad in quads {
        let base = points.len();
        points.extend_from_slice(quad);
        counts.push(4);
        indices.extend_from_slice(&[base, base + 1, base + 2, base + 3]);
    }
    (points, counts, indices)
}

fn frame_with_hole_horizontal(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) -> (Vec<[f64; 3]>, Vec<usize>, Vec<usize>) {
    let quads = [
        [
            [0.0, 0.0, 0.0],
            [4.0, 0.0, 0.0],
            [4.0, y0, 0.0],
            [0.0, y0, 0.0],
        ],
        [
            [0.0, y1, 0.0],
            [4.0, y1, 0.0],
            [4.0, 4.0, 0.0],
            [0.0, 4.0, 0.0],
        ],
        [[0.0, y0, 0.0], [x0, y0, 0.0], [x0, y1, 0.0], [0.0, y1, 0.0]],
        [[x1, y0, 0.0], [4.0, y0, 0.0], [4.0, y1, 0.0], [x1, y1, 0.0]],
    ];
    quad_strip_mesh(&quads)
}

fn frame_with_hole_vertical(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) -> (Vec<[f64; 3]>, Vec<usize>, Vec<usize>) {
    let quads = [
        [
            [0.0, 0.0, 0.0],
            [x0, 0.0, 0.0],
            [x0, 4.0, 0.0],
            [0.0, 4.0, 0.0],
        ],
        [
            [x1, 0.0, 0.0],
            [4.0, 0.0, 0.0],
            [4.0, 4.0, 0.0],
            [x1, 4.0, 0.0],
        ],
        [[x0, 0.0, 0.0], [x1, 0.0, 0.0], [x1, y0, 0.0], [x0, y0, 0.0]],
        [[x0, y1, 0.0], [x1, y1, 0.0], [x1, 4.0, 0.0], [x0, 4.0, 0.0]],
    ];
    quad_strip_mesh(&quads)
}

// ---------------------------------------------------------------------------
// Category 1: Vertex/face reordering and orientation winding normalization
// ---------------------------------------------------------------------------

#[test]
fn mesh_reordering_and_equivalent_left_handed_winding_are_proven_equivalent() {
    let (pts_a, counts_a, idx_a) = unit_cube_geometry(1.0);

    // Permute vertices, reverse face order, cyclically rotate each face, and
    // flip winding with matching leftHanded orientation.
    let perm = [5usize, 2, 7, 0, 6, 1, 4, 3];
    let mut inv_perm = [0usize; 8];
    for (new_idx, &old_idx) in perm.iter().enumerate() {
        inv_perm[old_idx] = new_idx;
    }
    let pts_b: Vec<[f64; 3]> = perm.iter().map(|&old_idx| pts_a[old_idx]).collect();

    let mut idx_b = Vec::new();
    for face in idx_a.chunks_exact(4).rev() {
        let mut ring: Vec<usize> = face.iter().map(|&v| inv_perm[v]).collect();
        ring.reverse();
        ring.rotate_left(2);
        idx_b.extend(ring);
    }

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    base.add_mesh_instance("CUBE-1", "/World/Cube", &pts_a, &counts_a, &idx_a, &[]);

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    target.add_mesh_instance(
        "CUBE-1",
        "/World/Cube",
        &pts_b,
        &counts_a,
        &idx_b,
        &[("orientation", CanonicalValue::Text("leftHanded".to_owned()))],
    );

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(result.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(result.summary.geometry_uncertain_count, 0);
    assert_eq!(result.engineering_instances.len(), 1);
    let inst = &result.engineering_instances[0];
    assert_eq!(inst.presence, ChangePresence::Unchanged);
    assert!(!inst.categories.contains(ChangeCategory::Geometry));

    assert_eq!(result.geometry_evaluations.len(), 1);
    assert_eq!(
        result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
            max_observed_deviation_nanometers: 0,
        }
    );
    assert!(
        result
            .technical_changes
            .iter()
            .filter(|rec| rec.category == ChangeCategory::Geometry)
            .all(|rec| rec.engineering_suppressed)
    );
}

#[test]
fn mesh_inverted_winding_without_matching_orientation_is_detected_as_changed() {
    let (pts, counts, idx_a) = unit_cube_geometry(1.0);
    let mut idx_flipped = Vec::new();
    for face in idx_a.chunks_exact(4) {
        let mut ring = face.to_vec();
        ring.reverse();
        idx_flipped.extend(ring);
    }

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    base.add_mesh_instance("CUBE-1", "/World/Cube", &pts, &counts, &idx_a, &[]);

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    target.add_mesh_instance("CUBE-1", "/World/Cube", &pts, &counts, &idx_flipped, &[]);

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(result.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(
        result.engineering_instances[0].presence,
        ChangePresence::Modified
    );
    assert!(
        result.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));
}

// ---------------------------------------------------------------------------
// Category 2: Planar re-triangulation with holes and T-junctions
// ---------------------------------------------------------------------------

#[test]
fn planar_retriangulation_with_t_junctions_and_holes_proves_bidirectional_equivalence() {
    // Square with a T-junction interior seam on the target side.
    let base_pts = vec![
        [0.0, 0.0, 0.0],
        [2.0, 0.0, 0.0],
        [2.0, 2.0, 0.0],
        [0.0, 2.0, 0.0],
    ];
    let target_pts = vec![
        [0.0, 0.0, 0.0], // 0
        [1.0, 0.0, 0.0], // 1
        [2.0, 0.0, 0.0], // 2
        [2.0, 1.0, 0.0], // 3
        [2.0, 2.0, 0.0], // 4
        [1.0, 2.0, 0.0], // 5
        [0.0, 2.0, 0.0], // 6
        [1.0, 1.0, 0.0], // 7 (T-junction midpoint along x=1 seam)
    ];
    let target_counts = vec![3, 3, 3, 3, 3, 3];
    let target_indices = vec![
        0, 1, 5, // left half (long edge 1->5 without vertex 7)
        0, 5, 6, 1, 2, 3, // right-bottom quad
        1, 3, 7, 7, 3, 4, // right-top quad
        7, 4, 5,
    ];

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    base.add_mesh_instance(
        "PANEL-1",
        "/World/Panel",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[],
    );

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    target.add_mesh_instance(
        "PANEL-1",
        "/World/Panel",
        &target_pts,
        &target_counts,
        &target_indices,
        &[],
    );

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(result.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        result.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert!(matches!(
        result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::BidirectionalSurfaceEquivalence,
            max_observed_deviation_nanometers: 0,
        }
    ));

    // Planar frame with central square hole tiled horizontally vs vertically.
    let (h_pts, h_counts, h_idx) = frame_with_hole_horizontal(1.0, 1.0, 3.0, 3.0);
    let (v_pts, v_counts, v_idx) = frame_with_hole_vertical(1.0, 1.0, 3.0, 3.0);

    let mut hole_base = IndexBuilder::new(3, 3, "rev-3");
    hole_base.add_mesh_instance("FRAME-1", "/World/Frame", &h_pts, &h_counts, &h_idx, &[]);

    let mut hole_target = IndexBuilder::new(4, 4, "rev-4");
    hole_target.add_mesh_instance("FRAME-1", "/World/Frame", &v_pts, &v_counts, &v_idx, &[]);

    let hole_result = compare_derived_indices(
        &hole_base.build(),
        &hole_target.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(hole_result.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        hole_result.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert!(matches!(
        hole_result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::BidirectionalSurfaceEquivalence,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Category 3: Equal-bounds/equal-area cutout & shared render_blob GPU trap
// ---------------------------------------------------------------------------

#[test]
fn equal_bounds_equal_area_cutout_with_identical_render_blob_is_changed() {
    // Both frames share outer bounds [0..4, 0..4, 0] and total area 15.0 m^2,
    // plus identical fake GeometrySignature / render_blob, yet the 1x1 cutout moved.
    let (pts_a, counts_a, idx_a) = frame_with_hole_horizontal(0.5, 0.5, 1.5, 1.5);
    let (pts_b, counts_b, idx_b) = frame_with_hole_horizontal(2.5, 2.5, 3.5, 3.5);

    let shared_proxy_sig = GeometrySignature {
        vertex_count: 16,
        index_count: 16,
        local_bounds: Bounds3 {
            min: [0.0, 0.0, 0.0],
            max: [4.0, 4.0, 0.0],
        },
        local_centroid: QuantizedPoint3([2000, 2000, 0]),
        topology_hash: digest(42),
        shape_hash: digest(42),
        render_blob: Some(BlobId("shared-gpu-blob-digest".to_owned())),
    };

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    let key_a = base.add_mesh_instance("PLATE-1", "/World/Plate", &pts_a, &counts_a, &idx_a, &[]);
    base.add_occurrence_with_geometry_signature(&key_a, "/World/Plate", shared_proxy_sig.clone());

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    let key_b = target.add_mesh_instance("PLATE-1", "/World/Plate", &pts_b, &counts_b, &idx_b, &[]);
    target.add_occurrence_with_geometry_signature(&key_b, "/World/Plate", shared_proxy_sig);

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(result.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(
        result.engineering_instances[0].presence,
        ChangePresence::Modified
    );
    assert!(
        result.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));
}

// ---------------------------------------------------------------------------
// Category 4: Unit normalization, unit-scaled mismatch, upAxis & invalid units
// ---------------------------------------------------------------------------

#[test]
fn unit_normalization_proves_equivalence_while_unscaled_mismatch_and_invalid_units_fail() {
    let (pts_cm, counts, idx) = unit_cube_geometry(100.0);
    let (pts_m, _, _) = unit_cube_geometry(1.0);

    // 100 cm cube in cm stage == 1 m cube in m stage.
    let mut base_cm = IndexBuilder::new(1, 1, "rev-1").with_stage_units(0.01, "Z");
    base_cm.add_mesh_instance("BOX-1", "/World/Box", &pts_cm, &counts, &idx, &[]);

    let mut target_m = IndexBuilder::new(2, 2, "rev-2").with_stage_units(1.0, "Z");
    target_m.add_mesh_instance("BOX-1", "/World/Box", &pts_m, &counts, &idx, &[]);

    let equiv = compare_derived_indices(
        &base_cm.build(),
        &target_m.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(equiv.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        equiv.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );

    // Unscaled mismatch: 100 units in cm (1 m) vs 100 units in m (100 m) -> Changed.
    let mut base_cm_2 = IndexBuilder::new(3, 3, "rev-3").with_stage_units(0.01, "Z");
    base_cm_2.add_mesh_instance("BOX-1", "/World/Box", &pts_cm, &counts, &idx, &[]);

    let mut target_100m = IndexBuilder::new(4, 4, "rev-4").with_stage_units(1.0, "Z");
    target_100m.add_mesh_instance(
        "BOX-1",
        "/World/Box",
        &pts_cm,
        &counts,
        &idx,
        &[(
            "extent",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 100.0, 100.0, 100.0]),
        )],
    );

    let mismatch = compare_derived_indices(
        &base_cm_2.build(),
        &target_100m.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(mismatch.summary.geometry_proven_equivalent_count, 0);
    assert!(
        mismatch.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        mismatch.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed {
            observed_deviation_nanometers: Some(dev),
            ..
        } if dev > 0
    ));

    // upAxis mismatch -> Uncertain + diagnostic.
    let mut base_z = IndexBuilder::new(5, 5, "rev-5").with_stage_units(1.0, "Z");
    base_z.add_mesh_instance("BOX-1", "/World/Box", &pts_m, &counts, &idx, &[]);

    let mut target_y = IndexBuilder::new(6, 6, "rev-6").with_stage_units(1.0, "Y");
    target_y.add_mesh_instance(
        "BOX-1",
        "/World/Box",
        &pts_m,
        &counts,
        &idx,
        &[(
            "extent",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0]),
        )],
    );

    let up_axis_res = compare_derived_indices(
        &base_z.build(),
        &target_y.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(up_axis_res.summary.geometry_uncertain_count, 1);
    assert!(
        up_axis_res.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(up_axis_res.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::GeometryEquivalenceUncertain { .. }
    )));

    // Invalid meters_per_unit <= 0.0 -> Uncertain.
    let mut base_bad = IndexBuilder::new(7, 7, "rev-7").with_stage_units(0.0, "Z");
    base_bad.add_mesh_instance("BOX-1", "/World/Box", &pts_m, &counts, &idx, &[]);

    let mut target_ok = IndexBuilder::new(8, 8, "rev-8").with_stage_units(1.0, "Z");
    target_ok.add_mesh_instance(
        "BOX-1",
        "/World/Box",
        &pts_m,
        &counts,
        &idx,
        &[(
            "extent",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0]),
        )],
    );

    let bad_unit_res = compare_derived_indices(
        &base_bad.build(),
        &target_ok.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(bad_unit_res.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        bad_unit_res.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));
}

// ---------------------------------------------------------------------------
// Category 5: Tolerance boundary and ExactSignatureOnly mode
// ---------------------------------------------------------------------------

#[test]
fn tolerance_boundary_and_exact_signature_only_mode_are_enforced() {
    let base_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];
    let within_pts = vec![
        [0.0, 0.0, 0.00009], // 90_000 nm <= 100_000 nm
        [1.0, 0.0, 0.00009],
        [1.0, 1.0, 0.00009],
        [0.0, 1.0, 0.00009],
    ];
    let beyond_pts = vec![
        [0.0, 0.0, 0.00011], // 110_000 nm > 100_000 nm
        [1.0, 0.0, 0.00011],
        [1.0, 1.0, 0.00011],
        [0.0, 1.0, 0.00011],
    ];

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    base.add_mesh_instance("QUAD-1", "/World/Quad", &base_pts, &[4], &[0, 1, 2, 3], &[]);
    let base_idx = base.build();

    let mut target_within = IndexBuilder::new(2, 2, "rev-2");
    target_within.add_mesh_instance(
        "QUAD-1",
        "/World/Quad",
        &within_pts,
        &[4],
        &[0, 1, 2, 3],
        &[],
    );
    let target_within_idx = target_within.build();

    let mut target_beyond = IndexBuilder::new(3, 3, "rev-3");
    target_beyond.add_mesh_instance(
        "QUAD-1",
        "/World/Quad",
        &beyond_pts,
        &[4],
        &[0, 1, 2, 3],
        &[],
    );
    let target_beyond_idx = target_beyond.build();

    // Default tolerance 100_000 nm: 90_000 nm passes.
    let res_within =
        compare_derived_indices(&base_idx, &target_within_idx, &TypedDiffConfig::default())
            .expect("comparison succeeds");
    assert_eq!(res_within.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_within.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );

    // Default tolerance 100_000 nm: 110_000 nm fails as Changed.
    let res_beyond =
        compare_derived_indices(&base_idx, &target_beyond_idx, &TypedDiffConfig::default())
            .expect("comparison succeeds");
    assert_eq!(res_beyond.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_beyond.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );

    // Tighter tolerance 50_000 nm: 90_000 nm fails as Changed.
    let tight_config = TypedDiffConfig {
        geometry: GeometryEquivalenceConfig {
            tolerance_nanometers: 50_000,
            mode: GeometryComparisonMode::ProgressiveEquivalence,
        },
        ..TypedDiffConfig::default()
    };
    let res_tight = compare_derived_indices(&base_idx, &target_within_idx, &tight_config)
        .expect("comparison succeeds");
    assert_eq!(res_tight.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_tight.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );

    // ExactSignatureOnly mode disables progressive equivalence suppression.
    let exact_only = TypedDiffConfig {
        geometry: GeometryEquivalenceConfig {
            tolerance_nanometers: 100_000,
            mode: GeometryComparisonMode::ExactSignatureOnly,
        },
        ..TypedDiffConfig::default()
    };
    let res_exact_only = compare_derived_indices(&base_idx, &target_within_idx, &exact_only)
        .expect("comparison succeeds");
    assert_eq!(res_exact_only.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(
        res_exact_only.engineering_instances[0].presence,
        ChangePresence::Modified
    );
    assert!(
        res_exact_only.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
}

// ---------------------------------------------------------------------------
// Category 6: Independent Appearance / Transform preservation and extent check
// ---------------------------------------------------------------------------

#[test]
fn equivalent_geometry_preserves_independent_transform_and_appearance_changes() {
    let base_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];

    let mut base = IndexBuilder::new(1, 1, "rev-1");
    base.add_mesh_instance(
        "WALL-1",
        "/World/Wall",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[
            (
                "xformOp:translate",
                CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0]),
            ),
            (
                "primvars:displayColor",
                CanonicalValue::NumberArray(vec![0.8, 0.8, 0.8]),
            ),
        ],
    );

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    target.add_mesh_instance(
        "WALL-1",
        "/World/Wall",
        &base_pts,
        &[3, 3],
        &[0, 1, 2, 0, 2, 3],
        &[
            (
                "extent",
                CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0]),
            ),
            (
                "xformOp:translate",
                CanonicalValue::NumberArray(vec![2.0, 0.0, 0.0]),
            ),
            (
                "primvars:displayColor",
                CanonicalValue::NumberArray(vec![0.2, 0.4, 0.9]),
            ),
        ],
    );

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(result.summary.geometry_proven_equivalent_count, 1);
    let inst = &result.engineering_instances[0];
    assert_eq!(inst.presence, ChangePresence::Modified);
    assert!(!inst.categories.contains(ChangeCategory::Geometry));
    assert!(inst.categories.contains(ChangeCategory::Transform));
    assert!(inst.categories.contains(ChangeCategory::Appearance));

    // Inconsistent target extent is NOT suppressed.
    let mut bad_extent_target = IndexBuilder::new(3, 3, "rev-3");
    bad_extent_target.add_mesh_instance(
        "WALL-1",
        "/World/Wall",
        &base_pts,
        &[3, 3],
        &[0, 1, 2, 0, 2, 3],
        &[(
            "extent",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 9.0, 9.0, 9.0]),
        )],
    );
    let mut base_clean = IndexBuilder::new(4, 4, "rev-4");
    base_clean.add_mesh_instance("WALL-1", "/World/Wall", &base_pts, &[4], &[0, 1, 2, 3], &[]);

    let bad_extent_res = compare_derived_indices(
        &base_clean.build(),
        &bad_extent_target.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    assert_eq!(bad_extent_res.summary.geometry_proven_equivalent_count, 0);
    assert!(
        bad_extent_res.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
}

// ---------------------------------------------------------------------------
// Category 7: doubleSided and subdivisionScheme non-suppression
// ---------------------------------------------------------------------------

#[test]
fn double_sided_and_subdivision_scheme_changes_are_never_suppressed() {
    let base_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];

    // doubleSided change: false -> true.
    let mut base_ds = IndexBuilder::new(1, 1, "rev-1");
    base_ds.add_mesh_instance(
        "SHEET-1",
        "/World/Sheet",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[("doubleSided", CanonicalValue::Bool(false))],
    );
    let mut target_ds = IndexBuilder::new(2, 2, "rev-2");
    target_ds.add_mesh_instance(
        "SHEET-1",
        "/World/Sheet",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[("doubleSided", CanonicalValue::Bool(true))],
    );

    let res_ds = compare_derived_indices(
        &base_ds.build(),
        &target_ds.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_ds.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_ds.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_ds.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));

    // subdivisionScheme change: none -> catmullClark.
    let mut base_subdiv = IndexBuilder::new(3, 3, "rev-3");
    base_subdiv.add_mesh_instance(
        "SHEET-1",
        "/World/Sheet",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[("subdivisionScheme", CanonicalValue::Text("none".to_owned()))],
    );
    let mut target_subdiv = IndexBuilder::new(4, 4, "rev-4");
    target_subdiv.add_mesh_instance(
        "SHEET-1",
        "/World/Sheet",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );

    let res_subdiv = compare_derived_indices(
        &base_subdiv.build(),
        &target_subdiv.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_subdiv.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_subdiv.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_subdiv.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));

    // Active catmullClark with re-triangulated topology fails closed to Uncertain.
    let mut base_cc = IndexBuilder::new(5, 5, "rev-5");
    base_cc.add_mesh_instance(
        "SUBDIV-1",
        "/World/Subdiv",
        &base_pts,
        &[4],
        &[0, 1, 2, 3],
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );
    let mut target_cc = IndexBuilder::new(6, 6, "rev-6");
    target_cc.add_mesh_instance(
        "SUBDIV-1",
        "/World/Subdiv",
        &base_pts,
        &[3, 3],
        &[0, 1, 2, 0, 2, 3],
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );

    let res_cc = compare_derived_indices(
        &base_cc.build(),
        &target_cc.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cc.summary.geometry_uncertain_count, 1);
    assert!(
        res_cc.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_cc.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));
}

// ---------------------------------------------------------------------------
// Category 8: Non-manifold, degenerate, non-planar, NURBS, cubic-curve, spline
// ---------------------------------------------------------------------------

#[test]
fn non_manifold_degenerate_non_planar_nurbs_cubic_and_spline_fail_closed_uncertain() {
    // 1. Non-manifold: 3 triangles sharing edge (0, 1) with differing topology.
    let nm_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.5, 1.0, 0.0],
        [0.5, -1.0, 0.0],
        [0.5, 0.0, 1.0],
    ];
    let nm_split_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.5, 1.0, 0.0],
        [0.5, -1.0, 0.0],
        [0.5, 0.0, 1.0],
        [0.5, 0.0, 0.0],
    ];
    let mut base_nm2 = IndexBuilder::new(3, 3, "rev-3");
    base_nm2.add_mesh_instance(
        "NM-2",
        "/World/Nm2",
        &nm_pts,
        &[3, 3, 3],
        &[0, 1, 2, 1, 0, 3, 0, 1, 4],
        &[],
    );
    let mut target_nm2 = IndexBuilder::new(4, 4, "rev-4");
    target_nm2.add_mesh_instance(
        "NM-2",
        "/World/Nm2",
        &nm_split_pts,
        &[3, 3, 3, 3],
        &[0, 5, 2, 5, 1, 2, 1, 0, 3, 0, 1, 4],
        &[],
    );
    let res_nm2 = compare_derived_indices(
        &base_nm2.build(),
        &target_nm2.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_nm2.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_nm2.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));
    assert!(res_nm2.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::GeometryEquivalenceUncertain { .. }
    )));

    // 2. Degenerate zero-area triangle.
    let degen_pts = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let valid_pts = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.5, 1.0, 0.0]];
    let mut base_deg = IndexBuilder::new(5, 5, "rev-5");
    base_deg.add_mesh_instance("DEG-1", "/World/Deg", &degen_pts, &[3], &[0, 1, 2], &[]);
    let mut target_deg = IndexBuilder::new(6, 6, "rev-6");
    target_deg.add_mesh_instance("DEG-1", "/World/Deg", &valid_pts, &[3], &[0, 1, 2], &[]);
    let res_deg = compare_derived_indices(
        &base_deg.build(),
        &target_deg.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_deg.summary.geometry_uncertain_count, 1);

    // 3. Non-planar quad vs triangulated quad.
    let warped_pts = vec![
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.05],
        [0.0, 1.0, 0.0],
    ];
    let mut base_np = IndexBuilder::new(7, 7, "rev-7");
    base_np.add_mesh_instance(
        "WARP-1",
        "/World/Warp",
        &warped_pts,
        &[4],
        &[0, 1, 2, 3],
        &[],
    );
    let mut target_np = IndexBuilder::new(8, 8, "rev-8");
    target_np.add_mesh_instance(
        "WARP-1",
        "/World/Warp",
        &warped_pts,
        &[3, 3],
        &[0, 1, 2, 0, 2, 3],
        &[],
    );
    let res_np = compare_derived_indices(
        &base_np.build(),
        &target_np.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_np.summary.geometry_uncertain_count, 1);

    // 4. Unsupported NurbsPatch schema with differing points.
    let mut base_nurbs = IndexBuilder::new(9, 9, "rev-9");
    let np_owned_a = vec![
        base_nurbs.add_prim(ROOT_LAYER, "/World/Nurbs", Some("NurbsPatch")),
        base_nurbs.add_attr(
            ROOT_LAYER,
            "/World/Nurbs",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]),
        ),
    ];
    base_nurbs.add_instance("NURBS-1", ROOT_LAYER, "/World/Nurbs", np_owned_a);

    let mut target_nurbs = IndexBuilder::new(10, 10, "rev-10");
    let np_owned_b = vec![
        target_nurbs.add_prim(ROOT_LAYER, "/World/Nurbs", Some("NurbsPatch")),
        target_nurbs.add_attr(
            ROOT_LAYER,
            "/World/Nurbs",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.00001]]),
        ),
    ];
    target_nurbs.add_instance("NURBS-1", ROOT_LAYER, "/World/Nurbs", np_owned_b);

    let res_nurbs = compare_derived_indices(
        &base_nurbs.build(),
        &target_nurbs.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_nurbs.summary.geometry_uncertain_count, 1);

    // 5. Cubic BasisCurves fails closed to Uncertain.
    let mut base_cubic = IndexBuilder::new(11, 11, "rev-11");
    let cubic_owned_a = vec![
        base_cubic.add_prim(ROOT_LAYER, "/World/Curve", Some("BasisCurves")),
        base_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "type",
            CanonicalValue::Text("cubic".to_owned()),
        ),
        base_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "basis",
            CanonicalValue::Text("bspline".to_owned()),
        ),
        base_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        base_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "points",
            flatten_points(&[
                [0.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [2.0, 1.0, 0.0],
                [3.0, 0.0, 0.0],
            ]),
        ),
    ];
    base_cubic.add_instance("CURVE-C", ROOT_LAYER, "/World/Curve", cubic_owned_a);

    let mut target_cubic = IndexBuilder::new(12, 12, "rev-12");
    let cubic_owned_b = vec![
        target_cubic.add_prim(ROOT_LAYER, "/World/Curve", Some("BasisCurves")),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "type",
            CanonicalValue::Text("cubic".to_owned()),
        ),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "basis",
            CanonicalValue::Text("bspline".to_owned()),
        ),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Curve",
            "points",
            flatten_points(&[
                [0.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [2.0, 1.0, 0.0],
                [3.0, 0.00001, 0.0],
            ]),
        ),
    ];
    target_cubic.add_instance("CURVE-C", ROOT_LAYER, "/World/Curve", cubic_owned_b);

    let res_cubic = compare_derived_indices(
        &base_cubic.build(),
        &target_cubic.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cubic.summary.geometry_uncertain_count, 1);

    // 6. Authored spline metadata on points fails closed to Uncertain.
    let mut base_spline = IndexBuilder::new(13, 13, "rev-13");
    base_spline.add_mesh_instance("SPL-1", "/World/Spl", &valid_pts, &[3], &[0, 1, 2], &[]);
    let mut target_spline = IndexBuilder::new(14, 14, "rev-14");
    target_spline.add_mesh_instance("SPL-1", "/World/Spl", &valid_pts, &[3], &[0, 1, 2], &[]);
    target_spline.add_attr_meta(
        ROOT_LAYER,
        "/World/Spl",
        "points",
        "spline",
        CanonicalValue::Json("{\"knots\":[]}".to_owned()),
    );
    let res_spline = compare_derived_indices(
        &base_spline.build(),
        &target_spline.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_spline.summary.geometry_uncertain_count, 1);
}

// ---------------------------------------------------------------------------
// Category 9: Linear BasisCurves
// ---------------------------------------------------------------------------

#[test]
fn linear_basis_curves_prove_reversed_and_subdivided_equivalence_and_detect_drift() {
    // 1. Reversed open polyline -> CanonicalPolylineSignature.
    let mut base_rev = IndexBuilder::new(1, 1, "rev-1");
    let owned_a = vec![
        base_rev.add_prim(ROOT_LAYER, "/World/PipeCenter", Some("BasisCurves")),
        base_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        base_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "curveVertexCounts",
            usize_array(&[3]),
        ),
        base_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 2.0, 0.0]]),
        ),
        base_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "widths",
            CanonicalValue::NumberArray(vec![0.05]),
        ),
    ];
    base_rev.add_instance("PIPE-1", ROOT_LAYER, "/World/PipeCenter", owned_a);

    let mut target_rev = IndexBuilder::new(2, 2, "rev-2");
    let owned_b = vec![
        target_rev.add_prim(ROOT_LAYER, "/World/PipeCenter", Some("BasisCurves")),
        target_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        target_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "curveVertexCounts",
            usize_array(&[3]),
        ),
        target_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "points",
            flatten_points(&[[1.0, 2.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 0.0]]),
        ),
        target_rev.add_attr(
            ROOT_LAYER,
            "/World/PipeCenter",
            "widths",
            CanonicalValue::NumberArray(vec![0.05]),
        ),
    ];
    target_rev.add_instance("PIPE-1", ROOT_LAYER, "/World/PipeCenter", owned_b);

    let res_rev = compare_derived_indices(
        &base_rev.build(),
        &target_rev.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_rev.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_rev.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert_eq!(
        res_rev.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalPolylineSignature,
            max_observed_deviation_nanometers: 0,
        }
    );

    // 2. Collinear subdivision with non-dyadic interior split -> BidirectionalCurveEquivalence.
    let mut base_sub = IndexBuilder::new(3, 3, "rev-3");
    let sub_a = vec![
        base_sub.add_prim(ROOT_LAYER, "/World/Line", Some("BasisCurves")),
        base_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        base_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "curveVertexCounts",
            usize_array(&[2]),
        ),
        base_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [2.0, 0.0, 0.0]]),
        ),
    ];
    base_sub.add_instance("LINE-1", ROOT_LAYER, "/World/Line", sub_a);

    let mut target_sub = IndexBuilder::new(4, 4, "rev-4");
    let sub_b = vec![
        target_sub.add_prim(ROOT_LAYER, "/World/Line", Some("BasisCurves")),
        target_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        target_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "curveVertexCounts",
            usize_array(&[3]),
        ),
        target_sub.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [0.7, 0.0, 0.0], [2.0, 0.0, 0.0]]),
        ),
    ];
    target_sub.add_instance("LINE-1", ROOT_LAYER, "/World/Line", sub_b);

    let res_sub = compare_derived_indices(
        &base_sub.build(),
        &target_sub.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_sub.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_sub.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert!(matches!(
        res_sub.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::BidirectionalCurveEquivalence,
            max_observed_deviation_nanometers: 0,
        }
    ));

    // 3. Endpoint shift beyond tolerance -> Changed.
    let mut target_shifted = IndexBuilder::new(5, 5, "rev-5");
    let sub_c = vec![
        target_shifted.add_prim(ROOT_LAYER, "/World/Line", Some("BasisCurves")),
        target_shifted.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        target_shifted.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "curveVertexCounts",
            usize_array(&[2]),
        ),
        target_shifted.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [2.01, 0.0, 0.0]]),
        ),
    ];
    target_shifted.add_instance("LINE-1", ROOT_LAYER, "/World/Line", sub_c);

    let mut base_sub_2 = IndexBuilder::new(6, 6, "rev-6");
    let sub_a2 = vec![
        base_sub_2.add_prim(ROOT_LAYER, "/World/Line", Some("BasisCurves")),
        base_sub_2.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        base_sub_2.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "curveVertexCounts",
            usize_array(&[2]),
        ),
        base_sub_2.add_attr(
            ROOT_LAYER,
            "/World/Line",
            "points",
            flatten_points(&[[0.0, 0.0, 0.0], [2.0, 0.0, 0.0]]),
        ),
    ];
    base_sub_2.add_instance("LINE-1", ROOT_LAYER, "/World/Line", sub_a2);

    let res_shift = compare_derived_indices(
        &base_sub_2.build(),
        &target_shifted.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_shift.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_shift.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_shift.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));
}

// ---------------------------------------------------------------------------
// Category 10: Analytic primitives
// ---------------------------------------------------------------------------

#[test]
fn analytic_primitives_normalize_units_defaults_and_detect_axis_or_dimension_changes() {
    // 1. Cube: 200 cm in cm stage == 2 m in m stage -> CanonicalPrimitiveParameters.
    let mut base_cube = IndexBuilder::new(1, 1, "rev-1").with_stage_units(0.01, "Z");
    let cube_a = vec![
        base_cube.add_prim(ROOT_LAYER, "/World/Cube", Some("Cube")),
        base_cube.add_attr(
            ROOT_LAYER,
            "/World/Cube",
            "size",
            CanonicalValue::Real(200.0),
        ),
    ];
    base_cube.add_instance("PRIM-CUBE", ROOT_LAYER, "/World/Cube", cube_a);

    let mut target_cube = IndexBuilder::new(2, 2, "rev-2").with_stage_units(1.0, "Z");
    let cube_b = vec![
        target_cube.add_prim(ROOT_LAYER, "/World/Cube", Some("Cube")),
        target_cube.add_attr(ROOT_LAYER, "/World/Cube", "size", CanonicalValue::Real(2.0)),
    ];
    target_cube.add_instance("PRIM-CUBE", ROOT_LAYER, "/World/Cube", cube_b);

    let res_cube = compare_derived_indices(
        &base_cube.build(),
        &target_cube.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cube.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_cube.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert_eq!(
        res_cube.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalPrimitiveParameters,
            max_observed_deviation_nanometers: 0,
        }
    );

    // 2. Sphere: omitted default radius (1.0 m) vs explicit 1.00005 m (within 0.1 mm).
    let mut base_sphere = IndexBuilder::new(3, 3, "rev-3");
    let sph_a = vec![base_sphere.add_prim(ROOT_LAYER, "/World/Sphere", Some("Sphere"))];
    base_sphere.add_instance("PRIM-SPH", ROOT_LAYER, "/World/Sphere", sph_a);

    let mut target_sphere = IndexBuilder::new(4, 4, "rev-4");
    let sph_b = vec![
        target_sphere.add_prim(ROOT_LAYER, "/World/Sphere", Some("Sphere")),
        target_sphere.add_attr(
            ROOT_LAYER,
            "/World/Sphere",
            "radius",
            CanonicalValue::Real(1.00005),
        ),
    ];
    target_sphere.add_instance("PRIM-SPH", ROOT_LAYER, "/World/Sphere", sph_b);

    let res_sphere = compare_derived_indices(
        &base_sphere.build(),
        &target_sphere.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_sphere.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_sphere.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );

    // 3. Cylinder axis change Z -> Y -> Changed.
    let mut base_cyl = IndexBuilder::new(5, 5, "rev-5");
    let cyl_a = vec![
        base_cyl.add_prim(ROOT_LAYER, "/World/Cyl", Some("Cylinder")),
        base_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "axis",
            CanonicalValue::Text("Z".to_owned()),
        ),
        base_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "radius",
            CanonicalValue::Real(0.5),
        ),
        base_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "height",
            CanonicalValue::Real(3.0),
        ),
    ];
    base_cyl.add_instance("PRIM-CYL", ROOT_LAYER, "/World/Cyl", cyl_a);

    let mut target_cyl = IndexBuilder::new(6, 6, "rev-6");
    let cyl_b = vec![
        target_cyl.add_prim(ROOT_LAYER, "/World/Cyl", Some("Cylinder")),
        target_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "axis",
            CanonicalValue::Text("Y".to_owned()),
        ),
        target_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "radius",
            CanonicalValue::Real(0.5),
        ),
        target_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "height",
            CanonicalValue::Real(3.0),
        ),
    ];
    target_cyl.add_instance("PRIM-CYL", ROOT_LAYER, "/World/Cyl", cyl_b);

    let res_cyl = compare_derived_indices(
        &base_cyl.build(),
        &target_cyl.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cyl.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_cyl.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_cyl.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));

    // 4. Plane dimension change beyond tolerance -> Changed.
    let mut base_plane = IndexBuilder::new(7, 7, "rev-7");
    let plane_a = vec![
        base_plane.add_prim(ROOT_LAYER, "/World/Plane", Some("Plane")),
        base_plane.add_attr(
            ROOT_LAYER,
            "/World/Plane",
            "width",
            CanonicalValue::Real(2.0),
        ),
        base_plane.add_attr(
            ROOT_LAYER,
            "/World/Plane",
            "length",
            CanonicalValue::Real(4.0),
        ),
    ];
    base_plane.add_instance("PRIM-PLANE", ROOT_LAYER, "/World/Plane", plane_a);

    let mut target_plane = IndexBuilder::new(8, 8, "rev-8");
    let plane_b = vec![
        target_plane.add_prim(ROOT_LAYER, "/World/Plane", Some("Plane")),
        target_plane.add_attr(
            ROOT_LAYER,
            "/World/Plane",
            "width",
            CanonicalValue::Real(2.5),
        ),
        target_plane.add_attr(
            ROOT_LAYER,
            "/World/Plane",
            "length",
            CanonicalValue::Real(4.0),
        ),
    ];
    target_plane.add_instance("PRIM-PLANE", ROOT_LAYER, "/World/Plane", plane_b);

    let res_plane = compare_derived_indices(
        &base_plane.build(),
        &target_plane.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_plane.summary.geometry_proven_equivalent_count, 0);
    assert!(
        res_plane.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );
    assert!(matches!(
        res_plane.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed {
            observed_deviation_nanometers: Some(500_000_000),
            ..
        }
    ));
}

#[test]
fn omitted_basis_curves_type_defaults_to_cubic_and_fails_closed() {
    let pts = [
        [0.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [2.0, 1.0, 0.0],
        [3.0, 0.0, 0.0],
    ];

    // 1. Omitted type (OpenUSD fallback "cubic") vs explicit "linear" -> Changed.
    let mut base_omitted = IndexBuilder::new(1, 1, "rev-1");
    let owned_a = vec![
        base_omitted.add_prim(ROOT_LAYER, "/World/Spline", Some("BasisCurves")),
        base_omitted.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        base_omitted.add_attr(ROOT_LAYER, "/World/Spline", "points", flatten_points(&pts)),
    ];
    base_omitted.add_instance("CURVE-DEFAULT", ROOT_LAYER, "/World/Spline", owned_a);

    let mut target_linear = IndexBuilder::new(2, 2, "rev-2");
    let owned_b = vec![
        target_linear.add_prim(ROOT_LAYER, "/World/Spline", Some("BasisCurves")),
        target_linear.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "type",
            CanonicalValue::Text("linear".to_owned()),
        ),
        target_linear.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        target_linear.add_attr(ROOT_LAYER, "/World/Spline", "points", flatten_points(&pts)),
    ];
    target_linear.add_instance("CURVE-DEFAULT", ROOT_LAYER, "/World/Spline", owned_b);

    let res_type_change = compare_derived_indices(
        &base_omitted.build(),
        &target_linear.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_type_change.summary.geometry_proven_equivalent_count, 0);
    assert!(matches!(
        &res_type_change.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { reason, .. }
            if reason.contains("cubic") && reason.contains("linear")
    ));

    // 2. Omitted type on both sides with perturbed control points -> Uncertain + diagnostic.
    let mut base_cubic = IndexBuilder::new(3, 3, "rev-3");
    let owned_c = vec![
        base_cubic.add_prim(ROOT_LAYER, "/World/Spline", Some("BasisCurves")),
        base_cubic.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        base_cubic.add_attr(ROOT_LAYER, "/World/Spline", "points", flatten_points(&pts)),
    ];
    base_cubic.add_instance("CURVE-DEFAULT", ROOT_LAYER, "/World/Spline", owned_c);

    let perturbed = [
        [0.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [2.0, 1.0, 0.0],
        [3.0, 0.00001, 0.0],
    ];
    let mut target_cubic = IndexBuilder::new(4, 4, "rev-4");
    let owned_d = vec![
        target_cubic.add_prim(ROOT_LAYER, "/World/Spline", Some("BasisCurves")),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "curveVertexCounts",
            usize_array(&[4]),
        ),
        target_cubic.add_attr(
            ROOT_LAYER,
            "/World/Spline",
            "points",
            flatten_points(&perturbed),
        ),
    ];
    target_cubic.add_instance("CURVE-DEFAULT", ROOT_LAYER, "/World/Spline", owned_d);

    let res_cubic_unc = compare_derived_indices(
        &base_cubic.build(),
        &target_cubic.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cubic_unc.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(res_cubic_unc.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_cubic_unc.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));
    assert!(res_cubic_unc.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::GeometryEquivalenceUncertain { .. }
    )));
}

#[test]
fn active_subdivision_mesh_fails_closed_before_stage_three_canonical_faces() {
    let (pts_welded, counts, idx_welded) = unit_cube_geometry(1.0);

    // Unweld 8 shared vertices into 24 disconnected face vertices with identical coordinates.
    let mut pts_unwelded = Vec::with_capacity(24);
    let mut idx_unwelded = Vec::with_capacity(24);
    for (new_idx, &old_idx) in idx_welded.iter().enumerate() {
        pts_unwelded.push(pts_welded[old_idx]);
        idx_unwelded.push(new_idx);
    }

    // 1. catmullClark welded vs unwelded cube -> Uncertain (never ProvenEquivalent).
    let mut base_cc = IndexBuilder::new(1, 1, "rev-1");
    base_cc.add_mesh_instance(
        "SUBDIV-CUBE",
        "/World/Cube",
        &pts_welded,
        &counts,
        &idx_welded,
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );
    let mut target_cc_unwelded = IndexBuilder::new(2, 2, "rev-2");
    target_cc_unwelded.add_mesh_instance(
        "SUBDIV-CUBE",
        "/World/Cube",
        &pts_unwelded,
        &counts,
        &idx_unwelded,
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );
    let res_unweld = compare_derived_indices(
        &base_cc.build(),
        &target_cc_unwelded.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_unweld.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(res_unweld.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_unweld.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));

    // 2. catmullClark with permuted points/indices while cornerIndices stays [0] -> Uncertain.
    let perm = [5usize, 2, 7, 0, 6, 1, 4, 3];
    let mut inv_perm = [0usize; 8];
    for (new_i, &old_i) in perm.iter().enumerate() {
        inv_perm[old_i] = new_i;
    }
    let pts_perm: Vec<[f64; 3]> = perm.iter().map(|&old_i| pts_welded[old_i]).collect();
    let idx_perm: Vec<usize> = idx_welded.iter().map(|&old_i| inv_perm[old_i]).collect();

    let mut base_corner = IndexBuilder::new(3, 3, "rev-3");
    base_corner.add_mesh_instance(
        "SUBDIV-CORNER",
        "/World/Cube",
        &pts_welded,
        &counts,
        &idx_welded,
        &[
            (
                "subdivisionScheme",
                CanonicalValue::Text("catmullClark".to_owned()),
            ),
            ("cornerIndices", usize_array(&[0])),
            ("cornerSharpnesses", CanonicalValue::NumberArray(vec![10.0])),
        ],
    );
    let mut target_corner = IndexBuilder::new(4, 4, "rev-4");
    target_corner.add_mesh_instance(
        "SUBDIV-CORNER",
        "/World/Cube",
        &pts_perm,
        &counts,
        &idx_perm,
        &[
            (
                "subdivisionScheme",
                CanonicalValue::Text("catmullClark".to_owned()),
            ),
            ("cornerIndices", usize_array(&[0])),
            ("cornerSharpnesses", CanonicalValue::NumberArray(vec![10.0])),
        ],
    );
    let res_corner = compare_derived_indices(
        &base_corner.build(),
        &target_corner.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_corner.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(res_corner.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_corner.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));

    // 3. catmullClark deleting a face previously listed in holeIndices -> Uncertain.
    let mut base_hole = IndexBuilder::new(5, 5, "rev-5");
    base_hole.add_mesh_instance(
        "SUBDIV-HOLE",
        "/World/Cube",
        &pts_welded,
        &counts,
        &idx_welded,
        &[
            (
                "subdivisionScheme",
                CanonicalValue::Text("catmullClark".to_owned()),
            ),
            ("holeIndices", usize_array(&[5])),
        ],
    );
    let mut target_hole_deleted = IndexBuilder::new(6, 6, "rev-6");
    target_hole_deleted.add_mesh_instance(
        "SUBDIV-HOLE",
        "/World/Cube",
        &pts_welded,
        &counts[..5],
        &idx_welded[..20],
        &[(
            "subdivisionScheme",
            CanonicalValue::Text("catmullClark".to_owned()),
        )],
    );
    let res_hole = compare_derived_indices(
        &base_hole.build(),
        &target_hole_deleted.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_hole.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(res_hole.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_hole.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));

    // 4. Polygonal subdivisionScheme = "none" unwelded cube still proves Stage 3 equivalence.
    let mut base_poly = IndexBuilder::new(7, 7, "rev-7");
    base_poly.add_mesh_instance(
        "POLY-CUBE",
        "/World/Cube",
        &pts_welded,
        &counts,
        &idx_welded,
        &[("subdivisionScheme", CanonicalValue::Text("none".to_owned()))],
    );
    let mut target_poly = IndexBuilder::new(8, 8, "rev-8");
    target_poly.add_mesh_instance(
        "POLY-CUBE",
        "/World/Cube",
        &pts_unwelded,
        &counts,
        &idx_unwelded,
        &[("subdivisionScheme", CanonicalValue::Text("none".to_owned()))],
    );
    let res_poly = compare_derived_indices(
        &base_poly.build(),
        &target_poly.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_poly.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(
        res_poly.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
            max_observed_deviation_nanometers: 0,
        }
    );
}

#[test]
fn shared_engineering_type_geometry_participates_in_progressive_equivalence() {
    let type_key = {
        let scope = SourceDocumentScope::try_new("model:main").expect("valid scope");
        EngineeringEntityKey::try_new(scope, "revit", EngineeringRole::Type, "PANEL-TYPE-1")
            .expect("valid type key")
    };

    let build_type_index = |seed: u8,
                            mpu: f64,
                            points: &[[f64; 3]],
                            counts: &[usize],
                            indices: &[usize],
                            fire_rating: &str,
                            subdiv: Option<&str>| {
        let mut b = IndexBuilder::new(seed, seed, "rev").with_stage_units(mpu, "Z");
        let type_root = b.add_prim(ROOT_LAYER, "/Types/PanelType", Some("Xform"));
        let prop = b.add_attr(
            ROOT_LAYER,
            "/Types/PanelType",
            "customProperties:fireRating",
            CanonicalValue::Text(fire_rating.to_owned()),
        );
        let mesh_prim = b.add_prim(ROOT_LAYER, "/Types/PanelType/Body", Some("Mesh"));
        let pts_attr = b.add_attr(
            ROOT_LAYER,
            "/Types/PanelType/Body",
            "points",
            flatten_points(points),
        );
        let cnt_attr = b.add_attr(
            ROOT_LAYER,
            "/Types/PanelType/Body",
            "faceVertexCounts",
            usize_array(counts),
        );
        let idx_attr = b.add_attr(
            ROOT_LAYER,
            "/Types/PanelType/Body",
            "faceVertexIndices",
            usize_array(indices),
        );
        let mut owned = vec![type_root, prop, mesh_prim, pts_attr, cnt_attr, idx_attr];
        if let Some(scheme) = subdiv {
            owned.push(b.add_attr(
                ROOT_LAYER,
                "/Types/PanelType/Body",
                "subdivisionScheme",
                CanonicalValue::Text(scheme.to_owned()),
            ));
        }
        b.index.engineering_types.insert(
            type_key.clone(),
            EngineeringTypeRecord {
                key: type_key.clone(),
                type_name: Some("Panel Type 1".to_owned()),
                attribution: TypeAttributionStatus::VerifiedAuthoredTypePrim {
                    layer_id: ROOT_LAYER.to_owned(),
                    prim_path: "/Types/PanelType".to_owned(),
                },
                instance_keys: Vec::new(),
                owned_technical_specs: owned,
                signature: digest(seed),
            },
        );
        b.build()
    };

    let quad_m = [
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];
    let quad_cm = [
        [0.0, 0.0, 0.0],
        [100.0, 0.0, 0.0],
        [100.0, 100.0, 0.0],
        [0.0, 100.0, 0.0],
    ];
    let shifted_m = [
        [0.0, 0.0, 0.005],
        [1.0, 0.0, 0.005],
        [1.0, 1.0, 0.005],
        [0.0, 1.0, 0.005],
    ];

    // 1. Equivalent re-triangulation on shared EngineeringType -> Unchanged.
    let base = build_type_index(1, 1.0, &quad_m, &[4], &[0, 1, 2, 3], "60m", None);
    let retri = build_type_index(2, 1.0, &quad_m, &[3, 3], &[0, 1, 2, 0, 2, 3], "60m", None);
    let res_equiv = compare_derived_indices(&base, &retri, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_equiv.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(res_equiv.summary.types.modified, 0);
    assert_eq!(
        res_equiv.engineering_types[0].presence,
        ChangePresence::Unchanged
    );

    // 2. Equivalent re-triangulation + changed non-geometry property -> Type Modified.
    let mixed = build_type_index(3, 1.0, &quad_m, &[3, 3], &[0, 1, 2, 0, 2, 3], "90m", None);
    let res_mixed = compare_derived_indices(&base, &mixed, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_mixed.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(res_mixed.summary.types.modified, 1);
    assert!(
        res_mixed.engineering_types[0]
            .categories
            .contains(ChangeCategory::Type)
    );

    // 3. Real shift (5 mm > 0.1 mm) on shared EngineeringType -> Changed.
    let real_edit = build_type_index(4, 1.0, &shifted_m, &[4], &[0, 1, 2, 3], "60m", None);
    let res_real = compare_derived_indices(&base, &real_edit, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_real.summary.geometry_proven_equivalent_count, 0);
    assert_eq!(res_real.summary.types.modified, 1);
    assert!(matches!(
        res_real.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed { .. }
    ));

    // 4. Unit rescale (0.01 -> 1.0, 100 cm -> 1 m) on shared EngineeringType -> Unchanged.
    let base_cm = build_type_index(5, 0.01, &quad_cm, &[4], &[0, 1, 2, 3], "60m", None);
    let res_unit = compare_derived_indices(&base_cm, &base, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_unit.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(res_unit.summary.types.modified, 0);

    // 5. Active catmullClark re-triangulation on shared EngineeringType -> Uncertain + diagnostic.
    let base_cc = build_type_index(
        6,
        1.0,
        &quad_m,
        &[4],
        &[0, 1, 2, 3],
        "60m",
        Some("catmullClark"),
    );
    let retri_cc = build_type_index(
        7,
        1.0,
        &quad_m,
        &[3, 3],
        &[0, 1, 2, 0, 2, 3],
        "60m",
        Some("catmullClark"),
    );
    let res_cc = compare_derived_indices(&base_cc, &retri_cc, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_cc.summary.geometry_uncertain_count, 1);
    assert!(matches!(
        res_cc.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Uncertain { .. }
    ));
    assert!(res_cc.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::GeometryEquivalenceUncertain { .. }
    )));
}

#[test]
fn axial_primitives_use_exact_combined_surface_shift_metric() {
    // 1. Capsule: radius +80_000 nm AND height +80_000 nm -> pole moves 0.5*dh + dr = 120_000 nm > 100_000 nm.
    let mut base_cap = IndexBuilder::new(1, 1, "rev-1");
    let cap_a = vec![
        base_cap.add_prim(ROOT_LAYER, "/World/Cap", Some("Capsule")),
        base_cap.add_attr(
            ROOT_LAYER,
            "/World/Cap",
            "radius",
            CanonicalValue::Real(0.5),
        ),
        base_cap.add_attr(
            ROOT_LAYER,
            "/World/Cap",
            "height",
            CanonicalValue::Real(2.0),
        ),
    ];
    base_cap.add_instance("PRIM-CAP", ROOT_LAYER, "/World/Cap", cap_a);

    let mut target_cap = IndexBuilder::new(2, 2, "rev-2");
    let cap_b = vec![
        target_cap.add_prim(ROOT_LAYER, "/World/Cap", Some("Capsule")),
        target_cap.add_attr(
            ROOT_LAYER,
            "/World/Cap",
            "radius",
            CanonicalValue::Real(0.50008),
        ),
        target_cap.add_attr(
            ROOT_LAYER,
            "/World/Cap",
            "height",
            CanonicalValue::Real(2.00008),
        ),
    ];
    target_cap.add_instance("PRIM-CAP", ROOT_LAYER, "/World/Cap", cap_b);

    let res_cap = compare_derived_indices(
        &base_cap.build(),
        &target_cap.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cap.summary.geometry_proven_equivalent_count, 0);
    assert!(matches!(
        res_cap.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed {
            observed_deviation_nanometers: Some(dev),
            ..
        } if dev >= 119_000 && dev <= 121_000
    ));

    // 2. Cylinder: dr = 90_000 nm AND dh = 120_000 nm -> rim moves hypot(90_000, 60_000) ~= 108_167 nm > 100_000 nm.
    let mut base_cyl = IndexBuilder::new(3, 3, "rev-3");
    let cyl_a = vec![
        base_cyl.add_prim(ROOT_LAYER, "/World/Cyl", Some("Cylinder")),
        base_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "radius",
            CanonicalValue::Real(0.5),
        ),
        base_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "height",
            CanonicalValue::Real(2.0),
        ),
    ];
    base_cyl.add_instance("PRIM-CYL", ROOT_LAYER, "/World/Cyl", cyl_a);

    let mut target_cyl = IndexBuilder::new(4, 4, "rev-4");
    let cyl_b = vec![
        target_cyl.add_prim(ROOT_LAYER, "/World/Cyl", Some("Cylinder")),
        target_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "radius",
            CanonicalValue::Real(0.50009),
        ),
        target_cyl.add_attr(
            ROOT_LAYER,
            "/World/Cyl",
            "height",
            CanonicalValue::Real(2.00012),
        ),
    ];
    target_cyl.add_instance("PRIM-CYL", ROOT_LAYER, "/World/Cyl", cyl_b);

    let res_cyl = compare_derived_indices(
        &base_cyl.build(),
        &target_cyl.build(),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");
    assert_eq!(res_cyl.summary.geometry_proven_equivalent_count, 0);
    assert!(matches!(
        res_cyl.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::Changed {
            observed_deviation_nanometers: Some(dev),
            ..
        } if dev >= 108_000 && dev <= 109_000
    ));
}
