use std::fs;
use std::io::Read;

use openusd::sdf::AbstractData;
use openusd::vt::Value;

use super::super::LiveStage;
use super::super::binary_backing::{
    BINARY_BACKING_RECIPE_ID, DEFAULT_MAX_BINARY_LAYER_BYTES, LAYER_MIRROR_CONTEXT_ID,
    QualifiedBinaryBacking, layer_mirror_key, normalize_binary_backing_key,
    verify_authored_layer_equivalence,
};
use super::*;

#[test]
fn persisted_source_fingerprint_rejects_changed_dependency() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let dependency = directory.path().join("child.usda");
    fs::write(&root, b"#usda 1.0\n(\n subLayers = [@./child.usda@]\n)\n")?;
    fs::write(&dependency, b"#usda 1.0\ndef Xform \"Child\" {}\n")?;
    let (_, visual) = VisualStage::open_pair(&root)?;
    let proof = visual.source_proof()?.fingerprint();
    let encoded = serde_json::to_vec(&proof)?;
    let decoded: SourceFingerprint = serde_json::from_slice(&encoded)?;
    decoded.validate_current(&root)?;
    fs::write(&dependency, b"#usda 1.0\ndef Xform \"Other\" {}\n")?;
    assert!(decoded.validate_current(&root).is_err());
    Ok(())
}

#[test]
fn sealed_document_keeps_open_time_assets_and_replays_without_source_files() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let layer = directory.path().join("child.usda");
    let texture = directory.path().join("albedo.bin");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
    subLayers = [@./child.usda@]
)
def Xform "World" {
    asset userProperties:albedo = @./albedo.bin@
}
"#;
    let layer_bytes = b"#usda 1.0\ndef Xform \"Child\" {}\n";
    let texture_bytes = b"first-texture-revision";
    fs::write(&root, root_bytes)?;
    fs::write(&layer, layer_bytes)?;
    fs::write(&texture, texture_bytes)?;

    let (canonical, visual) = VisualStage::open_pair(&root).context("open document pair")?;
    assert!(canonical.prim(openusd::sdf::path("/World")?).is_ok());
    // Native all_dependencies must have prefetched even a lazily consumed
    // renderer asset before either context is made available to callers.
    let texture_path = fs::canonicalize(&texture)?;
    assert!(visual.source.borrow().contains_key(&texture_path));
    let texture_reader = visual.texture_source((1, 0));
    let resolver = SnapshotResolver {
        filesystem: DefaultResolver::new(),
        source: visual.source.clone(),
        bindings: visual.bindings.clone(),
        revisions: HashMap::new(),
        binary_backing: None,
        binary_admission: None,
        sealed: true,
    };
    let resolved = resolver.resolve(texture_path.to_str().unwrap()).unwrap();
    let mut captured = Vec::new();
    std::io::Cursor::new(resolver.open_asset(&resolved)?.into_buffer()?)
        .read_to_end(&mut captured)?;
    assert_eq!(captured, texture_bytes);
    assert_eq!(
        texture_reader
            .read(texture_path.to_str().unwrap())
            .as_deref(),
        Some(texture_bytes.as_slice())
    );

    // A later in-place modification cannot be admitted into either context.
    fs::write(&texture, b"second-texture-revision")?;
    captured.clear();
    std::io::Cursor::new(resolver.open_asset(&resolved)?.into_buffer()?)
        .read_to_end(&mut captured)?;
    assert_eq!(captured, texture_bytes);
    assert_eq!(
        texture_reader
            .read(texture_path.to_str().unwrap())
            .as_deref(),
        Some(texture_bytes.as_slice())
    );
    let late = directory.path().join("added-after-open.bin");
    fs::write(&late, b"not-in-open-time-closure")?;
    assert!(resolver.resolve(late.to_str().unwrap()).is_none());
    assert!(texture_reader.read(late.to_str().unwrap()).is_none());

    // The same sealed resolver supports materialized history even after all
    // original source files are physically removed. No filesystem fallback.
    let root_path = fs::canonicalize(&root)?;
    let layer_path = fs::canonicalize(&layer)?;
    fs::remove_file(&root)?;
    fs::remove_file(&layer)?;
    fs::remove_file(&texture)?;
    let retained = open_retained(
        &root_path,
        [
            (root_path.clone(), root_bytes.to_vec()),
            (layer_path, layer_bytes.to_vec()),
            (texture_path, texture_bytes.to_vec()),
        ],
    )
    .context("compose removed sources from retained bytes")?;
    assert!(retained.prim(openusd::sdf::path("/World")?).is_ok());
    assert!(retained.prim(openusd::sdf::path("/Child")?).is_ok());
    Ok(())
}

#[test]
fn frozen_binding_table_rejects_conflicting_resolution() -> Result<()> {
    let mut bindings = SourceBindings::default();
    assert!(bindings.observe("alias.bin", Path::new("first.bin")));
    let first = bindings.identity_bytes()?;
    assert_eq!(
        bindings.resolve(Path::new("alias.bin")),
        Some(&PathBuf::from("first.bin"))
    );
    assert!(!bindings.observe("alias.bin", Path::new("second.bin")));
    assert!(bindings.identity_bytes().is_err());
    assert_eq!(
        bindings.resolve(Path::new("alias.bin")),
        Some(&PathBuf::from("first.bin"))
    );
    let mut changed = SourceBindings::default();
    assert!(changed.observe("alias.bin", Path::new("second.bin")));
    assert_ne!(first, changed.identity_bytes()?);
    Ok(())
}

