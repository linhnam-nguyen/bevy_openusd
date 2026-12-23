use std::fs;
use std::io::Read;

use openusd::vt::Value;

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
        probe_active: Rc::new(Cell::new(false)),
        pending_probes: Rc::new(RefCell::new(BTreeSet::new())),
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
    backing.encode_and_qualify_usda_layer(&root, root_bytes)?;
    backing.encode_and_qualify_usda_layer(&child, child_bytes)?;

    let (canonical, mut visual) = VisualStage::open_pair_with_binary_backing(&root, None, backing)?;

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
fn corrupt_layer_decode_fallback_demotes_independently_in_both_registries() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("root.usda");
    let texture = directory.path().join("albedo.bin");
    let root_bytes = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "fallback-ok"
    asset userProperties:albedo = @./albedo.bin@
}
"#;
    let texture_bytes = b"fallback-texture";
    fs::write(&root, root_bytes)?;
    fs::write(&texture, texture_bytes)?;

    let root_key = normalize_binary_backing_key(&root);
    let corrupt_usdc = SharedBuffer::new(b"PXR-USDC\x00\x00\x00\x00bad".to_vec());
    let mut backing = QualifiedBinaryBacking::new();
    backing.layers.insert(
        root_key.clone(),
        QualifiedBinaryLayer {
            canonical_blake3: *blake3::hash(root_bytes).as_bytes(),
            artifact_blake3: *blake3::hash(corrupt_usdc.as_ref()).as_bytes(),
            recipe_id: BINARY_BACKING_RECIPE_ID,
            usdc_bytes: corrupt_usdc,
        },
    );

    let (canonical, visual) = VisualStage::open_pair_with_binary_backing(&root, None, backing)?;
    assert_eq!(
        canonical
            .prim("/World")?
            .attribute("bim:tag")
            .get::<String>()?
            .as_deref(),
        Some("fallback-ok")
    );
    assert_eq!(
        visual
            .stage
            .prim("/World")?
            .attribute("bim:tag")
            .get::<String>()?
            .as_deref(),
        Some("fallback-ok")
    );

    let admission = visual
        .binary_backing_admission()
        .context("binary admission active on fallback")?;
    assert!(admission.canonical.admitted.is_empty());
    assert_eq!(
        admission
            .canonical
            .fallback_reasons
            .get(&root_key)
            .map(String::as_str),
        Some("binary_decode_fallback_to_usda")
    );
    assert!(admission.visual.admitted.is_empty());
    assert_eq!(
        admission
            .visual
            .fallback_reasons
            .get(&root_key)
            .map(String::as_str),
        Some("binary_decode_fallback_to_usda")
    );

    let texture_path = fs::canonicalize(&texture)?;
    let root_path = fs::canonicalize(&root)?;
    let reader = visual.texture_source((1, 0));
    assert_eq!(
        reader.read(texture_path.to_str().context("texture path UTF-8")?),
        Some(texture_bytes.to_vec())
    );
    let _ = reader.read(root_path.to_str().context("root path UTF-8")?);
    assert_eq!(visual.binary_backing_admission(), Some(admission));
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
    backing.encode_and_qualify_usda_layer(&root, prop_ab)?;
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
    var_backing.encode_and_qualify_usda_layer(&root, var_lh)?;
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
