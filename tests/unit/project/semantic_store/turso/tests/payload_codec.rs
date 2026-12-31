use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use openusd::usd::Stage;
use usd_model::{DerivedSemanticIndex, HashDigest, SemanticIndexProvenance, SourceDocumentScope};
use usd_semantic::{
    DerivedExtractionInput, SemanticConfig, SemanticExtractor, compute_derived_provenance,
};

use super::super::TursoSemanticStore;
use super::super::payload_codec::{decode_derived_index_payload, encode_derived_index_payload};
use super::{runtime, snapshot};
use crate::semantic::store::{DerivedIndexLoadSource, SemanticStore, get_or_rebuild_derived_index};

const LZ4_MAGIC: &[u8; 8] = b"USDHLZ41";
const TWO_GIB_U64: u64 = 2 * 1024 * 1024 * 1024;

fn lz4_blob(expected_len: u64, body: &[u8]) -> turso::Value {
    let mut bytes = Vec::with_capacity(16 + body.len());
    bytes.extend_from_slice(LZ4_MAGIC);
    bytes.extend_from_slice(&expected_len.to_le_bytes());
    bytes.extend_from_slice(body);
    turso::Value::Blob(bytes)
}

fn pseudo_random_ascii(len: usize) -> String {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let ch = 0x21 + ((state % 94) as u8);
        out.push(ch as char);
    }
    out
}

fn extract_large_fixture_index(
    dir: &Path,
    revision_id: &str,
) -> (DerivedSemanticIndex, SemanticIndexProvenance) {
    let canonical_usda = dir.join("codec_fixture.usda");
    let mut usda = String::from(
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
)
def Xform "World" {
"#,
    );
    for idx in 0..80 {
        usda.push_str(&format!(
            r#"
    def Cube "Panel_{idx:03}" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "CODEC-{idx:03}"
                string name = "Acoustic Panel {idx:03}"
            }}
        }}
    ) {{
        double size = 1.5
        custom string BIM:Instance:Category = "Walls"
        custom string BIM:Instance:Family = "Acoustic Panel Family"
        custom string BIM:Instance:Type = "Acoustic Panel Type 200mm"
        custom string BIM:Instance:Comment = "Repeated engineering metadata payload for codec verification"
    }}