#[test]
fn frozen_component_bindings_resolve_mixed_short_and_long_spellings() {
    let mut bindings = SourceBindings::default();
    let full = PathBuf::from("LongParent")
        .join("LongChild")
        .join("texture.bin");
    assert!(bindings.insert_file(&full, &full));
    bindings
        .short_prefixes
        .insert(PathBuf::from("LONGPA~1"), PathBuf::from("LongParent"));
    bindings.short_prefixes.insert(
        PathBuf::from("LongParent").join("LONGCH~1"),
        PathBuf::from("LongParent").join("LongChild"),
    );
    for spelling in [
        PathBuf::from("LONGPA~1")
            .join("LongChild")
            .join("texture.bin"),
        PathBuf::from("LongParent")
            .join("LONGCH~1")
            .join("texture.bin"),
        PathBuf::from("LONGPA~1")
            .join("LONGCH~1")
            .join("texture.bin"),
    ] {
        assert_eq!(bindings.resolve(&spelling), Some(&full));
    }
    assert!(
        bindings
            .resolve(Path::new("unknown/../LongParent/LongChild/texture.bin"))
            .is_none()
    );
}

#[cfg(any(unix, windows))]
fn create_asset_directory_alias(target: &Path, alias: &Path) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, alias)?;
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(alias)
            .arg(target)
            .status()?
            .success(),
        "create test directory junction"
    );
    Ok(())
}

#[cfg(any(unix, windows))]
fn remove_asset_directory_alias(alias: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::remove_file(alias)?;
    #[cfg(windows)]
    fs::remove_dir(alias)?;
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn sealed_texture_alias_cannot_select_another_captured_resource_after_retargeting() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root_dir = directory.path();
    let root = root_dir.join("root.usda");
    let a = root_dir.join("source_a");
    let b = root_dir.join("source_b");
    let alias = root_dir.join("asset_alias");
    fs::create_dir(&a)?;
    fs::create_dir(&b)?;
    fs::write(a.join("texture.bin"), b"captured A")?;
    fs::write(b.join("texture.bin"), b"captured B")?;
    fs::write(
        &root,
        br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    asset userProperties:alias = @./asset_alias/texture.bin@
    asset userProperties:first = @./source_a/texture.bin@
    asset userProperties:second = @./source_b/texture.bin@
}
"#,
    )?;
    create_asset_directory_alias(&a, &alias)?;
    let (_, original) = VisualStage::open_pair(&root)?;
    let reader = original.texture_source((1, 0));
    let alias_texture = fs::canonicalize(root_dir)?
        .join("asset_alias")
        .join("texture.bin");
    let spelling = alias_texture.to_str().context("test alias UTF-8")?;
    let first = original.opened_resolver_bindings()?;
    let proof = original.source_proof()?;
    proof.validate_current(&root)?;
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured A".as_slice())
    );
    assert!(
        original
            .source
            .borrow()
            .contains_key(&fs::canonicalize(b.join("texture.bin"))?)
    );

    // The old resolver must continue selecting A even though B is both a
    // captured source and the alias's current physical destination.
    remove_asset_directory_alias(&alias)?;
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured A".as_slice())
    );
    create_asset_directory_alias(&b, &alias)?;
    assert!(
        proof.validate_current(&root).is_err(),
        "retargeting changes the current binding even when both destinations have retained bytes"
    );
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured A".as_slice())
    );
    let (_, changed) = VisualStage::open_pair(&root)?;
    assert_eq!(
        changed.texture_source((2, 0)).read(spelling).as_deref(),
        Some(b"captured B".as_slice())
    );
    assert_ne!(first, changed.opened_resolver_bindings()?);
    remove_asset_directory_alias(&alias)?;
    create_asset_directory_alias(&a, &alias)?;
    proof.validate_current(&root)?;
    let (_, restored) = VisualStage::open_pair(&root)?;
    assert_eq!(first, restored.opened_resolver_bindings()?);
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured A".as_slice())
    );
    remove_asset_directory_alias(&alias)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn real_windows_short_name_lookup_survives_source_removal() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("long_document_name.usda");
    let texture = directory.path().join("long_texture_name.bin");
    fs::write(&root, b"#usda 1.0\ndef Xform \"World\" {\n asset userProperties:albedo = @./long_texture_name.bin@\n}\n")?;
    fs::write(&texture, b"captured short name texture")?;
    let (_, visual) = VisualStage::open_pair(&root)?;
    let canonical = fs::canonicalize(&texture)?;
    let plain = binding_key(&canonical);
    let short = visual
        .bindings
        .borrow()
        .short_prefixes
        .iter()
        .find_map(|(alias, prefix)| {
            plain.strip_prefix(prefix).ok().map(|suffix| {
                if suffix.as_os_str().is_empty() {
                    alias.clone()
                } else {
                    alias.join(suffix)
                }
            })
        });
    let Some(short) = short else {
        // 8.3 names may be disabled on this volume; the pure component test
        // still checks the invariant. The supported NTFS fixture must be run
        // on a volume with short names to qualify the OS-specific branch.
        eprintln!("8.3 short names unavailable on test volume");
        return Ok(());
    };
    assert_eq!(fs::canonicalize(&short)?, canonical);
    let spelling = short.to_str().context("test short name UTF-8")?;
    let reader = visual.texture_source((1, 0));
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured short name texture".as_slice())
    );
    fs::remove_file(&texture)?;
    assert_eq!(
        reader.read(spelling).as_deref(),
        Some(b"captured short name texture".as_slice())
    );
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn private_immutable_backing_preserves_captured_bytes() -> Result<()> {
    let input = SharedBuffer::new(b"immutable USD test payload".to_vec());
    let mapped = super::super::sealed_source::mapped_copy(&input)
        .context("native immutable backing must map on the supported test filesystem")?;
    assert!(mapped.is_mapping());
    assert_eq!(mapped.as_ref(), input.as_ref());
    let again = super::super::sealed_source::mapped_copy(&input).context("reuse sealed backing")?;
    assert!(again.is_mapping());
    assert_eq!(again.as_ref(), input.as_ref());
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn project_document_maps_eligible_dependency_and_keeps_authoring_paths_owned() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let dependency = directory.path().join("model.usdc");
    let authored = Stage::builder().in_memory("captured-layer.usda")?;
    authored.define_prim("/Captured")?.set_type_name("Xform")?;
    authored
        .root_layer()
        .export(dependency.to_str().context("dependency path")?)?;
    fs::write(&root, b"#usda 1.0\n(\n subLayers = [@./model.usdc@]\n)\n")?;

    let (canonical, visual) = VisualStage::open_project_pair(&root, directory.path())?;
    let root = root.canonicalize()?;
    let dependency = dependency.canonicalize()?;
    let retained = visual.source.borrow()[&dependency].clone();
    assert!(retained.is_mapping());
    assert!(!visual.source.borrow()[&root].is_mapping());
    let (_, ordinary) = VisualStage::open_pair(&root)?;
    assert!(!ordinary.source.borrow()[&dependency].is_mapping());

    fs::write(&dependency, b"replacement source")?;
    let mut paths = Vec::new();
    canonical.traverse(PrimPredicate::DEFAULT, |path| paths.push(path.to_string()))?;
    assert!(paths.iter().any(|path| path == "/Captured"));
    drop(canonical);
    drop(visual);
    assert!(retained.starts_with(b"PXR-USDC"));
    Ok(())
}

