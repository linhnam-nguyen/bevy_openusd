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
