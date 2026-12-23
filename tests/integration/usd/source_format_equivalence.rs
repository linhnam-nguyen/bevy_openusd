//! Semantic equivalence checks for layered USDA and USDC sources.
//!
//! Consumes the shared qualification fixture builder and strict typed
//! validators in `source_format_qualification` to confirm that layered `.usda`
//! and `.usdc` scenes preserve authored opinions, composed hierarchy, metadata,
//! attributes, time samples, relationships, and export graphs while leaving
//! source bytes untouched and rejecting corrupt or mutated inputs.

mod source_format_qualification;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use openusd::sdf::{self, AbstractData, DataError, SpecType};
use openusd::usd::{InitialLoadSet, Stage};
use openusd::usda;
use openusd::usdc::{self, CrateData};
use openusd::vt::Value;
use source_format_qualification::{
    FixtureKind, FixtureLayerMapping, GEOMETRY_BASE_GRID_SIDE, GEOMETRY_BASE_MESH_COUNT,
    GEOMETRY_PAYLOAD_GRID_SIDE, GEOMETRY_PAYLOAD_MESH_COUNT, LayerFormat, QualifiedFixturePair,
    assert_layer_data_equivalence, assert_stage_equivalence, build_and_qualify_fixture,
    collect_prim_paths, export_stage_to_format, open_stage, qualify_exported_directory,
    qualify_layer_set_pair, verify_directory_digests,
};
use usd_semantic::SemanticConfig;

const EXPECTED_GEOMETRY_BASE_VERTICES: usize =
    GEOMETRY_BASE_MESH_COUNT * GEOMETRY_BASE_GRID_SIDE * GEOMETRY_BASE_GRID_SIDE;
const EXPECTED_GEOMETRY_BASE_FACES: usize =
    GEOMETRY_BASE_MESH_COUNT * (GEOMETRY_BASE_GRID_SIDE - 1) * (GEOMETRY_BASE_GRID_SIDE - 1);
const EXPECTED_GEOMETRY_PAYLOAD_VERTICES: usize =
    GEOMETRY_PAYLOAD_MESH_COUNT * GEOMETRY_PAYLOAD_GRID_SIDE * GEOMETRY_PAYLOAD_GRID_SIDE;