#[test]
fn prepared_source_crosses_thread_and_rejects_stale_bytes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    fs::write(&root, b"#usda 1.0\ndef Xform \"World\" {}\n")?;
    let worker_path = root.clone();
    let prepared = std::thread::spawn(move || PreparedDocumentSource::capture(&worker_path))
        .join()
        .expect("source worker panicked")?;
    let (canonical, _) = VisualStage::open_prepared_pair(&root, prepared, None, None)?;
    assert!(canonical.prim(openusd::sdf::path("/World")?).is_ok());
    let stale = PreparedDocumentSource::capture(&root)?;
    fs::write(&root, b"#usda 1.0\ndef Xform \"NewWorld\" {}\n")?;
    assert!(VisualStage::open_prepared_pair(&root, stale, None, None).is_err());
    Ok(())
}

fn encode_usda_to_usdc(usda_bytes: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(usda_bytes)?;
    let data = openusd::usda::parse(text)?;
    let mut out = Vec::new();
    openusd::usdc::CrateWriter::write(&data, &mut Cursor::new(&mut out))?;
    Ok(out)
}

#[test]
fn qualify_candidate_layer_rejects_valid_usdc_with_different_authored_value() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");

    let canonical = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "X"
    double motion:offset.timeSamples = {
        0: 0.0,
        1: 1.0,
    }
    def Mesh "Child" {
        point3f[] points = [(0, 0, 0), (1, 0, 0)]
    }
}
"#;
    let different_tag = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "Y"
    double motion:offset.timeSamples = {
        0: 0.0,
        1: 1.0,
    }
    def Mesh "Child" {
        point3f[] points = [(0, 0, 0), (1, 0, 0)]
    }
}
"#;
    let different_points = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "X"
    double motion:offset.timeSamples = {
        0: 0.0,
        1: 1.0,
    }
    def Mesh "Child" {
        point3f[] points = [(0, 0, 0), (2, 0, 0)]
    }
}
"#;
    let different_samples = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "X"
    double motion:offset.timeSamples = {
        0: 0.0,
        1: 2.0,
    }
    def Mesh "Child" {
        point3f[] points = [(0, 0, 0), (1, 0, 0)]
    }
}
"#;
    let missing_spec = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "X"
    double motion:offset.timeSamples = {
        0: 0.0,
        1: 1.0,
    }
}
"#;

    let mut backing = QualifiedBinaryBacking::new();
    for mismatched in [
        different_tag.as_slice(),
        different_points.as_slice(),
        different_samples.as_slice(),
        missing_spec.as_slice(),
    ] {
        let candidate = encode_usda_to_usdc(mismatched)?;
        assert!(
            backing
                .qualify_candidate_layer(&root, canonical, SharedBuffer::new(candidate))
                .is_err()
        );
        assert!(backing.is_empty());
    }

    let matching = encode_usda_to_usdc(canonical)?;
    backing.qualify_candidate_layer(&root, canonical, SharedBuffer::new(matching.clone()))?;
    assert_eq!(backing.len(), 1);
    let layer = backing.layer(&root).context("qualified layer metadata")?;
    assert_eq!(layer.recipe_id(), BINARY_BACKING_RECIPE_ID);
    assert_eq!(
        layer.canonical_blake3(),
        *blake3::hash(canonical).as_bytes()
    );
    assert_eq!(layer.artifact_blake3(), *blake3::hash(&matching).as_bytes());
    assert_eq!(layer.byte_len(), matching.len());
    assert!(!layer.is_mapped());
    assert_eq!(layer.usdc_bytes(), matching.as_slice());
    Ok(())
}

#[test]
fn qualify_candidate_layer_rejects_corrupt_or_non_usdc_candidate() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let canonical = b"#usda 1.0\ndef Xform \"World\" {}\n";
    let mut backing = QualifiedBinaryBacking::new();

    for candidate in [
        b"PXR-USDC\x00\x00\x00\x00bad".as_slice(),
        canonical.as_slice(),
        b"".as_slice(),
    ] {
        assert!(
            backing
                .qualify_candidate_layer(&root, canonical, SharedBuffer::new(candidate.to_vec()))
                .is_err()
        );
        assert!(backing.is_empty());
    }
    Ok(())
}

#[test]
fn visual_stage_preserves_direct_typed_value_parity_and_per_registry_admission_after_edit()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let child = directory.path().join("child.usda");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
    subLayers = [@./child.usda@]
)
def Xform "World" {
    string bim:tag = "initial-tag"
}
"#;
    let child_bytes = br#"#usda 1.0