"#
        ));
    }
    usda.push_str("}\n");
    fs::write(&canonical_usda, usda).expect("codec fixture USDA writes");

    let config = SemanticConfig::default();
    let bytes = fs::read(&canonical_usda).expect("codec fixture USDA reads");
    let source_proof_hash = HashDigest::new(*blake3::hash(&bytes).as_bytes());
    let stage = Stage::open(&canonical_usda.to_string_lossy()).expect("codec fixture stage opens");
    let input = DerivedExtractionInput {
        source_scope: SourceDocumentScope::try_new("model:codec-fixture").expect("valid scope"),
        source_proof_hash,
        revision_id: revision_id.to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(dir.to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let provenance = compute_derived_provenance(&input, &config);
    let extracted = SemanticExtractor::new(config)
        .extract_derived_index(&stage, &input)
        .expect("codec fixture derived index extracts");
    (extracted, provenance)
}

#[test]
fn small_incompressible_and_boundary_payloads_preserve_plain_text_and_empty_header() {
    let empty_encoded = encode_derived_index_payload("");
    assert!(
        matches!(empty_encoded, turso::Value::Text(ref text) if text.is_empty()),
        "empty payload must remain plain TEXT"
    );
    assert_eq!(
        decode_derived_index_payload(empty_encoded).expect("empty TEXT decodes"),
        ""
    );

    let below_threshold = "A".repeat(4095);
    let below_encoded = encode_derived_index_payload(&below_threshold);
    assert!(
        matches!(below_encoded, turso::Value::Text(ref text) if text == &below_threshold),
        "4095-byte payload below 4 KiB threshold must stay plain TEXT"
    );
    assert_eq!(
        decode_derived_index_payload(below_encoded).expect("below-threshold TEXT decodes"),
        below_threshold
    );

    let at_threshold = "A".repeat(4096);
    let at_encoded = encode_derived_index_payload(&at_threshold);
    let turso::Value::Blob(ref blob) = at_encoded else {
        panic!("4096-byte repetitive payload must compress into BLOB");
    };
    assert_eq!(&blob[..8], LZ4_MAGIC);
    assert!(
        blob.len() < at_threshold.len(),
        "compressed blob ({}) must be smaller than raw payload ({})",
        blob.len(),
        at_threshold.len()
    );
    assert_eq!(
        decode_derived_index_payload(at_encoded).expect("at-threshold BLOB decodes"),
        at_threshold
    );

    let incompressible = pseudo_random_ascii(16 * 1024);
    let incompressible_encoded = encode_derived_index_payload(&incompressible);
    assert!(
        matches!(incompressible_encoded, turso::Value::Text(ref text) if text == &incompressible),
        "incompressible payload >= 4 KiB must fall back to plain TEXT without expansion"
    );
    assert_eq!(
        decode_derived_index_payload(incompressible_encoded).expect("incompressible TEXT decodes"),
        incompressible
    );

    let legacy_large_text = "{\"legacy\":\"plain-text-row\"},".repeat(800);
    assert!(legacy_large_text.len() > 16 * 1024);
    assert_eq!(
        decode_derived_index_payload(turso::Value::Text(legacy_large_text.clone()))
            .expect("legacy large plain TEXT decodes identically"),
        legacy_large_text
    );

    assert_eq!(
        decode_derived_index_payload(lz4_blob(0, &[]))
            .expect("zero-length USDHLZ41 blob with empty body decodes to empty string"),
        ""
    );
}

#[test]
fn repetitive_payloads_round_trip_across_overlapping_rle_and_extended_lengths() {
    let single_byte_rle = "A".repeat(20_000);
    let multi_byte_rle = "ABC".repeat(10_000);
    let extended_literals_and_match = format!("{}{}", pseudo_random_ascii(1024), "Z".repeat(8_000));
    let utf8_json = "{\"name\":\"Mur intérieur Ω 建築\",\"category\":\"Walls\"},".repeat(400);

    for (label, payload) in [
        ("single_byte_rle", single_byte_rle),
        ("multi_byte_rle", multi_byte_rle),
        ("extended_literals_and_match", extended_literals_and_match),
        ("utf8_json", utf8_json),
    ] {
        let encoded = encode_derived_index_payload(&payload);
        let turso::Value::Blob(ref bytes) = encoded else {
            panic!("{label} should compress into a USDHLZ41 BLOB");
        };
        assert_eq!(&bytes[..8], LZ4_MAGIC, "{label} magic header");
        assert!(
            bytes.len() < payload.len(),
            "{label} blob ({}) should be smaller than raw ({})",
            bytes.len(),
            payload.len()
        );
        let decoded = decode_derived_index_payload(encoded)
            .unwrap_or_else(|err| panic!("{label} must decode cleanly: {err:#}"));
        assert_eq!(decoded, payload, "{label} round-trip mismatch");
    }
}

#[test]
fn crafted_two_gib_header_and_flipped_length_bit_reject_before_allocation() {
    let started = Instant::now();
    let crafted_17_byte = lz4_blob(TWO_GIB_U64, &[0x00]);
    let err = decode_derived_index_payload(crafted_17_byte)
        .expect_err("17-byte USDHLZ41 blob declaring 2 GiB must be rejected");
    let elapsed = started.elapsed();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("corrupt LZ4 payload") && msg.contains("exceeds maximum expansion"),
        "expected pre-allocation expansion-bound rejection, got: {msg}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "crafted 2 GiB header rejection should be instantaneous, took {elapsed:?}"
    );

    let sample = "{\"field\":\"repeated-engineering-value\"},".repeat(600);
    let turso::Value::Blob(mut tampered) = encode_derived_index_payload(&sample) else {
        panic!("sample payload must compress into BLOB");
    };
    tampered[11] ^= 0x40;
    let flip_err = decode_derived_index_payload(turso::Value::Blob(tampered))
        .expect_err("bit-30 flip in header length must be rejected");
    let flip_msg = format!("{flip_err:#}");
    assert!(
        flip_msg.contains("corrupt LZ4 payload") && flip_msg.contains("exceeds maximum expansion"),
        "expected expansion-bound rejection on flipped length bit, got: {flip_msg}"
    );

    let empty_body_err = decode_derived_index_payload(lz4_blob(1, &[]))
        .expect_err("empty compressed body declaring non-zero output must be rejected");
    let empty_body_msg = format!("{empty_body_err:#}");
    assert!(
        empty_body_msg.contains("exceeds maximum expansion"),
        "expected expansion-bound rejection for empty body, got: {empty_body_msg}"
    );
}

