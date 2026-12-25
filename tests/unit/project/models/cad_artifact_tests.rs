use super::*;
use crate::project::assets::closure::materialize_canonical_source_closure;

#[test]
fn rejects_fake_usdc_and_unexpected_output() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("model.usdc");
    fs::write(&root, b"not a USD crate").unwrap();
    assert!(validate_output(&root, directory.path(), 1024).is_err());
    fs::write(&root, b"PXR-USDCinvalid").unwrap();
    assert!(validate_output(&root, directory.path(), 1024).is_err());
}

#[test]
fn canonicalization_preserves_authored_root() {
    let workspace = tempfile::tempdir().unwrap();
    let source = workspace.path().join("original.usda");
    fs::write(&source, b"#usda 1.0\n( defaultPrim = \"Assembly\" )\ndef Xform \"Assembly\" {\n def Xform \"Child\" {}\n}\n").unwrap();
    let destination = workspace.path().join("canonical");
    let name = materialize_canonical_source_closure(&source, &destination).unwrap();
    assert_eq!(name, "original.usda");
    let root = destination.join(name);
    let authored = fs::read_to_string(&root).unwrap();
    assert!(authored.contains("Assembly") && authored.contains("Child"));
    let cancel = Cancellation::fresh();
    assert!(canonical_fingerprint(&root, 1_000_000, &cancel).is_ok());
}

fn export_crate(directory: &Path, name: &str, content: &str) -> PathBuf {
    let source = directory.join(format!("{name}.usda"));
    let destination = directory.join(format!("{name}.usdc"));
    fs::write(&source, content).unwrap();
    let stage = openusd::usd::Stage::builder()
        .load(openusd::usd::InitialLoadSet::LoadNone)
        .open(source.to_str().unwrap())
        .unwrap();
    stage
        .root_layer()
        .export(destination.to_str().unwrap())
        .unwrap();
    drop(stage);
    fs::remove_file(source).unwrap();
    destination
}

#[test]
fn canonicalizes_binary_clip_template_and_preserves_timing() {
    let workspace = tempfile::tempdir().unwrap();
    let output = workspace.path().join("output");
    fs::create_dir(&output).unwrap();
    for frame in 1..=2 {
        export_crate(
            &output,
            &format!("clip.{frame}"),
            &format!("#usda 1.0\ndef Xform \"Model\" {{ float size = {frame} }}\n"),
        );
    }
    let source = export_crate(
        &output,
        "model",
        "#usda 1.0\n( defaultPrim = \"Model\" )\ndef Xform \"Model\" ( clips = { dictionary default = { asset templateAssetPath = @./clip.#.usdc@ double templateStartTime = 1 double templateEndTime = 2 double templateStride = 1 string primPath = \"/Model\" } } ) {}\n",
    );
    let destination = workspace.path().join("canonical");
    let name = materialize_canonical_source_closure(&source, &destination).unwrap();
    let root = destination.join(name);
    let text = fs::read_to_string(&root).unwrap();
    assert!(text.contains("clip.#.usda"));
    assert!(
        text.contains("templateStartTime")
            && text.contains("templateEndTime")
            && text.contains("templateStride")
    );
    assert!(destination.join("clip.1.usda").is_file());
    assert!(destination.join("clip.2.usda").is_file());
    assert!(canonical_fingerprint(&root, 1_000_000, &Cancellation::fresh()).is_ok());
}

#[test]
fn binary_reference_layers_follow_canonical_mapping() {
    let workspace = tempfile::tempdir().unwrap();
    let output = workspace.path().join("output");
    fs::create_dir(&output).unwrap();
    export_crate(
        &output,
        "child",
        "#usda 1.0\n( defaultPrim = \"Child\" )\ndef Xform \"Child\" {}\n",
    );
    let source = export_crate(
        &output,
        "model",
        "#usda 1.0\n( defaultPrim = \"Model\" )\ndef Xform \"Model\" ( prepend references = @./child.usdc@</Child> ) {}\n",
    );
    let destination = workspace.path().join("canonical");
    let name = materialize_canonical_source_closure(&source, &destination).unwrap();
    assert!(
        fs::read_to_string(destination.join(name))
            .unwrap()
            .contains("child.usda")
    );
    assert!(destination.join("child.usda").is_file());
}