def Mesh "Mesh" {
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}
"#;
    fs::write(&root, root_bytes)?;
    fs::write(&child, child_bytes)?;

    let root_key = normalize_binary_backing_key(&root);
    let child_key = normalize_binary_backing_key(&child);

    let mut backing = QualifiedBinaryBacking::new();
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    backing.encode_and_qualify_usda_layer_bounded(
        &child,
        child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;

    let prepared = PreparedDocumentSource::capture(&root)?;
    let (canonical, mut visual) =
        VisualStage::open_prepared_pair(&root, prepared, None, Some(backing))?;

    let initial = visual
        .binary_backing_admission()
        .context("binary admission active")?;
    assert!(initial.canonical.admitted.contains(&root_key));
    assert!(initial.canonical.admitted.contains(&child_key));
    assert!(initial.canonical.fallback_reasons.is_empty());
    assert!(initial.visual.admitted.contains(&root_key));
    assert!(initial.visual.admitted.contains(&child_key));
    assert!(initial.visual.fallback_reasons.is_empty());

    let canonical_points_before = canonical
        .prim("/Mesh")?
        .attribute("points")
        .get::<Value>()?
        .context("canonical mesh points")?;

    crate::authoring::set_attribute(
        &canonical,
        "/World",
        "bim:tag",
        "string",
        Value::String("edited-tag".to_owned()),
    )?;
    visual.synchronize(&canonical, LiveRevision(1))?;

    assert_eq!(
        canonical
            .prim("/World")?
            .attribute("bim:tag")
            .get::<String>()?
            .as_deref(),
        Some("edited-tag")
    );
    assert_eq!(
        visual
            .stage
            .prim("/World")?
            .attribute("bim:tag")
            .get::<String>()?
            .as_deref(),
        Some("edited-tag")
    );
    assert_eq!(
        canonical
            .prim("/Mesh")?
            .attribute("points")
            .get::<Value>()?,
        Some(canonical_points_before.clone())
    );
    assert_eq!(
        visual
            .stage
            .prim("/Mesh")?
            .attribute("points")
            .get::<Value>()?,
        Some(canonical_points_before)
    );

    let after = visual
        .binary_backing_admission()
        .context("binary admission retained after sync")?;
    assert!(after.canonical.admitted.contains(&root_key));
    assert!(after.canonical.admitted.contains(&child_key));
    assert!(after.canonical.fallback_reasons.is_empty());
    assert!(!after.visual.admitted.contains(&root_key));
    assert_eq!(
        after
            .visual
            .fallback_reasons
            .get(&root_key)
            .map(String::as_str),
        Some("dirty_revision_override")
    );
    assert!(after.visual.admitted.contains(&child_key));

    // Post-open reads through SnapshotTextures must never mutate admission.
    let canonical_root = fs::canonicalize(&root)?;
    let _ = visual
        .texture_source((2, 0))
        .read(canonical_root.to_str().context("root path UTF-8")?);
    assert_eq!(visual.binary_backing_admission(), Some(after));
    Ok(())
}

#[test]
fn verify_authored_layer_equivalence_rejects_reordered_children_and_field_sequences() -> Result<()>
{
    use openusd::sdf::{Data, Path as SdfPath, SpecType};
    use openusd::tf::Token;

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("ordered.usda");

    // 1. Reversed `propertyChildren` token order (same set, distinct sequence).
    let prop_ab = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:alpha = "a"
    string bim:beta = "b"
}
"#;
    let prop_ba = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:beta = "b"
    string bim:alpha = "a"
}
"#;
    let data_ab = openusd::usda::parse(std::str::from_utf8(prop_ab)?)?;
    let data_ba = openusd::usda::parse(std::str::from_utf8(prop_ba)?)?;
    let world_path = SdfPath::new("/World")?;
    let ab_children = data_ab.try_field(&world_path, "propertyChildren")?;
    let ba_children = data_ba.try_field(&world_path, "propertyChildren")?;
    assert_ne!(
        ab_children.as_deref(),
        ba_children.as_deref(),
        "precondition: canonical and reversed property declarations must differ in propertyChildren order"
    );
    let err = verify_authored_layer_equivalence(&data_ab, &data_ba)
        .expect_err("reordered propertyChildren must fail authored equivalence");
    assert!(
        err.to_string().contains("propertyChildren"),
        "expected error to identify propertyChildren, got: {err:#}"
    );
    let mut backing = QualifiedBinaryBacking::new();
    assert!(
        backing
            .qualify_candidate_layer(
                &root,
                prop_ab,
                SharedBuffer::new(encode_usda_to_usdc(prop_ba)?),
            )
            .is_err(),
        "valid USDC with reversed propertyChildren must be rejected by qualify_candidate_layer"
    );
    assert!(backing.is_empty());

    // Exact matching order still qualifies cleanly.
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        prop_ab,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    assert_eq!(backing.len(), 1);
    assert_eq!(
        backing
            .layer(&root)
            .context("qualified entry present")?
            .recipe_id(),
        BINARY_BACKING_RECIPE_ID
    );

    // 2. Reversed `variantChildren` token order (same variant specs, distinct sequence).
    let var_lh = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" (
    variants = {
        string lod = "high"
    }
    prepend variantSets = "lod"
) {
    variantSet "lod" = {
        "low" {
            string bim:detail = "coarse"
        }
        "high" {
            string bim:detail = "fine"
        }
    }
}
"#;
    let var_hl = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" (
    variants = {
        string lod = "high"
    }
    prepend variantSets = "lod"
) {
    variantSet "lod" = {
        "high" {
            string bim:detail = "fine"
        }
        "low" {
            string bim:detail = "coarse"
        }
    }
}
"#;
    let data_lh = openusd::usda::parse(std::str::from_utf8(var_lh)?)?;
    let data_hl = openusd::usda::parse(std::str::from_utf8(var_hl)?)?;
    let vset_path = SdfPath::new("/World{lod=}")?;
    let lh_variants = data_lh.try_field(&vset_path, "variantChildren")?;
    let hl_variants = data_hl.try_field(&vset_path, "variantChildren")?;
    assert_ne!(
        lh_variants.as_deref(),
        hl_variants.as_deref(),
        "precondition: reversed variant declarations must differ in variantChildren order"
    );
    let err = verify_authored_layer_equivalence(&data_lh, &data_hl)
        .expect_err("reordered variantChildren must fail authored equivalence");
    assert!(
        err.to_string().contains("variantChildren"),
        "expected error to identify variantChildren, got: {err:#}"
    );
    let mut var_backing = QualifiedBinaryBacking::new();
    assert!(
        var_backing
            .qualify_candidate_layer(
                &root,
                var_lh,
                SharedBuffer::new(encode_usda_to_usdc(var_hl)?),
            )
            .is_err(),
        "valid USDC with reversed variantChildren must be rejected by qualify_candidate_layer"
    );
    assert!(var_backing.is_empty());

    // Exact matching variant order qualifies cleanly.
    var_backing.encode_and_qualify_usda_layer_bounded(
        &root,
        var_lh,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    assert_eq!(var_backing.len(), 1);

    // 3. Reversed `list_fields` authored field sequence on identical spec/values.
    let mut left_data = Data::default();
    let mut right_data = Data::default();
    let attr_path = SdfPath::new("/World.bim:alpha")?;
    for data in [&mut left_data, &mut right_data] {
        data.create_spec(SdfPath::abs_root(), SpecType::PseudoRoot);
        data.create_spec(attr_path.clone(), SpecType::Attribute);
    }
    left_data.set_field(&attr_path, "typeName", Value::Token(Token::new("string")));
    left_data.set_field(&attr_path, "custom", Value::Bool(true));
    right_data.set_field(&attr_path, "custom", Value::Bool(true));
    right_data.set_field(&attr_path, "typeName", Value::Token(Token::new("string")));
    assert_ne!(
        left_data.list_fields(&attr_path),
        right_data.list_fields(&attr_path),
        "precondition: authored field-name sequences must differ"
    );
    assert!(
        verify_authored_layer_equivalence(&left_data, &right_data).is_err(),
        "differing authored field-name sequence must fail strict equivalence"
    );

    // 4. Explicit `propertyOrder` control: differing order fails; identical passes.
    let mut order_a = openusd::usda::parse(std::str::from_utf8(prop_ab)?)?;
    let mut order_b = openusd::usda::parse(std::str::from_utf8(prop_ab)?)?;
    order_a.set_field(
        &world_path,
        "propertyOrder",
        Value::TokenVec(vec![Token::new("bim:alpha"), Token::new("bim:beta")]),
    );
    order_b.set_field(
        &world_path,
        "propertyOrder",
        Value::TokenVec(vec![Token::new("bim:beta"), Token::new("bim:alpha")]),
    );
    assert!(
        verify_authored_layer_equivalence(&order_a, &order_b).is_err(),
        "differing explicit propertyOrder must fail equivalence"
    );
    order_b.set_field(
        &world_path,
        "propertyOrder",
        Value::TokenVec(vec![Token::new("bim:alpha"), Token::new("bim:beta")]),
    );
    verify_authored_layer_equivalence(&order_a, &order_b)?;
    Ok(())
}