const EXPECTED_GEOMETRY_PAYLOAD_FACES: usize = GEOMETRY_PAYLOAD_MESH_COUNT
    * (GEOMETRY_PAYLOAD_GRID_SIDE - 1)
    * (GEOMETRY_PAYLOAD_GRID_SIDE - 1);

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create destination directory");
    for entry in fs::read_dir(src).expect("read source directory") {
        let entry = entry.expect("read directory entry");
        let file_type = entry.file_type().expect("read entry file type");
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

fn exercise_reads(fixture: &QualifiedFixturePair) {
    use openusd::sdf::AbstractData as _;

    let semantic_config = SemanticConfig::default();
    for (stem, _, _) in fixture.mapping.layer_pairs() {
        let (usda_path, usdc_path) = fixture.layer_pair(stem).expect("lookup layer pair");
        let usda_data = usda::read_file(&usda_path).expect("read usda layer");
        let _ = usda_data.spec_paths();
        let usdc_data = usdc::read_file(&usdc_path).expect("read usdc layer");
        let _ = usdc_data.spec_paths();
    }

    for load_set in [InitialLoadSet::LoadAll, InitialLoadSet::LoadNone] {
        for root in [fixture.usda_root(), fixture.usdc_root()] {
            let stage = open_stage(&root, load_set).expect("open stage for read check");
            let paths = collect_prim_paths(&stage).expect("collect prim paths");
            for path in paths {
                let _ = usd_semantic::extract_metadata(&stage, &path, &semantic_config)
                    .expect("extract semantic metadata");
                let prim = stage.prim(path).expect("lookup prim");
                for attr in prim.attributes().expect("list attributes") {
                    let _ = attr.get::<Value>().expect("read default value");
                    let _ = attr.time_samples().expect("read timeSamples");
                }
                for rel in prim.relationships().expect("list relationships") {
                    let _ = rel.targets().expect("read relationship targets");
                }
            }
        }
    }
}

#[test]
fn small_composed_usda_and_usdc_layers_are_semantically_equivalent() {
    let fixture =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");

    assert!(
        fixture.report.load_all.prim_count > fixture.report.load_none.prim_count,
        "LoadAll must compose more prims than LoadNone for small_composed"
    );
    assert!(
        fixture.report.load_all.total_vertex_count > fixture.report.load_none.total_vertex_count,
        "LoadAll must expose payload mesh vertices beyond LoadNone"
    );
    assert_eq!(fixture.report.load_all.mesh_count, 2);
    assert_eq!(fixture.report.load_none.mesh_count, 1);
    assert_eq!(fixture.report.load_all.total_vertex_count, 12);
    assert_eq!(fixture.report.load_none.total_vertex_count, 8);
    assert_eq!(fixture.report.load_all.total_face_count, 7);
    assert_eq!(fixture.report.load_none.total_face_count, 6);
    assert!(
        fixture.report.load_all.relationship_count >= 1,
        "expected composed authored relationship"
    );

    let usdc_stage =
        open_stage(&fixture.usdc_root(), InitialLoadSet::LoadAll).expect("open usdc stage");
    let detail_prim = usdc_stage
        .prim(sdf::Path::new("/World/DetailNode").expect("valid detail prim path"))
        .expect("detail prim exists");
    assert_eq!(
        detail_prim
            .variant_sets()
            .get("lod")
            .selection()
            .expect("read lod selection")
            .as_deref(),
        Some("high"),
        "expected composed lod variant selection to be preserved"
    );

    let world_prim = usdc_stage
        .prim(sdf::Path::new("/World").expect("valid world prim path"))
        .expect("world prim exists");
    assert_eq!(
        world_prim
            .relationship("bim:linkedAssembly")
            .targets()
            .expect("read linkedAssembly targets"),
        vec![sdf::Path::new("/World/Assembly").expect("valid target path")],
        "authored relationship target must compose identically through usdc"
    );

    let (semantic_info, properties) = usd_semantic::extract_metadata(
        &usdc_stage,
        &sdf::Path::new("/World/Assembly").expect("valid assembly path"),
        &SemanticConfig::default(),
    )
    .expect("extract assembly metadata");
    assert_eq!(
        semantic_info.display_name.as_deref(),
        Some("Main Frame"),
        "root layer ui:displayName must win over referenced layer"
    );
    assert!(
        properties
            .iter()
            .any(|property| property.name == "bim:category"),
        "referenced custom BIM properties must compose through usdc"
    );
}

#[test]
fn geometry_heavy_usda_and_usdc_layers_are_semantically_equivalent() {
    let fixture =
        build_and_qualify_fixture(FixtureKind::GeometryHeavy).expect("qualify geometry fixture");

    assert_eq!(
        fixture.report.load_none.mesh_count, GEOMETRY_BASE_MESH_COUNT,
        "LoadNone must expose the 16 base reference meshes"
    );
    assert_eq!(
        fixture.report.load_none.total_vertex_count, EXPECTED_GEOMETRY_BASE_VERTICES,
        "LoadNone vertex count must match the 16 base meshes"
    );
    assert_eq!(
        fixture.report.load_none.total_face_count, EXPECTED_GEOMETRY_BASE_FACES,
        "LoadNone face count must match the 16 base meshes"
    );

    assert_eq!(
        fixture.report.load_all.mesh_count,
        GEOMETRY_BASE_MESH_COUNT + GEOMETRY_PAYLOAD_MESH_COUNT,
        "LoadAll must expose both the 16 base meshes and 4 payload meshes"
    );
    assert_eq!(
        fixture.report.load_all.total_vertex_count,
        EXPECTED_GEOMETRY_BASE_VERTICES + EXPECTED_GEOMETRY_PAYLOAD_VERTICES,
        "LoadAll vertex count must include payload geometry"
    );
    assert_eq!(
        fixture.report.load_all.total_face_count,
        EXPECTED_GEOMETRY_BASE_FACES + EXPECTED_GEOMETRY_PAYLOAD_FACES,
        "LoadAll face count must include payload geometry"
    );
    assert!(
        fixture.report.load_all.prim_count > fixture.report.load_none.prim_count,
        "LoadAll must compose strictly more prims than LoadNone for geometry_heavy"
    );
}

#[test]
fn reading_usda_and_usdc_layers_does_not_mutate_source_bytes() {
    let small =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");
    let geometry =
        build_and_qualify_fixture(FixtureKind::GeometryHeavy).expect("qualify geometry fixture");

    exercise_reads(&small);
    exercise_reads(&geometry);

    verify_directory_digests(&small.usda_dir, &small.usda_digests)
        .expect("small usda source bytes unchanged");
    verify_directory_digests(&small.usdc_dir, &small.usdc_digests)
        .expect("small usdc source bytes unchanged");
    verify_directory_digests(&geometry.usda_dir, &geometry.usda_digests)
        .expect("geometry usda source bytes unchanged");
    verify_directory_digests(&geometry.usdc_dir, &geometry.usdc_digests)
        .expect("geometry usdc source bytes unchanged");
}

#[test]
fn corrupt_usdc_layer_fails_explicitly_without_panicking() {
    let fixture =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");
    let valid_usdc_bytes =
        fs::read(fixture.usdc_root()).expect("read valid generated usdc root layer");
    assert!(
        valid_usdc_bytes.len() > 64,
        "expected generated usdc root layer to be larger than header"
    );

    let mut bad_magic = valid_usdc_bytes.clone();
    bad_magic[0] ^= 0xff;
    bad_magic[4] ^= 0xff;

    let cases: [(&str, Vec<u8>); 4] = [
        ("truncated_header", valid_usdc_bytes[..4].to_vec()),
        ("truncated_body", valid_usdc_bytes[..48].to_vec()),
        ("corrupt_magic", bad_magic),
        ("garbage_bytes", b"not a valid usdc crate payload".to_vec()),
    ];

    let corrupt_dir = tempfile::tempdir().expect("create temporary corrupt crate directory");
    for (case_name, bytes) in cases {
        let crate_result = CrateData::open(bytes.clone(), true);
        assert!(
            crate_result.is_err(),
            "CrateData::open must reject corrupt case {case_name}"
        );

        let corrupt_path = corrupt_dir.path().join(format!("{case_name}.usdc"));
        fs::write(&corrupt_path, &bytes).expect("write corrupt usdc fixture");
        let path_str = corrupt_path
            .to_str()
            .expect("corrupt usdc path is valid UTF-8");
        let stage_result = Stage::open(path_str);
        assert!(
            stage_result.is_err(),
            "Stage::open must reject corrupt case {case_name}"
        );
    }
}

#[test]
fn equal_count_value_mutation_fails_typed_qualification() {
    let fixture =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");
    let mutated_dir = tempfile::tempdir().expect("create temporary mutated fixture directory");

    let mutated_coord_dir = mutated_dir.path().join("mutated_coord");
    copy_dir_recursive(&fixture.usda_dir, &mutated_coord_dir);
    let assembly_path = mutated_coord_dir.join("assembly.usda");
    let original_assembly = fs::read_to_string(&assembly_path).expect("read assembly.usda");
    let mutated_assembly = original_assembly.replacen("(4, 0.5, 0)", "(4, 0.75, 0)", 1);
    assert_ne!(
        original_assembly, mutated_assembly,
        "fixture must contain expected point coordinate"
    );
    fs::write(&assembly_path, mutated_assembly).expect("write mutated assembly.usda");

    assert!(
        qualify_layer_set_pair(
            "mutated_coord",
            &mutated_coord_dir,
            &fixture.usdc_dir,
            &fixture.mapping,
        )
        .is_err(),
        "coordinate value mutation with unchanged counts must fail layer qualification"
    );

    let usda_canonical = fixture
        .mapping
        .export_map(LayerFormat::Usda, LayerFormat::Usda);
    let usdc_canonical = fixture.mapping.usdc_to_usda().clone();
    assert!(
        assert_stage_equivalence(
            &mutated_coord_dir.join("root.usda"),
            &fixture.usdc_root(),
            InitialLoadSet::LoadAll,
            "mutated_coord_stage",
            &usda_canonical,
            &usdc_canonical,
        )
        .is_err(),
        "coordinate value mutation with unchanged counts must fail composed stage equivalence"
    );

    let mutated_meta_dir = mutated_dir.path().join("mutated_meta");
    copy_dir_recursive(&fixture.usda_dir, &mutated_meta_dir);
    let meta_assembly_path = mutated_meta_dir.join("assembly.usda");
    let mutated_meta = original_assembly.replacen("S355 Steel", "S356 Steel", 1);
    assert_ne!(
        original_assembly, mutated_meta,
        "fixture must contain expected material metadata string"
    );
    fs::write(&meta_assembly_path, mutated_meta).expect("write metadata-mutated assembly.usda");

    assert!(
        qualify_layer_set_pair(
            "mutated_meta",
            &mutated_meta_dir,
            &fixture.usdc_dir,
            &fixture.mapping,
        )
        .is_err(),
        "metadata value mutation with unchanged counts must fail layer qualification"
    );
    assert!(
        assert_stage_equivalence(
            &mutated_meta_dir.join("root.usda"),
            &fixture.usdc_root(),
            InitialLoadSet::LoadAll,
            "mutated_meta_stage",
            &usda_canonical,
            &usdc_canonical,
        )
        .is_err(),
        "metadata value mutation with unchanged counts must fail composed stage equivalence"
    );
}

#[test]
fn exported_usda_and_usdc_graphs_reopen_with_typed_equivalence() {
    for kind in [FixtureKind::SmallComposed, FixtureKind::GeometryHeavy] {
        let fixture = build_and_qualify_fixture(kind).expect("qualify fixture");
        let export_root = tempfile::tempdir().expect("create temporary export directory");
        let mapping = &fixture.mapping;
        let kind_name = kind.as_str();

        let usda_stage =
            open_stage(&fixture.usda_root(), InitialLoadSet::LoadAll).expect("open usda stage");
        let usdc_stage =
            open_stage(&fixture.usdc_root(), InitialLoadSet::LoadAll).expect("open usdc stage");

        let cases = [
            (
                "usda_to_usda",
                &usda_stage,
                LayerFormat::Usda,
                LayerFormat::Usda,
            ),
            (
                "usda_to_usdc",
                &usda_stage,
                LayerFormat::Usda,
                LayerFormat::Usdc,
            ),
            (
                "usdc_to_usda",
                &usdc_stage,
                LayerFormat::Usdc,
                LayerFormat::Usda,
            ),
            (
                "usdc_to_usdc",
                &usdc_stage,
                LayerFormat::Usdc,
                LayerFormat::Usdc,
            ),
        ];

        for (case_label, stage, src_format, dst_format) in cases {
            let target_dir = export_root.path().join(case_label);
            let exported_root = export_stage_to_format(
                stage,
                &mapping.export_map(src_format, dst_format),
                &target_dir,
                dst_format,
            )
            .unwrap_or_else(|err| panic!("export {kind_name} {case_label}: {err:#}"));
            assert!(
                exported_root.is_file(),
                "expected exported root layer for {kind_name} {case_label}"
            );

            let report = qualify_exported_directory(
                &format!("{kind_name}_{case_label}"),
                &fixture.usda_dir,
                &target_dir,
                dst_format,
                mapping,
            )
            .unwrap_or_else(|err| panic!("qualify exported {kind_name} {case_label}: {err:#}"));
            assert_eq!(
                report, fixture.report,
                "exported {kind_name} {case_label} report must match qualified fixture"
            );
        }

        verify_directory_digests(&fixture.usda_dir, &fixture.usda_digests)
            .expect("export must not mutate source usda directory");
        verify_directory_digests(&fixture.usdc_dir, &fixture.usdc_digests)
            .expect("export must not mutate source usdc directory");
    }

    let fixture =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");
    let export_root = tempfile::tempdir().expect("create negative export directory");
    let mapping = &fixture.mapping;
    let usda_stage =
        open_stage(&fixture.usda_root(), InitialLoadSet::LoadAll).expect("open usda stage");

    let unloaded_stage =
        open_stage(&fixture.usda_root(), InitialLoadSet::LoadNone).expect("open unloaded stage");
    let missing_layer_export = export_stage_to_format(
        &unloaded_stage,
        &mapping.export_map(LayerFormat::Usda, LayerFormat::Usdc),
        &export_root.path().join("incomplete_export"),
        LayerFormat::Usdc,
    );
    assert!(
        missing_layer_export.is_err(),
        "export must fail closed when a required mapped layer is not loaded"
    );

    let unmapped_mapping = FixtureLayerMapping::from_kind(FixtureKind::GeometryHeavy)
        .expect("build unrelated mapping");
    let mismatched_export = export_stage_to_format(
        &usda_stage,
        &unmapped_mapping.export_map(LayerFormat::Usda, LayerFormat::Usdc),
        &export_root.path().join("unmapped_export"),
        LayerFormat::Usdc,
    );
    assert!(
        mismatched_export.is_err(),
        "export must fail closed when mapping does not match stage layers"
    );
}

#[test]
fn unselected_variant_mutation_fails_authored_export_qualification() {
    let fixture =
        build_and_qualify_fixture(FixtureKind::SmallComposed).expect("qualify small fixture");
    let export_root = tempfile::tempdir().expect("create temporary export directory");
    let exported_dir = export_root.path().join("usda_export");
    let usda_stage =
        open_stage(&fixture.usda_root(), InitialLoadSet::LoadAll).expect("open usda stage");
    let exported_root = export_stage_to_format(
        &usda_stage,
        &fixture
            .mapping
            .export_map(LayerFormat::Usda, LayerFormat::Usda),
        &exported_dir,
        LayerFormat::Usda,
    )
    .expect("export usda stage to usda");

    let original_root = fs::read_to_string(&exported_root).expect("read exported root.usda");
    let mutated_root = original_root.replacen(
        "bim:detailTier = \"low\"",
        "bim:detailTier = \"low_mutated\"",
        1,
    );
    assert_ne!(
        original_root, mutated_root,
        "exported root.usda must contain unselected low variant opinion"
    );
    fs::write(&exported_root, mutated_root).expect("write mutated exported root.usda");

    let identity_map = fixture
        .mapping
        .export_map(LayerFormat::Usda, LayerFormat::Usda);
    assert_stage_equivalence(
        &fixture.usda_root(),
        &exported_root,
        InitialLoadSet::LoadAll,
        "unselected_variant_composed_only",
        &identity_map,
        &identity_map,
    )
    .expect("composed view with active high variant must remain unchanged");

    assert!(
        qualify_exported_directory(
            "unselected_variant_mutation",
            &fixture.usda_dir,
            &exported_dir,
            LayerFormat::Usda,
            &fixture.mapping,
        )
        .is_err(),
        "mutating an unselected variant opinion must fail authored export qualification"
    );
}

struct GhostFieldData {
    spec_path: sdf::Path,
    field_name: String,
}

impl AbstractData for GhostFieldData {
    fn has_spec(&self, path: &sdf::Path) -> bool {
        *path == self.spec_path
    }

    fn has_field(&self, path: &sdf::Path, field: &str) -> bool {
        *path == self.spec_path && field == self.field_name
    }

    fn spec_type(&self, path: &sdf::Path) -> Option<SpecType> {
        (*path == self.spec_path).then_some(SpecType::Prim)
    }

    fn try_field(
        &self,
        _path: &sdf::Path,
        _field: &str,
    ) -> Result<Option<Cow<'_, Value>>, DataError> {
        Ok(None)
    }

    fn list_fields(&self, path: &sdf::Path) -> Option<Vec<String>> {
        (*path == self.spec_path).then(|| vec![self.field_name.clone()])
    }

    fn spec_paths(&self) -> Vec<sdf::Path> {
        vec![self.spec_path.clone()]
    }

    fn create_spec(&mut self, _path: sdf::Path, _ty: SpecType) {}

    fn erase_spec(&mut self, _path: &sdf::Path) {}

    fn set_field(&mut self, _path: &sdf::Path, _field: &str, _value: Value) {}

    fn erase_field(&mut self, _path: &sdf::Path, _field: &str) {}
}

#[test]
fn listed_authored_field_decoding_to_none_fails_layer_equivalence() {
    let data = GhostFieldData {
        spec_path: sdf::Path::new("/World").expect("valid prim path"),
        field_name: "custom:ghostField".to_owned(),
    };
    let empty_map = BTreeMap::new();
    let err = assert_layer_data_equivalence("ghost_field", &data, &data, &empty_map, &empty_map)
        .expect_err("listed authored field decoding to None on both layers must fail");
    let message = format!("{err:#}");
    assert!(
        message.contains("custom:ghostField") && message.contains("None"),
        "unexpected error message: {message}"
    );
}