#[test]
fn malformed_lz4_streams_and_invalid_column_types_return_errors() {
    let cases: [(&str, turso::Value, &str); 16] = [
        (
            "bad_magic",
            turso::Value::Blob(b"NOTLZ4!!\x00\x00\x00\x00\x00\x00\x00\x00".to_vec()),
            "invalid magic header",
        ),
        (
            "short_header",
            turso::Value::Blob(b"USDHLZ41\x00\x00".to_vec()),
            "invalid magic header",
        ),
        (
            "above_two_gib_ceiling",
            lz4_blob(TWO_GIB_U64 + 1, &[0x00]),
            "exceeds ceiling",
        ),
        (
            "u64_max_length",
            lz4_blob(u64::MAX, &[0x00]),
            "exceeds ceiling",
        ),
        (
            "trailing_match_nibble_after_literals",
            lz4_blob(4, &[0x45, b'a', b'b', b'c', b'd']),
            "truncated match sequence at end of stream",
        ),
        (
            "trailing_match_nibble_zero_literals",
            lz4_blob(0, &[0x01]),
            "truncated match sequence at end of stream",
        ),
        (
            "zero_match_offset",
            lz4_blob(8, &[0x40, b'a', b'b', b'c', b'd', 0x00, 0x00]),
            "invalid match offset 0",
        ),
        (
            "out_of_bounds_match_offset",
            lz4_blob(8, &[0x40, b'a', b'b', b'c', b'd', 0x05, 0x00]),
            "invalid match offset 5",
        ),
        (
            "truncated_match_offset",
            lz4_blob(8, &[0x40, b'a', b'b', b'c', b'd', 0x01]),
            "truncated match offset",
        ),
        (
            "truncated_extended_literal_length",
            lz4_blob(300, &[0xf0, 0xff]),
            "truncated literal length",
        ),
        (
            "literal_slice_out_of_bounds",
            lz4_blob(10, &[0xa0, b'a', b'b']),
            "literal slice out of bounds",
        ),
        (
            "literal_output_exceeds_expected",
            lz4_blob(2, &[0x40, b'a', b'b', b'c', b'd']),
            "decompressed literal output exceeds expected length",
        ),
        (
            "truncated_extended_match_length",
            lz4_blob(300, &[0x4f, b'a', b'b', b'c', b'd', 0x04, 0x00, 0xff]),
            "truncated match length",
        ),
        (
            "match_output_exceeds_expected",
            lz4_blob(7, &[0x40, b'a', b'b', b'c', b'd', 0x04, 0x00]),
            "decompressed match output exceeds expected length",
        ),
        (
            "invalid_utf8_output",
            lz4_blob(4, &[0x40, 0xff, 0xfe, 0xfd, 0xfc]),
            "invalid UTF-8",
        ),
        (
            "unexpected_integer_column",
            turso::Value::Integer(42),
            "expected TEXT or BLOB",
        ),
    ];

    for (label, value, expected_fragment) in cases {
        let Err(err) = decode_derived_index_payload(value) else {
            panic!("{label} unexpectedly succeeded");
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains(expected_fragment),
            "{label}: expected error containing '{expected_fragment}', got '{msg}'"
        );
    }

    let short_output_err =
        decode_derived_index_payload(lz4_blob(6, &[0x40, b'a', b'b', b'c', b'd']))
            .expect_err("under-length decoded output must be rejected");
    let short_output_msg = format!("{short_output_err:#}");
    assert!(
        short_output_msg.contains("does not match expected 6"),
        "expected length-mismatch error, got '{short_output_msg}'"
    );
}