#[test]
fn qualified_binary_layer_exposes_usdc_bytes_matching_artifact_digest() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("layer.usda");
    let canonical = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:label = "mirror-export"
}
"#;
    let backing = QualifiedBinaryBacking::from_canonical_usda_layer_bounded(
        &root,
        canonical,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    let layer = backing.layer(&root).context("qualified layer present")?;
    let bytes = layer.usdc_bytes();
    assert!(bytes.starts_with(openusd::usdc::MAGIC));
    assert_eq!(bytes.len(), layer.byte_len());
    assert_eq!(*blake3::hash(bytes).as_bytes(), layer.artifact_blake3());
    assert_eq!(
        layer.canonical_blake3(),
        *blake3::hash(canonical).as_bytes()
    );
    assert_eq!(layer.recipe_id(), BINARY_BACKING_RECIPE_ID);
    Ok(())
}

#[test]
fn layer_mirror_key_is_deterministic_and_domain_separated() {
    let digest_a = *blake3::hash(b"layer-a").as_bytes();
    let digest_b = *blake3::hash(b"layer-b").as_bytes();

    let key = layer_mirror_key(digest_a, BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID);
    assert_eq!(
        key,
        layer_mirror_key(digest_a, BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID)
    );
    assert_ne!(
        key,
        layer_mirror_key(digest_b, BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID)
    );
    assert_ne!(
        key,
        layer_mirror_key(digest_a, "different-recipe", LAYER_MIRROR_CONTEXT_ID)
    );
    assert_ne!(
        key,
        layer_mirror_key(digest_a, BINARY_BACKING_RECIPE_ID, "different-context")
    );
}

fn resolved_layer_keys(stage: &Stage) -> Result<BTreeSet<PathBuf>> {
    let mut keys = BTreeSet::new();
    for identifier in stage.layer_identifiers() {
        let Some(layer) = stage.layer(&identifier)? else {
            continue;
        };
        if let Some(resolved) = layer.resolved_path() {
            keys.insert(binding_key(&PathBuf::from(resolved)));
        }
    }
    Ok(keys)
}

#[test]
fn prepared_authoritative_opens_multi_layer_snapshot_with_owned_binary_backing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let child = directory.path().join("child.usda");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    custom string bim:rootTag = "root-snapshot"
    def Xform "Part" (
        prepend references = @./child.usda@
    ) {
    }
}
"#;
    let child_bytes = br#"#usda 1.0
