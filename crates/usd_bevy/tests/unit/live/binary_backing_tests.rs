use std::fs;
use std::io::{self, Cursor, Seek, SeekFrom, Write};

use anyhow::{Context, Result};
use openusd::ar::{AssetBuffer, SharedBuffer};
use openusd::sdf::AbstractData;

use super::super::visual_stage::VisualStage;
use super::*;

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
fn qualify_candidate_layer_rejects_valid_crate_from_different_usda_with_identical_structure()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("layer.usda");

    let fixture_a = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:code = "A"
    double bim:length = 1.25
}
"#;
    let fixture_b = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:code = "B"
    double bim:length = 2.50
}
"#;

    let data_a = openusd::usda::parse(std::str::from_utf8(fixture_a)?)?;
    let data_b = openusd::usda::parse(std::str::from_utf8(fixture_b)?)?;
    let paths_a = data_a.spec_paths();
    let paths_b = data_b.spec_paths();
    assert_eq!(paths_a, paths_b);
    for path in &paths_a {
        assert_eq!(data_a.spec_type(path), data_b.spec_type(path));
        assert_eq!(data_a.list_fields(path), data_b.list_fields(path));
    }

    let mut crate_a = Vec::new();
    openusd::usdc::CrateWriter::write(&data_a, &mut Cursor::new(&mut crate_a))?;
    let mut crate_b = Vec::new();
    openusd::usdc::CrateWriter::write(&data_b, &mut Cursor::new(&mut crate_b))?;
    let shared_b = SharedBuffer::new(crate_b);
    let _decoded_b = openusd::usdc::CrateData::open(AssetBuffer::Shared(shared_b.clone()), true)
        .context("precondition: candidate crate B must itself decode cleanly")?;

    let mut backing = QualifiedBinaryBacking::new();
    assert!(
        backing
            .qualify_candidate_layer(&root, fixture_a, shared_b)
            .is_err(),
        "valid USDC encoded from a structurally identical USDA with different values must be rejected"
    );
    assert!(backing.is_empty());

    backing.qualify_candidate_layer(&root, fixture_a, SharedBuffer::new(crate_a))?;
    assert_eq!(backing.len(), 1);
    Ok(())
}

#[test]
fn bounded_write_cursor_enforces_exact_cap_and_rejects_overflow_before_allocation() {
    let mut cursor = BoundedWriteCursor::new(8);
    assert_eq!(cursor.write(b"abcd").expect("within cap"), 4);
    assert_eq!(cursor.pos, 4);
    assert_eq!(cursor.bytes.len(), 4);

    let err = cursor
        .write(b"efghi")
        .expect_err("write past cap must fail before resizing");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(cursor.bytes.len(), 4);
    assert_eq!(cursor.pos, 4);

    assert_eq!(cursor.write(b"efgh").expect("exact cap write"), 4);
    assert_eq!(cursor.pos, 8);
    assert_eq!(cursor.bytes.as_slice(), b"abcdefgh");
    assert_eq!(cursor.write(b"").expect("empty write at cap"), 0);

    let neg_cur = cursor
        .seek(SeekFrom::Current(-9))
        .expect_err("negative current seek must fail");
    assert_eq!(neg_cur.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(cursor.pos, 8);

    let neg_end = cursor
        .seek(SeekFrom::End(-9))
        .expect_err("negative end seek must fail");
    assert_eq!(neg_end.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(cursor.pos, 8);

    let over_start = cursor
        .seek(SeekFrom::Start(9))
        .expect_err("seek past cap must fail");
    assert_eq!(over_start.kind(), io::ErrorKind::InvalidData);
    assert_eq!(cursor.pos, 8);

    let over_cur = cursor
        .seek(SeekFrom::Current(1))
        .expect_err("relative seek past cap must fail");
    assert_eq!(over_cur.kind(), io::ErrorKind::InvalidData);
    assert_eq!(cursor.pos, 8);

    let over_end = cursor
        .seek(SeekFrom::End(1))
        .expect_err("end seek past cap must fail");
    assert_eq!(over_end.kind(), io::ErrorKind::InvalidData);
    assert_eq!(cursor.pos, 8);

    assert_eq!(cursor.seek(SeekFrom::Start(2)).expect("seek within cap"), 2);
    assert_eq!(cursor.write(b"XY").expect("overwrite within cap"), 2);
    assert_eq!(cursor.seek(SeekFrom::End(0)).expect("seek to end"), 8);
    assert_eq!(cursor.into_inner().as_slice(), b"abXYefgh");

    let mut overflow_cursor = BoundedWriteCursor::new(usize::MAX);
    overflow_cursor.pos = usize::MAX - 2;
    let overflow_err = overflow_cursor
        .write(b"abcd")
        .expect_err("checked position overflow must fail before resizing");
    assert_eq!(overflow_err.kind(), io::ErrorKind::InvalidData);
    assert!(overflow_cursor.bytes.is_empty());
    assert_eq!(overflow_cursor.pos, usize::MAX - 2);
}

#[test]
fn encode_and_qualify_usda_layer_bounded_enforces_exact_and_insufficient_output_budget()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("bounded.usda");
    let canonical = br#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {
    string bim:tag = "bounded-encoding"
    def Mesh "Quad" {
        point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
    }
}
"#;

    let baseline = QualifiedBinaryBacking::from_canonical_usda_layer_bounded(
        &root,
        canonical,
        DEFAULT_MAX_BINARY_LAYER_BYTES,
    )?;
    let baseline_layer = baseline.layer(&root).context("baseline qualified layer")?;
    let exact_len = baseline_layer.byte_len();
    assert!(exact_len > 1);

    let mut zero_backing = QualifiedBinaryBacking::new();
    assert!(
        zero_backing
            .encode_and_qualify_usda_layer_bounded(&root, canonical, 0)
            .is_err()
    );
    assert!(zero_backing.is_empty());
    assert!(
        QualifiedBinaryBacking::from_canonical_usda_layer_bounded(&root, canonical, 0).is_err()
    );

    let mut short_backing = QualifiedBinaryBacking::new();
    assert!(
        short_backing
            .encode_and_qualify_usda_layer_bounded(&root, canonical, exact_len - 1)
            .is_err()
    );
    assert!(short_backing.is_empty());
    assert!(
        QualifiedBinaryBacking::from_canonical_usda_layer_bounded(&root, canonical, exact_len - 1)
            .is_err()
    );

    let mut exact_backing = QualifiedBinaryBacking::new();
    exact_backing.encode_and_qualify_usda_layer_bounded(&root, canonical, exact_len)?;
    let exact_layer = exact_backing
        .layer(&root)
        .context("exact qualified layer")?;
    assert_eq!(exact_layer.byte_len(), exact_len);
    assert_eq!(
        exact_layer.artifact_blake3(),
        baseline_layer.artifact_blake3()
    );

    let exact_ctor =
        QualifiedBinaryBacking::from_canonical_usda_layer_bounded(&root, canonical, exact_len)?;
    assert_eq!(
        exact_ctor
            .layer(&root)
            .context("exact constructor layer")?
            .artifact_blake3(),
        baseline_layer.artifact_blake3()
    );
    Ok(())
}