#[test]
fn crafted_two_gib_blob_recovers_surgically_and_legacy_large_text_hits_cache() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let (canonical_index, expected_provenance) =
            extract_large_fixture_index(dir.path(), "git:commit-codec-recovery");
        let raw_json = serde_json::to_string(&canonical_index).expect("index serializes");
        assert!(
            raw_json.len() > 16 * 1024,
            "fixture JSON must exceed 16 KiB to exercise legacy large TEXT and LZ4 compression"
        );

        let preserved_snapshot = snapshot("commit-preserved", "snap-preserved", "intact", 7);
        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens");
            store
                .put_snapshot(&preserved_snapshot)
                .await
                .expect("historical snapshot persists");
            store
                .put_derived_index(&canonical_index, None)
                .await
                .expect("derived index persists");

            // Overwrite index_json with legacy large plain TEXT and confirm warm cache hit.
            store
                .connection()
                .execute(
                    "UPDATE derived_indices SET index_json = ?1 WHERE index_id = ?2",
                    turso::params![
                        turso::Value::Text(raw_json),
                        canonical_index.index_id.to_hex()
                    ],
                )
                .await
                .expect("legacy plain TEXT row writes");
        }

        let legacy_hit = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            panic!("legacy large plain TEXT row must hit CachedTurso without rebuilding")
        })
        .await
        .expect("legacy plain TEXT row loads");
        assert_eq!(legacy_hit.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(legacy_hit.index, canonical_index);

        // Tamper index_json with a 17-byte crafted USDHLZ41 blob declaring 2 GiB.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for 2 GiB header tamper");
            store
                .connection()
                .execute(
                    "UPDATE derived_indices SET index_json = ?1 WHERE index_id = ?2",
                    turso::params![
                        lz4_blob(TWO_GIB_U64, &[0x00]),
                        canonical_index.index_id.to_hex()
                    ],
                )
                .await
                .expect("crafted 2 GiB header blob writes");
        }

        let repaired = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("crafted 2 GiB blob must trigger surgical purge and clean rebuild");
        assert_eq!(repaired.source, DerivedIndexLoadSource::RebuiltIntoTurso);
        assert_eq!(repaired.index, canonical_index);

        // Verify surgical purge preserved committed snapshots completely intact.
        let store = TursoSemanticStore::open(&db_path)
            .await
            .expect("store reopens after surgical repair");
        let reloaded_snapshot = store
            .get_snapshot(&preserved_snapshot.snapshot_id)
            .await
            .expect("snapshot query succeeds")
            .expect("committed snapshot must survive surgical derived-index purge");
        assert_eq!(reloaded_snapshot.entities, preserved_snapshot.entities);
    });
}

#[test]
fn in_place_header_lz4_codec_preserves_wire_header_and_multi_megabyte_roundtrip() {
    let chunk =
        "{\"prim\":\"/SceneRoot/Member_01/Wall\",\"category\":\"Walls\",\"level\":\"L01\"},";
    let large_payload = chunk.repeat(80_000);
    assert!(large_payload.len() > 5 * 1024 * 1024);

    let encoded = encode_derived_index_payload(&large_payload);
    let turso::Value::Blob(ref bytes) = encoded else {
        panic!("multi-megabyte repetitive JSON must encode into a USDHLZ41 BLOB");
    };
    assert_eq!(&bytes[..8], LZ4_MAGIC);
    let header_len = u64::from_le_bytes(bytes[8..16].try_into().expect("8-byte header length"));
    assert_eq!(header_len as usize, large_payload.len());
    assert!(
        bytes.len() < large_payload.len() / 5,
        "repetitive multi-megabyte JSON should compress strongly"
    );

    let decoded = decode_derived_index_payload(encoded).expect("multi-megabyte blob decodes");
    assert_eq!(decoded, large_payload);
}