(
    defaultPrim = "Child"
)
def Xform "Child" {
    custom string bim:childTag = "child-snapshot"
    def Mesh "Quad" {
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    }
}
"#;
    fs::write(&root, root_bytes)?;
    fs::write(&child, child_bytes)?;

    let canonical_root = fs::canonicalize(&root)?;
    let canonical_child = fs::canonicalize(&child)?;
    let prepared = PreparedDocumentSource::capture(&root)?;
    assert!(
        prepared.source_files().contains_key(&canonical_root),
        "prepared capture must retain root layer bytes"
    );
    assert!(
        prepared.source_files().contains_key(&canonical_child),
        "prepared capture must retain referenced sibling child layer bytes"
    );
    for bytes in prepared.source_files().values() {
        assert!(
            !bytes.is_mapping(),
            "prepared authoritative source buffers must stay owned"
        );
    }

    let mut backing = QualifiedBinaryBacking::new();
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    backing.encode_and_qualify_usda_layer_bounded(
        &child,
        child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    for layer_path in [&root, &child] {
        let layer = backing
            .layer(layer_path)
            .context("qualified binary layer present")?;
        assert!(
            !layer.is_mapped(),
            "binary backing layer must stay owned for isolated read-only snapshot"
        );
    }

    let canonical = LiveStage::open_authoritative(&root)?;
    let backed = LiveStage::open_prepared_authoritative(&root, prepared, Some(backing))?;
    assert!(
        backed.composition_errors().is_empty(),
        "prepared authoritative open must compose without errors"
    );

    let resolved_layers = resolved_layer_keys(&backed)?;
    assert!(
        resolved_layers.contains(&binding_key(&canonical_root)),
        "root layer must resolve to the isolated directory"
    );
    assert!(
        resolved_layers.contains(&binding_key(&canonical_child)),
        "referenced sibling child.usda must anchor to the isolated directory"
    );

    assert_eq!(
        backed
            .prim("/World")?
            .attribute("bim:rootTag")
            .get::<String>()?,
        canonical
            .prim("/World")?
            .attribute("bim:rootTag")
            .get::<String>()?
    );
    assert_eq!(
        backed
            .prim("/World")?
            .attribute("bim:rootTag")
            .get::<String>()?
            .as_deref(),
        Some("root-snapshot")
    );
    assert_eq!(
        backed
            .prim("/World/Part")?
            .attribute("bim:childTag")
            .get::<String>()?,
        canonical
            .prim("/World/Part")?
            .attribute("bim:childTag")
            .get::<String>()?
    );
    assert_eq!(
        backed
            .prim("/World/Part")?
            .attribute("bim:childTag")
            .get::<String>()?
            .as_deref(),
        Some("child-snapshot")
    );
    let backed_points = backed
        .prim("/World/Part/Quad")?
        .attribute("points")
        .get::<Value>()?;
    let canonical_points = canonical
        .prim("/World/Part/Quad")?
        .attribute("points")
        .get::<Value>()?;
    assert!(
        backed_points.is_some(),
        "composed child mesh points must be present"
    );
    assert_eq!(backed_points, canonical_points);
    Ok(())
}

#[test]
fn prepared_authoritative_rejects_stale_isolated_file_after_capture() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let child = directory.path().join("child.usda");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    custom string bim:rootTag = "root-v1"
    def Xform "Part" (
        prepend references = @./child.usda@
    ) {
    }
}
"#;
    let child_bytes = br#"#usda 1.0
(
    defaultPrim = "Child"
)
def Xform "Child" {
    custom string bim:childTag = "child-v1"
}
"#;
    fs::write(&root, root_bytes)?;
    fs::write(&child, child_bytes)?;

    let mut backing = QualifiedBinaryBacking::new();
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    backing.encode_and_qualify_usda_layer_bounded(
        &child,
        child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;

    let stale_after_child_edit = PreparedDocumentSource::capture(&root)?;
    fs::write(
        &child,
        br#"#usda 1.0
(
    defaultPrim = "Child"
)
def Xform "Child" {
    custom string bim:childTag = "child-mutated"
}
"#,
    )?;
    assert!(
        LiveStage::open_prepared_authoritative(&root, stale_after_child_edit, Some(backing))
            .is_err(),
        "modifying a referenced sibling file after capture must fail closed"
    );

    fs::write(&child, child_bytes)?;
    let stale_after_root_edit = PreparedDocumentSource::capture(&root)?;
    fs::write(
        &root,
        br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    custom string bim:rootTag = "root-mutated"
    def Xform "Part" (
        prepend references = @./child.usda@
    ) {
    }
}
"#,
    )?;
    assert!(
        LiveStage::open_prepared_authoritative(&root, stale_after_root_edit, None).is_err(),
        "modifying the isolated root file after capture must fail closed"
    );
    Ok(())
}

#[test]
fn prepared_authoritative_falls_back_cleanly_without_backing_or_with_wrong_anchor() -> Result<()> {
    let isolated_dir = tempfile::tempdir()?;
    let other_dir = tempfile::tempdir()?;

    let isolated_root = isolated_dir.path().join("root.usda");
    let isolated_child = isolated_dir.path().join("child.usda");
    let isolated_root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    custom string bim:rootTag = "isolated-root"
    def Xform "Part" (
        prepend references = @./child.usda@
    ) {
    }
}
"#;
    let isolated_child_bytes = br#"#usda 1.0
(
    defaultPrim = "Child"
)
def Xform "Child" {
    custom string bim:childTag = "isolated-child"
}
"#;
    fs::write(&isolated_root, isolated_root_bytes)?;
    fs::write(&isolated_child, isolated_child_bytes)?;

    let other_root = other_dir.path().join("root.usda");
    let other_child = other_dir.path().join("child.usda");
    let other_root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    custom string bim:rootTag = "other-root"
    def Xform "Part" (
        prepend references = @./child.usda@
    ) {
    }
}
"#;
    let other_child_bytes = br#"#usda 1.0