fn audit_fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/usd_semantic/tests/fixtures/source_export_audit")
        .join(name)
}

#[test]
fn cad_candidate_enrichment_handles_binary_hoops_output_provenance_conflicts_and_frozen_registry() {
    let workspace = tempfile::tempdir().unwrap();
    let output = workspace.path().join("output");
    fs::create_dir(&output).unwrap();

    let hoops_text = fs::read_to_string(audit_fixture_path("revit_hoops_cad_sample.usda")).unwrap();
    let binary_source = export_crate(&output, "model", &hoops_text);
    let canonical = workspace.path().join("canonical");
    let root_name = materialize_canonical_source_closure(&binary_source, &canonical).unwrap();
    let root = canonical.join(&root_name);

    let builtin_profiles = usd_semantic::ProfileRegistry::load_builtin().unwrap();
    let provenance = enrich_canonical_candidate(
        &canonical,
        &root,
        "cad:abcdef0123456789",
        Some("rvt"),
        &builtin_profiles,
    )
    .unwrap()
    .expect("HOOPS CAD candidate must match revit_hoops_cad profile");

    assert_eq!(provenance.profile_id, "revit_hoops_cad");
    assert_eq!(provenance.profile_version, "1.0.0");
    assert_eq!(provenance.profile_hash.len(), 64);
    assert!(
        provenance
            .profile_hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    let recipe_hash = provenance
        .normalization_recipe_hash
        .as_deref()
        .expect("CAD enrichment must record normalization_recipe_hash");
    assert_eq!(recipe_hash.len(), 64);
    assert!(
        recipe_hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_eq!(provenance.source_system, "revit");
    assert_eq!(provenance.enriched_instance_count, 8);
    assert_eq!(provenance.derived_type_count, 6);

    let canonical_hash = canonical_fingerprint(&root, 10_000_000, &Cancellation::fresh()).unwrap();
    let cad_provenance_with_profile = CadProvenance {
        source_format: "rvt".to_owned(),
        source_filename: "sample.rvt".to_owned(),
        converter_output_blake3: "11".repeat(32),
        published_closure_blake3: None,
        source_blake3: "22".repeat(32),
        converter: "usd-convert-cad",
        converter_version: "0.4.0".to_owned(),
        options: vec![],
        canonical_closure_blake3: canonical_hash.clone(),
        imported_at_unix_seconds: 1_700_000_000,
        baseline_recoverability: "unavailable",
        engineering_profile: Some(provenance.clone()),
    };
    assert_eq!(
        cad_provenance_with_profile.engineering_profile(),
        Some(&provenance)
    );
    let serialized_with = serde_json::to_value(&cad_provenance_with_profile).unwrap();
    assert_eq!(
        serialized_with["engineering_profile"]["profile_id"],
        "revit_hoops_cad"
    );
    assert_eq!(
        serialized_with["engineering_profile"]["enriched_instance_count"],
        8
    );
    assert_eq!(
        serialized_with["engineering_profile"]["normalization_recipe_hash"],
        recipe_hash
    );

    let cad_provenance_without_profile = CadProvenance {
        engineering_profile: None,
        ..cad_provenance_with_profile
    };
    let serialized_without = serde_json::to_value(&cad_provenance_without_profile).unwrap();
    assert!(serialized_without.get("engineering_profile").is_none());

    // Duplicate IDs fail closed without mutating the canonical .usda file on disk.
    let conflict_output = workspace.path().join("conflict_output");
    fs::create_dir(&conflict_output).unwrap();
    let conflict_raw =
        fs::read_to_string(audit_fixture_path("revit_duplicate_id_conflict.usda")).unwrap();
    let conflict_with_creator = conflict_raw.replacen(
        "(\n",
        "(\n    customLayerData = {\n        string creator = \"hoops_cad_converter 11.3.0+synthetic\"\n    }\n",
        1,
    );
    let conflict_binary = export_crate(&conflict_output, "conflict", &conflict_with_creator);
    let conflict_canonical = workspace.path().join("conflict_canonical");
    let conflict_name =
        materialize_canonical_source_closure(&conflict_binary, &conflict_canonical).unwrap();
    let conflict_root = conflict_canonical.join(conflict_name);
    let conflict_before = fs::read(&conflict_root).unwrap();
    assert!(
        enrich_canonical_candidate(
            &conflict_canonical,
            &conflict_root,
            "cad:conflict-hash",
            Some("rvt"),
            &builtin_profiles,
        )
        .is_err()
    );
    assert_eq!(fs::read(&conflict_root).unwrap(), conflict_before);

    // Mid-job profile mutation on disk must not affect an already-frozen ProfileRegistry.
    let profile_dir = tempfile::tempdir().unwrap();
    let profile_file = profile_dir.path().join("revit_hoops_cad.json");
    let builtin_json = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("import_profiles/revit_hoops_cad.json"),
    )
    .unwrap();
    fs::write(&profile_file, &builtin_json).unwrap();
    let frozen_registry =
        usd_semantic::ProfileRegistry::load_from_directory(profile_dir.path()).unwrap();

    let updated_json = builtin_json.replacen("\"1.0.0\"", "\"2.0.0\"", 1);
    fs::write(&profile_file, updated_json).unwrap();

    let frozen_canonical = workspace.path().join("frozen_canonical");
    let frozen_name =
        materialize_canonical_source_closure(&binary_source, &frozen_canonical).unwrap();
    let frozen_root = frozen_canonical.join(frozen_name);
    let frozen_provenance = enrich_canonical_candidate(
        &frozen_canonical,
        &frozen_root,
        "cad:frozen-job",
        Some("rvt"),
        &frozen_registry,
    )
    .unwrap()
    .expect("frozen registry must match HOOPS CAD candidate");
    assert_eq!(frozen_provenance.profile_version, "1.0.0");
    assert_eq!(frozen_provenance.profile_hash, provenance.profile_hash);

    let reloaded_registry =
        usd_semantic::ProfileRegistry::load_from_directory(profile_dir.path()).unwrap();
    let next_canonical = workspace.path().join("next_canonical");
    let next_name = materialize_canonical_source_closure(&binary_source, &next_canonical).unwrap();
    let next_root = next_canonical.join(next_name);
    let next_provenance = enrich_canonical_candidate(
        &next_canonical,
        &next_root,
        "cad:next-job",
        Some("rvt"),
        &reloaded_registry,
    )
    .unwrap()
    .expect("reloaded registry must match HOOPS CAD candidate");
    assert_eq!(next_provenance.profile_version, "2.0.0");
    assert_ne!(next_provenance.profile_hash, frozen_provenance.profile_hash);
}

#[test]
fn strict_cad_canonical_materialization_rejects_unresolved_optional_render_assets() {
    let workspace = tempfile::tempdir().unwrap();
    let output = workspace.path().join("output");
    fs::create_dir(&output).unwrap();
    let source = export_crate(
        &output,
        "model",
        r#"#usda 1.0
(
    defaultPrim = "Model"
)
def Xform "Model"
{
    def Material "Mat"
    {
        def Shader "Tex"
        {
            asset inputs:file = @MissingTexture.png@
        }
    }
}
"#,
    );
    let destination = workspace.path().join("canonical");
    let err = materialize_canonical_source_closure_checked(&source, &destination, &mut || Ok(()))
        .expect_err("strict CAD materialization must reject unresolved optional render assets");
    assert!(
        format!("{err:#}").contains("unresolved CAD assets"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn cad_candidate_enrichment_skips_when_profile_disables_engineering_identity_capability() {
    let workspace = tempfile::tempdir().unwrap();
    let output = workspace.path().join("output");
    fs::create_dir(&output).unwrap();
    let hoops_text = fs::read_to_string(audit_fixture_path("revit_hoops_cad_sample.usda")).unwrap();
    let binary_source = export_crate(&output, "model", &hoops_text);
    let canonical = workspace.path().join("canonical");
    let root_name = materialize_canonical_source_closure(&binary_source, &canonical).unwrap();
    let root = canonical.join(root_name);
    let bytes_before = fs::read(&root).unwrap();

    let profile_dir = tempfile::tempdir().unwrap();
    let builtin_json = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("import_profiles/revit_hoops_cad.json"),
    )
    .unwrap();
    let disabled_json = builtin_json.replacen(
        "\"engineering_identity\": true",
        "\"engineering_identity\": false",
        1,
    );
    fs::write(
        profile_dir.path().join("revit_hoops_cad.json"),
        disabled_json,
    )
    .unwrap();
    let registry = usd_semantic::ProfileRegistry::load_from_directory(profile_dir.path()).unwrap();

    let outcome = enrich_canonical_candidate(
        &canonical,
        &root,
        "cad:disabled-capability",
        Some("rvt"),
        &registry,
    )
    .unwrap();
    assert_eq!(outcome, None);
    assert_eq!(fs::read(&root).unwrap(), bytes_before);
}

#[test]
fn cad_candidate_enrichment_converges_permuted_usdc_exports_to_identical_canonical_hash() {
    let workspace = tempfile::tempdir().unwrap();
    let out_a = workspace.path().join("output_a");
    let out_b = workspace.path().join("output_b");
    fs::create_dir(&out_a).unwrap();
    fs::create_dir(&out_b).unwrap();

    let usdc_a = export_crate(
        &out_a,
        "model",
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Assembly"
)

def Xform "Assembly" (
    kind = "assembly"
)
{
    def Xform "Wall_Z" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "cad-conv-0002"
        def Mesh "Mesh_Top" { int[] faceVertexCounts = [3] int[] faceVertexIndices = [0, 1, 2] point3f[] points = [(0,0,1),(1,0,1),(1,1,1)] }
        def Mesh "Mesh_Base" { int[] faceVertexCounts = [3] int[] faceVertexIndices = [0, 1, 2] point3f[] points = [(0,0,0),(1,0,0),(1,1,0)] }
    }

    def Xform "Wall_A" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "cad-conv-0001"
    }
}
"#,
    );

    let usdc_b = export_crate(
        &out_b,
        "model",
        r#"#usda 1.0
(
    customLayerData = {
        string creator = "hoops_cad_converter 11.3.0+synthetic"
    }
    defaultPrim = "Assembly"
)

def Xform "Assembly" (
    kind = "assembly"
)
{
    def Xform "Wall_A" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "cad-conv-0001"
    }

    def Xform "Wall_Z" (
        kind = "component"
    )
    {
        custom string omni:hoops:metadata:UNIQUE_ID = "cad-conv-0002"
        def Mesh "Mesh_Base" { int[] faceVertexCounts = [3] int[] faceVertexIndices = [0, 1, 2] point3f[] points = [(0,0,0),(1,0,0),(1,1,0)] }
        def Mesh "Mesh_Top" { int[] faceVertexCounts = [3] int[] faceVertexIndices = [0, 1, 2] point3f[] points = [(0,0,1),(1,0,1),(1,1,1)] }
    }
}
"#,
    );

    let canonical_a = workspace.path().join("canonical_a");
    let canonical_b = workspace.path().join("canonical_b");
    let root_a =
        canonical_a.join(materialize_canonical_source_closure(&usdc_a, &canonical_a).unwrap());
    let root_b =
        canonical_b.join(materialize_canonical_source_closure(&usdc_b, &canonical_b).unwrap());

    let profiles = usd_semantic::ProfileRegistry::load_builtin().unwrap();
    let prov_a = enrich_canonical_candidate(
        &canonical_a,
        &root_a,
        "cad:shared-source-hash",
        Some("rvt"),
        &profiles,
    )
    .unwrap()
    .expect("candidate A must enrich");
    let prov_b = enrich_canonical_candidate(
        &canonical_b,
        &root_b,
        "cad:shared-source-hash",
        Some("rvt"),
        &profiles,
    )
    .unwrap()
    .expect("candidate B must enrich");

    assert_eq!(prov_a, prov_b);
    assert_eq!(
        fs::read(&root_a).unwrap(),
        fs::read(&root_b).unwrap(),
        "permuted converter .usdc outputs must converge to byte-identical canonical .usda"
    );

    let hash_a = canonical_fingerprint(&root_a, 10_000_000, &Cancellation::fresh()).unwrap();
    let hash_b = canonical_fingerprint(&root_b, 10_000_000, &Cancellation::fresh()).unwrap();
    assert_eq!(
        hash_a, hash_b,
        "permuted converter .usdc outputs must converge to identical canonical_closure_blake3"
    );
}