(
    defaultPrim = "Child"
)
def Xform "Child" {
    custom string bim:childTag = "other-child"
}
"#;
    fs::write(&other_root, other_root_bytes)?;
    fs::write(&other_child, other_child_bytes)?;

    let canonical_isolated_root = fs::canonicalize(&isolated_root)?;
    let canonical_isolated_child = fs::canonicalize(&isolated_child)?;
    let canonical_other_root = fs::canonicalize(&other_root)?;
    let canonical_other_child = fs::canonicalize(&other_child)?;

    // Fallback with `None` opens canonical `.usda` layers from the isolated directory.
    let prepared_none = PreparedDocumentSource::capture(&isolated_root)?;
    let stage_none = LiveStage::open_prepared_authoritative(&isolated_root, prepared_none, None)?;
    assert_eq!(
        stage_none
            .prim("/World")?
            .attribute("bim:rootTag")
            .get::<String>()?
            .as_deref(),
        Some("isolated-root")
    );
    assert_eq!(
        stage_none
            .prim("/World/Part")?
            .attribute("bim:childTag")
            .get::<String>()?
            .as_deref(),
        Some("isolated-child")
    );
    let none_layers = resolved_layer_keys(&stage_none)?;
    assert!(none_layers.contains(&binding_key(&canonical_isolated_root)));
    assert!(none_layers.contains(&binding_key(&canonical_isolated_child)));
    assert!(!none_layers.contains(&binding_key(&canonical_other_root)));
    assert!(!none_layers.contains(&binding_key(&canonical_other_child)));

    // Backing keyed to another directory must not match or leak across anchors.
    let mut wrong_anchor_backing = QualifiedBinaryBacking::new();
    wrong_anchor_backing.encode_and_qualify_usda_layer_bounded(
        &other_root,
        other_root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    wrong_anchor_backing.encode_and_qualify_usda_layer_bounded(
        &other_child,
        other_child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    let prepared_wrong_anchor = PreparedDocumentSource::capture(&isolated_root)?;
    let stage_wrong_anchor = LiveStage::open_prepared_authoritative(
        &isolated_root,
        prepared_wrong_anchor,
        Some(wrong_anchor_backing),
    )?;
    assert_eq!(
        stage_wrong_anchor
            .prim("/World")?
            .attribute("bim:rootTag")
            .get::<String>()?
            .as_deref(),
        Some("isolated-root")
    );
    assert_eq!(
        stage_wrong_anchor
            .prim("/World/Part")?
            .attribute("bim:childTag")
            .get::<String>()?
            .as_deref(),
        Some("isolated-child")
    );
    let wrong_anchor_layers = resolved_layer_keys(&stage_wrong_anchor)?;
    assert!(wrong_anchor_layers.contains(&binding_key(&canonical_isolated_root)));
    assert!(wrong_anchor_layers.contains(&binding_key(&canonical_isolated_child)));
    assert!(!wrong_anchor_layers.contains(&binding_key(&canonical_other_root)));
    assert!(!wrong_anchor_layers.contains(&binding_key(&canonical_other_child)));

    // Confirm the unrelated directory's files were not modified.
    assert_eq!(fs::read(&other_root)?, other_root_bytes);
    assert_eq!(fs::read(&other_child)?, other_child_bytes);
    Ok(())
}

#[test]
fn fast_root_transform_sync_mirrors_apply_undo_clear_preserves_admission_and_falls_back()
-> Result<()> {
    use super::super::author::{TransformHistory, current_transform_matrix};
    use super::super::change::StageChange;
    use openusd::gf::Mat4d;

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let child = directory.path().join("child.usda");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    subLayers = [@./child.usda@]
)
def Xform "SceneRoot" {
    def Xform "MemberAuthored" {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (5, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }
    def Xform "MemberUnauthored" {
    }
}
"#;
    let child_bytes = br#"#usda 1.0
def Mesh "Mesh" {
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
}
"#;
    fs::write(&root, root_bytes)?;
    fs::write(&child, child_bytes)?;

    let root_key = normalize_binary_backing_key(&root);
    let child_key = normalize_binary_backing_key(&child);

    let mut backing = QualifiedBinaryBacking::new();
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    backing.encode_and_qualify_usda_layer_bounded(
        &child,
        child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;

    let prepared = PreparedDocumentSource::capture(&root)?;
    let (canonical, mut visual) =
        VisualStage::open_prepared_pair(&root, prepared, None, Some(backing))?;

    // Sealed digests are cached and cover both root and child layers.
    let digests_first = visual.sealed_file_digests();
    let digests_second = visual.sealed_file_digests();
    assert_eq!(digests_first, digests_second);
    assert_eq!(digests_first.len(), 2);

    let mut history = TransformHistory::default();
    let moved_a = Mat4d([
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 14.5, -2.0, 3.0, 1.0,
    ]);
    history.author_matrix(&canonical, "/SceneRoot/MemberAuthored", moved_a)?;
    let change_a = vec![StageChange {
        resynced: Vec::new(),
        changed_info: vec![
            "/SceneRoot/MemberAuthored.xformOp:transform".to_owned(),
            "/SceneRoot/MemberAuthored.xformOpOrder".to_owned(),
        ],
    }];
    assert!(visual.try_synchronize_fast_root_properties(&canonical, LiveRevision(1), &change_a)?);
    assert_eq!(
        current_transform_matrix(&visual.stage, "/SceneRoot/MemberAuthored"),
        Some(moved_a)
    );

    // Binary admission faithfully marks root dirty_revision_override while child stays admitted.
    let admission = visual
        .binary_backing_admission()
        .context("binary admission present")?;
    assert!(!admission.visual.admitted.contains(&root_key));
    assert_eq!(
        admission
            .visual
            .fallback_reasons
            .get(&root_key)
            .map(String::as_str),
        Some("dirty_revision_override")
    );
    assert!(admission.visual.admitted.contains(&child_key));

    // Apply on unauthored prim, then Undo removing xformOp:transform & xformOpOrder via clear_transform.
    let moved_b = Mat4d([
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -7.0, 4.0, 1.0, 1.0,
    ]);
    history.author_matrix(&canonical, "/SceneRoot/MemberUnauthored", moved_b)?;
    let change_b = vec![StageChange {
        resynced: Vec::new(),
        changed_info: vec![
            "/SceneRoot/MemberUnauthored.xformOp:transform".to_owned(),
            "/SceneRoot/MemberUnauthored.xformOpOrder".to_owned(),
        ],
    }];
    assert!(visual.try_synchronize_fast_root_properties(&canonical, LiveRevision(2), &change_b)?);
    assert_eq!(
        current_transform_matrix(&visual.stage, "/SceneRoot/MemberUnauthored"),
        Some(moved_b)
    );

    assert!(history.undo(&canonical)?);
    assert!(visual.try_synchronize_fast_root_properties(&canonical, LiveRevision(3), &change_b)?);
    assert_eq!(
        current_transform_matrix(&visual.stage, "/SceneRoot/MemberUnauthored"),
        None,
        "fast sync must mirror clear_transform property removal onto visual stage"
    );

    // Fallback proofs: non-transform property, structural resync, and dirty sublayer all return Ok(false).
    let non_xform = vec![StageChange {
        resynced: Vec::new(),
        changed_info: vec!["/SceneRoot/MemberAuthored.bim:tag".to_owned()],
    }];
    assert!(!visual.try_synchronize_fast_root_properties(
        &canonical,
        LiveRevision(4),
        &non_xform
    )?);

    let structural = vec![StageChange {
        resynced: vec!["/SceneRoot/Extra".to_owned()],
        changed_info: Vec::new(),
    }];
    assert!(!visual.try_synchronize_fast_root_properties(
        &canonical,
        LiveRevision(5),
        &structural
    )?);

    let child_id = canonical
        .layer_identifiers()
        .into_iter()
        .find(|id| id.ends_with("child.usda"))
        .context("child.usda layer")?;
    let prev_target = canonical.edit_target();
    canonical.set_edit_target(openusd::usd::EditTarget::for_layer(child_id))?;
    canonical
        .prim("/Mesh")?
        .create_attribute("bim:subEdit", "string")?
        .set(Value::String("dirty-child".to_owned()))?;
    canonical.set_edit_target(prev_target)?;
    assert!(
        !visual.try_synchronize_fast_root_properties(&canonical, LiveRevision(6), &change_a)?,
        "dirty sublayer must force full VisualStage::synchronize fallback"
    );

    // Defense-in-depth: if visual.stage root attribute carries an extra field (e.g. displayName)
    // that canonical lacks, fast root sync must return Ok(false) so full synchronize clears it.
    let prepared_extra = PreparedDocumentSource::capture(&root)?;
    let (canonical_extra, mut visual_extra) =
        VisualStage::open_prepared_pair(&root, prepared_extra, None, None)?;
    let attr_path = openusd::sdf::path("/SceneRoot/MemberAuthored.xformOp:transform")?;
    let visual_root_id = visual_extra.stage.root_layer().identifier().to_owned();
    visual_extra.stage.edit_layer(&visual_root_id, |edit| {
        edit.data_mut().set_field(
            &attr_path,
            "displayName",
            Value::String("stale-visual-meta".to_owned()),
        );
        Ok(())
    })?;
    let mut history_extra = TransformHistory::default();
    history_extra.author_matrix(&canonical_extra, "/SceneRoot/MemberAuthored", moved_a)?;
    assert!(
        !visual_extra.try_synchronize_fast_root_properties(
            &canonical_extra,
            LiveRevision(1),
            &change_a
        )?,
        "extra field on visual root attribute must trigger full VisualStage::synchronize fallback"
    );
    Ok(())
}

#[test]
fn synchronize_visual_inspects_undrained_canonical_queue_across_mixed_and_transform_edits()
-> Result<()> {
    use super::super::author::{author_transform_matrix, current_transform_matrix};
    use openusd::gf::Mat4d;

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let child = directory.path().join("child.usda");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    subLayers = [@./child.usda@]
)
def Xform "SceneRoot" {
    def Xform "Member" {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (1, 0, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }
}
"#;
    let child_bytes = br#"#usda 1.0
def Mesh "ChildMesh" {
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
}
"#;
    fs::write(&root, root_bytes)?;
    fs::write(&child, child_bytes)?;

    let child_key = normalize_binary_backing_key(&child);
    let mut backing = QualifiedBinaryBacking::new();
    backing.encode_and_qualify_usda_layer_bounded(
        &root,
        root_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    backing.encode_and_qualify_usda_layer_bounded(
        &child,
        child_bytes,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;

    // Sub-case A: visual_queue holds a transform edit (moved via drain_change_batch),
    // while canonical queue holds an undrained structural DefinePrim edit. Calling
    // visual_loaded_paths() (synchronize_visual) must fall back and mirror BOTH edits.
    {
        let prepared = PreparedDocumentSource::capture(&root)?;
        let live = LiveStage::open_prepared_document_with_binary_backing(
            &root,
            prepared,
            None,
            backing.clone(),
        )?;
        let moved = Mat4d([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 9.0, 0.0, 0.0, 1.0,
        ]);
        author_transform_matrix(&live.stage, "/SceneRoot/Member", &moved)?;
        assert!(live.drain_change_batch().is_some());

        live.stage
            .define_prim("/SceneRoot/AddedAfterDrain")?
            .set_type_name("Xform")?;

        let _ = live.visual_loaded_paths()?;
        let (canonical_batch, projection_batch) = live.drain_batches();
        assert!(canonical_batch.is_some());
        assert!(projection_batch.is_some());

        let visual_stage = live.projection_stage();
        assert_eq!(
            current_transform_matrix(&visual_stage, "/SceneRoot/Member"),
            Some(moved),
            "transform edit must be mirrored onto visual stage"
        );
        assert!(
            visual_stage
                .prim("/SceneRoot/AddedAfterDrain")?
                .is_defined()?,
            "undrained canonical structural edit must never be dropped by synchronize_visual"
        );
    }

    // Sub-case B: visual_queue is empty and canonical queue holds an undrained pure
    // transform edit. synchronize_visual() takes the fast path, preserves child binary
    // admission, and leaves drain_batches() intact for subsequent Bevy reconciliation.
    {
        let prepared = PreparedDocumentSource::capture(&root)?;
        let live =
            LiveStage::open_prepared_document_with_binary_backing(&root, prepared, None, backing)?;
        let moved = Mat4d([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -3.5, 2.0, 1.0, 1.0,
        ]);
        author_transform_matrix(&live.stage, "/SceneRoot/Member", &moved)?;

        let _ = live.visual_loaded_paths()?;
        assert_eq!(
            current_transform_matrix(&live.projection_stage(), "/SceneRoot/Member"),
            Some(moved)
        );
        let admission = live
            .binary_backing_admission()
            .context("binary admission present")?;
        assert!(
            admission.visual.admitted.contains(&child_key),
            "mid-frame transform synchronize_visual must preserve untouched child binary admission"
        );

        let (canonical_batch, projection_batch) = live.drain_batches();
        assert!(
            canonical_batch.is_some(),
            "synchronize_visual must not prematurely drain canonical queue"
        );
        assert!(
            projection_batch.is_some(),
            "synchronize_visual must not prematurely drain visual projection batch"
        );
    }
    Ok(())
}
