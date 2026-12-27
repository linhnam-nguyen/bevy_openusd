use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use openusd::usd::Stage;
use usd_model::{
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    EngineeringEntityKey, EngineeringRole, HashDigest, RuntimeOccurrenceRef,
    SemanticIndexProvenance, SourceDocumentScope,
};
use usd_semantic::{
    DerivedExtractionInput, SemanticConfig, SemanticExtractor, compute_derived_provenance,
};

use super::super::TursoSemanticStore;
use super::runtime;
use crate::semantic::store::{
    DerivedIndexLoadSource, DerivedStoreOpenStatus, SemanticStore, get_or_rebuild_derived_index,
};

const RICH_DERIVED_STAGE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 10
)

def Xform "Root"
{
    def Scope "Types"
    {
        def Xform "BoltType" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "type"
                    string id = "bolt-type-m16"
                    string name = "Hex Bolt M16"
                }
            }
        )
        {
        }
    }

    def Xform "PumpAssembly" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "pump-001"
                string name = "Main Pump"
            }
        }
    )
    {
        double customFlowRate.timeSamples = {
            0: 12.5,
            10: 18.75,
        }
        rel material:binding = </Root/Materials/Steel>

        def Mesh "Housing"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }

        def Mesh "Impeller"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
        }
    }

    def Scope "Materials"
    {
        def Material "Steel"
        {
        }
    }

    def Xform "CollidingA" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "dup-id-99"
            }
        }
    )
    {
    }

    def Xform "CollidingB" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "dup-id-99"
            }
        }
    )
    {
    }
}
"#;

fn build_hundred_bolts_usda() -> String {
    let mut output = String::from(
        r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 24
)

def Xform "Root"
{
    def Scope "Types"
    {
        def Xform "BoltType" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "type"
                    string id = "bolt-type-m16"
                    string name = "Hex Bolt M16"
                }
            }
        )
        {
        }
    }

    def Xform "PumpAssembly" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "pump-001"
                string name = "Main Pump"
            }
        }
    )
    {
        double customFlowRate.timeSamples = {
            0: 10.0,
            24: 20.0,
        }
        rel material:binding = </Root/Materials/Steel>

        def Mesh "Housing"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }

        def Mesh "Impeller"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
        }
    }

    def Scope "Materials"
    {
        def Material "Steel"
        {
        }
    }

    def Xform "CollisionOne" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "collision-id"
            }
        }
    )
    {
    }

    def Xform "CollisionTwo" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "collision-id"
            }
        }
    )
    {
    }
"#,
    );
    for idx in 0..100_u32 {
        output.push_str(&format!(
            r#"
    def Xform "Bolt_{idx:03}" (
        inherits = </Root/Types/BoltType>
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "bolt-{idx:03}"
            }}
        }}
    )
    {{
        double3 xformOp:translate = ({idx}, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }}
"#
        ));
    }
    output.push_str("}\n");
    output
}

fn extract_from_usda_file(
    path: &Path,
    revision_id: &str,
    is_dirty_working: bool,
    config: &SemanticConfig,
    runtime_occurrence_bindings: BTreeMap<String, Vec<RuntimeOccurrenceRef>>,
) -> (DerivedSemanticIndex, SemanticIndexProvenance) {
    let bytes = fs::read(path).expect("USD fixture reads");
    let source_proof_hash = HashDigest::new(*blake3::hash(&bytes).as_bytes());
    let stage = Stage::open(&path.to_string_lossy()).expect("USD fixture opens");
    let input = DerivedExtractionInput {
        source_scope: SourceDocumentScope::try_new("model:plant-a").expect("valid scope"),
        source_proof_hash,
        revision_id: revision_id.to_owned(),
        is_dirty_working,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: path.parent().map(Path::to_path_buf),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings,
    };
    let provenance = compute_derived_provenance(&input, config);
    let extracted = SemanticExtractor::new(config.clone())
        .extract_derived_index(&stage, &input)
        .expect("derived index extracts");
    (extracted, provenance)
}

#[test]
fn derived_index_round_trips_rich_entities_types_occurrences_and_dependencies() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let stage_path = dir.path().join("plant.usda");
        fs::write(&stage_path, build_hundred_bolts_usda()).expect("plant fixture writes");

        let mut runtime_bindings = BTreeMap::new();
        runtime_bindings.insert(
            "/Root/PumpAssembly/Housing".to_owned(),
            vec![
                RuntimeOccurrenceRef::PrimPath {
                    prim_path: "/Root/PumpAssembly/Housing".to_owned(),
                },
                RuntimeOccurrenceRef::SceneMember {
                    member_id: "member-pump-a".to_owned(),
                    local_prim_path: "/PumpAssembly/Housing".to_owned(),
                },
            ],
        );

        let config = SemanticConfig::default();
        let (extracted, expected_provenance) =
            extract_from_usda_file(&stage_path, "git:abc123", false, &config, runtime_bindings);

        assert!(extracted.has_identity_collisions());
        assert_eq!(extracted.stage_units.meters_per_unit, 1.0);
        assert_eq!(extracted.stage_units.up_axis, "Z");
        assert_eq!(extracted.stage_units.time_codes_per_second, Some(24.0));

        let pump_key = EngineeringEntityKey::try_new(
            SourceDocumentScope::try_new("model:plant-a").unwrap(),
            "revit",
            EngineeringRole::Instance,
            "pump-001",
        )
        .unwrap();
        let pump_occurrences: Vec<_> = extracted
            .physical_occurrences
            .values()
            .filter(|occ| {
                matches!(
                    &occ.binding,
                    usd_model::OccurrenceEngineeringBinding::VerifiedInstance { key }
                        if key == &pump_key
                ) || occ.owning_engineering_key.as_ref() == Some(&pump_key)
            })
            .collect();
        assert!(
            pump_occurrences.len() >= 3,
            "multi-mesh pump must own root and both child mesh occurrences"
        );

        let bolt_type_key = EngineeringEntityKey::try_new(
            SourceDocumentScope::try_new("model:plant-a").unwrap(),
            "revit",
            EngineeringRole::Type,
            "bolt-type-m16",
        )
        .unwrap();
        let bolt_type = extracted
            .engineering_types
            .get(&bolt_type_key)
            .expect("shared bolt type exists");
        assert_eq!(bolt_type.instance_keys.len(), 100);

        let mut store = TursoSemanticStore::open_memory()
            .await
            .expect("in-memory store opens");
        store
            .put_derived_index(&extracted)
            .await
            .expect("derived index persists");
        // Idempotent re-put succeeds cleanly.
        store
            .put_derived_index(&extracted)
            .await
            .expect("identical derived index re-put is idempotent");

        let loaded = store
            .get_derived_index(&expected_provenance)
            .await
            .expect("derived index loads")
            .expect("derived index hits cache");
        assert_eq!(loaded, extracted);

        // Verify relational index tables were populated with exact expected rows.
        let index_id = extracted.index_id.to_hex();
        let type_instance_rows = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM derived_type_instances WHERE index_id = ?1 AND type_key = ?2",
                turso::params![index_id.clone(), bolt_type_key.to_entity_key().0],
            )
            .await
            .expect("type instance count queries")
            .next()
            .await
            .expect("type instance count reads")
            .expect("type instance count exists")
            .get::<i64>(0)
            .expect("type instance count decodes");
        assert_eq!(type_instance_rows, 100);

        let member_ref_key = RuntimeOccurrenceRef::SceneMember {
            member_id: "member-pump-a".to_owned(),
            local_prim_path: "/PumpAssembly/Housing".to_owned(),
        }
        .to_canonical_key();
        let runtime_map_rows = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM derived_runtime_occurrence_map WHERE index_id = ?1 AND runtime_ref_key = ?2",
                turso::params![index_id.clone(), member_ref_key],
            )
            .await
            .expect("runtime occurrence map queries")
            .next()
            .await
            .expect("runtime occurrence map reads")
            .expect("runtime occurrence map exists")
            .get::<i64>(0)
            .expect("runtime occurrence map decodes");
        assert_eq!(runtime_map_rows, 1);

        let dep_rows = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM derived_dependencies WHERE index_id = ?1",
                turso::params![index_id],
            )
            .await
            .expect("dependency count queries")
            .next()
            .await
            .expect("dependency count reads")
            .expect("dependency count exists")
            .get::<i64>(0)
            .expect("dependency count decodes");
        assert_eq!(dep_rows as usize, extracted.dependencies.len());

        // Conflicting payload under the same index_id must be rejected.
        let mut conflicting = extracted.clone();
        conflicting.stage_units.up_axis = "Y".to_owned();
        let conflict_err = store
            .put_derived_index(&conflicting)
            .await
            .expect_err("conflicting derived index payload must fail");
        assert!(
            conflict_err.to_string().contains("conflicting payload"),
            "unexpected conflict error: {conflict_err:#}"
        );
    });
}

#[test]
fn derived_index_provenance_fencing_rejects_every_stale_dimension() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let stage_path = dir.path().join("fence.usda");
        fs::write(&stage_path, RICH_DERIVED_STAGE_USDA).expect("fixture writes");

        let config = SemanticConfig::default();
        let (clean_index, clean_provenance) =
            extract_from_usda_file(&stage_path, "git:rev-1", false, &config, BTreeMap::new());
        let (dirty_index, dirty_provenance) =
            extract_from_usda_file(&stage_path, "git:rev-1", true, &config, BTreeMap::new());

        let mut store = TursoSemanticStore::open_memory()
            .await
            .expect("in-memory store opens");
        store
            .put_derived_index(&clean_index)
            .await
            .expect("clean index persists");
        store
            .put_derived_index(&dirty_index)
            .await
            .expect("dirty index persists alongside clean index");

        assert_eq!(
            store
                .get_derived_index(&clean_provenance)
                .await
                .expect("clean query succeeds"),
            Some(clean_index)
        );
        assert_eq!(
            store
                .get_derived_index(&dirty_provenance)
                .await
                .expect("dirty query succeeds"),
            Some(dirty_index)
        );

        let mut stale_cases = Vec::new();

        let mut diff_source = clean_provenance.clone();
        diff_source.source_proof_hash = HashDigest::new([0xaa; HashDigest::BYTE_LEN]);
        stale_cases.push(("source_proof_hash", diff_source));

        let mut diff_revision = clean_provenance.clone();
        diff_revision.revision_id = "git:rev-2".to_owned();
        stale_cases.push(("revision_id", diff_revision));

        let mut diff_profile_id = clean_provenance.clone();
        diff_profile_id.profile_id = Some("revit_hoops_cad".to_owned());
        stale_cases.push(("profile_id", diff_profile_id));

        let mut diff_profile_version = clean_provenance.clone();
        diff_profile_version.profile_version = Some("1.0.0".to_owned());
        stale_cases.push(("profile_version", diff_profile_version));

        let mut diff_profile_hash = clean_provenance.clone();
        diff_profile_hash.profile_hash = Some(HashDigest::new([0xbb; HashDigest::BYTE_LEN]));
        stale_cases.push(("profile_hash", diff_profile_hash));

        let mut diff_config = clean_provenance.clone();
        diff_config.config_hash = HashDigest::new([0xcc; HashDigest::BYTE_LEN]);
        stale_cases.push(("config_hash", diff_config));

        let mut diff_recipe = clean_provenance.clone();
        diff_recipe.extraction_recipe_version = DERIVED_EXTRACTION_RECIPE_VERSION + 1;
        stale_cases.push(("extraction_recipe_version", diff_recipe));

        let mut diff_schema = clean_provenance.clone();
        diff_schema.schema_version = DERIVED_INDEX_SCHEMA_VERSION + 1;
        stale_cases.push(("schema_version", diff_schema));

        for (dimension, stale_provenance) in stale_cases {
            let hit = store
                .get_derived_index(&stale_provenance)
                .await
                .unwrap_or_else(|err| panic!("query for stale {dimension} failed: {err}"));
            assert!(
                hit.is_none(),
                "stale provenance dimension '{dimension}' must miss the cache"
            );
        }
    });
}

#[test]
fn corrupt_deleted_and_tampered_turso_db_rebuild_identically_without_touching_canonical_usd() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");
        let original_usda_bytes = fs::read(&canonical_usda).expect("canonical USD reads");

        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-1",
            false,
            &config,
            BTreeMap::new(),
        );

        // 1. Missing DB -> builds and persists into Turso.
        let rebuild_calls = AtomicUsize::new(0);
        let first = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            rebuild_calls.fetch_add(1, Ordering::SeqCst);
            Ok(canonical_index.clone())
        })
        .await
        .expect("initial load builds cache");
        assert_eq!(first.source, DerivedIndexLoadSource::RebuiltIntoTurso);
        assert_eq!(first.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 1);

        // 2. Subsequent call hits Turso cache without calling rebuild.
        let cached = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            rebuild_calls.fetch_add(1, Ordering::SeqCst);
            Ok(canonical_index.clone())
        })
        .await
        .expect("cached load succeeds");
        assert_eq!(cached.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(cached.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 1);

        // 3. Corrupt the on-disk Turso DB file with garbage bytes.
        fs::write(
            &db_path,
            b"not a valid turso database header\x00\xff\xfe\xfd",
        )
        .expect("corrupt bytes write");
        let (store, status) = TursoSemanticStore::open_or_rebuild(&db_path)
            .await
            .expect("open_or_rebuild recovers from corrupt file");
        assert_eq!(status, DerivedStoreOpenStatus::RebuiltAfterCorruption);
        drop(store);

        // Rewrite garbage again and verify get_or_rebuild_derived_index recovers end-to-end.
        fs::write(&db_path, b"corrupted derived cache payload").expect("corrupt bytes rewrite");
        let rebuilt_after_corrupt =
            get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
                rebuild_calls.fetch_add(1, Ordering::SeqCst);
                Ok(canonical_index.clone())
            })
            .await
            .expect("corrupt DB recovers cleanly");
        assert_eq!(
            rebuilt_after_corrupt.source,
            DerivedIndexLoadSource::RebuiltIntoTurso
        );
        assert_eq!(rebuilt_after_corrupt.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 2);

        // 4. Delete the DB file completely and verify clean rebuild.
        fs::remove_file(&db_path).expect("derived DB removes");
        let rebuilt_after_delete =
            get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
                rebuild_calls.fetch_add(1, Ordering::SeqCst);
                Ok(canonical_index.clone())
            })
            .await
            .expect("deleted DB rebuilds cleanly");
        assert_eq!(
            rebuilt_after_delete.source,
            DerivedIndexLoadSource::RebuiltIntoTurso
        );
        assert_eq!(rebuilt_after_delete.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 3);

        // 5. Tamper with a derived relational SQL table inside the valid DB.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for tampering test");
            store
                .connection()
                .execute("DELETE FROM derived_occurrences", ())
                .await
                .expect("tampering delete executes");
            let tamper_err = store
                .get_derived_index(&expected_provenance)
                .await
                .expect_err("tampered relational table must fail integrity verification");
            assert!(
                tamper_err.to_string().contains("derived_occurrences"),
                "expected derived_occurrences mismatch error, got: {tamper_err:#}"
            );
        }

        let rebuilt_after_tamper =
            get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
                rebuild_calls.fetch_add(1, Ordering::SeqCst);
                Ok(canonical_index.clone())
            })
            .await
            .expect("tampered DB rebuilds cleanly");
        assert_eq!(
            rebuilt_after_tamper.source,
            DerivedIndexLoadSource::RebuiltIntoTurso
        );
        assert_eq!(rebuilt_after_tamper.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 4);

        // Verify repaired cache now hits cleanly again.
        let cached_after_repair =
            get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
                rebuild_calls.fetch_add(1, Ordering::SeqCst);
                Ok(canonical_index.clone())
            })
            .await
            .expect("repaired cache hits");
        assert_eq!(
            cached_after_repair.source,
            DerivedIndexLoadSource::CachedTurso
        );
        assert_eq!(cached_after_repair.index, canonical_index);
        assert_eq!(rebuild_calls.load(Ordering::SeqCst), 4);

        // Canonical USD file bytes must remain 100% untouched throughout.
        assert_eq!(
            fs::read(&canonical_usda).expect("canonical USD re-reads"),
            original_usda_bytes
        );
    });
}

#[test]
fn unavailable_turso_path_falls_back_to_canonical_and_provenance_mismatch_fails_closed() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");

        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-2",
            false,
            &config,
            BTreeMap::new(),
        );

        // Point DB path to an existing directory so Turso cannot open a regular file there.
        let unavailable_db_dir = dir.path().join("not_a_db_file");
        fs::create_dir_all(&unavailable_db_dir).expect("directory creates");

        let fallback =
            get_or_rebuild_derived_index(&unavailable_db_dir, &expected_provenance, || async {
                Ok(canonical_index.clone())
            })
            .await
            .expect("unavailable DB path must fall back canonically without failing");
        assert!(
            matches!(
                fallback.source,
                DerivedIndexLoadSource::CanonicalFallback { .. }
            ),
            "expected CanonicalFallback, got {:?}",
            fallback.source
        );
        assert_eq!(fallback.index, canonical_index);
        assert!(
            unavailable_db_dir.is_dir(),
            "directory at unavailable DB path must never be removed"
        );

        // Provenance mismatch returned by rebuild must fail closed.
        let mut wrong_provenance = expected_provenance.clone();
        wrong_provenance.revision_id = "git:wrong-revision".to_owned();
        let mismatch_err = get_or_rebuild_derived_index(
            &dir.path().join("strict.db"),
            &wrong_provenance,
            || async { Ok(canonical_index.clone()) },
        )
        .await
        .expect_err("mismatched rebuild provenance must fail closed");
        assert!(
            mismatch_err
                .to_string()
                .contains("provenance does not match"),
            "unexpected mismatch error: {mismatch_err:#}"
        );
    });
}

#[test]
fn surgical_derived_row_repair_and_write_conflict_preserve_historical_snapshots() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");

        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-preserve",
            false,
            &config,
            BTreeMap::new(),
        );
        let historical_snapshot =
            super::snapshot("commit-preserve", "snapshot-preserve", "keep me", 42);

        // Seed both a historical SemanticSnapshot and a DerivedSemanticIndex in the shared DB.
        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("shared store opens");
            store
                .put_snapshot(&historical_snapshot)
                .await
                .expect("historical snapshot persists");
            store
                .put_derived_index(&canonical_index)
                .await
                .expect("derived index persists");
            // Corrupt only a derived relational table row inside the otherwise healthy DB.
            store
                .connection()
                .execute("DELETE FROM derived_occurrences", ())
                .await
                .expect("derived_occurrences tamper executes");
        }

        // Surgical repair must restore the derived index AND keep the historical snapshot intact.
        let repaired = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("surgical repair succeeds");
        assert_eq!(repaired.source, DerivedIndexLoadSource::RebuiltIntoTurso);
        assert_eq!(repaired.index, canonical_index);

        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("shared store reopens after surgical repair");
            let preserved = store
                .get_snapshot(&historical_snapshot.snapshot_id)
                .await
                .expect("historical snapshot query succeeds")
                .expect("historical snapshot must survive surgical derived-row repair");
            assert_eq!(preserved.snapshot_id, historical_snapshot.snapshot_id);
            assert_eq!(preserved.entities, historical_snapshot.entities);
        }

        // Seed a conflicting derived_indices row sharing the same index_id under a different
        // provenance so get_derived_index misses and put_derived_index hits a payload conflict.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("shared store opens for conflict setup");
            store
                .connection()
                .execute(
                    "UPDATE derived_indices
                        SET revision_id = 'git:other-rev',
                            index_json = '{\"conflicting\":true}'
                      WHERE index_id = ?1",
                    turso::params![canonical_index.index_id.to_hex()],
                )
                .await
                .expect("conflict row update succeeds");
        }

        let fallback = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("payload conflict must fall back canonically without deleting DB");
        assert!(
            matches!(
                fallback.source,
                DerivedIndexLoadSource::CanonicalFallback { .. }
            ),
            "expected CanonicalFallback on payload conflict, got {:?}",
            fallback.source
        );
        assert_eq!(fallback.index, canonical_index);

        // Historical snapshot must STILL be intact after the non-corruption write failure.
        let store = TursoSemanticStore::open(&db_path)
            .await
            .expect("shared store reopens after conflict fallback");
        let still_preserved = store
            .get_snapshot(&historical_snapshot.snapshot_id)
            .await
            .expect("historical snapshot query succeeds after conflict")
            .expect("historical snapshot must survive write-conflict fallback");
        assert_eq!(still_preserved.snapshot_id, historical_snapshot.snapshot_id);
    });
}

#[test]
fn symlink_at_derived_database_path_is_refused_without_touching_target() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let sentinel_target = dir.path().join("sentinel.txt");
        let sentinel_bytes = b"canonical sentinel bytes must never be overwritten";
        fs::write(&sentinel_target, sentinel_bytes).expect("sentinel writes");

        let symlink_path = dir.path().join("semantic-snapshots.db");
        #[cfg(windows)]
        let symlink_result = std::os::windows::fs::symlink_file(&sentinel_target, &symlink_path);
        #[cfg(unix)]
        let symlink_result = std::os::unix::fs::symlink(&sentinel_target, &symlink_path);

        if let Err(err) = symlink_result {
            // Unprivileged Windows hosts may deny symlink creation (ERROR_PRIVILEGE_NOT_HELD).
            eprintln!("skipping symlink creation test on host without symlink privilege: {err}");
            return;
        }

        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");
        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-symlink",
            false,
            &config,
            BTreeMap::new(),
        );

        let open_err = TursoSemanticStore::open_or_rebuild(&symlink_path)
            .await
            .err()
            .expect("open_or_rebuild must refuse symlink database path");
        assert!(
            open_err.to_string().contains("symlink"),
            "expected symlink refusal error, got: {open_err:#}"
        );

        let outcome = get_or_rebuild_derived_index(&symlink_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("symlink refusal must fall back canonically");
        assert!(matches!(
            outcome.source,
            DerivedIndexLoadSource::CanonicalFallback { .. }
        ));
        assert_eq!(outcome.index, canonical_index);
        assert_eq!(
            fs::read(&sentinel_target).expect("sentinel re-reads"),
            sentinel_bytes,
            "symlink target must remain completely untouched"
        );
    });
}

#[test]
fn transient_or_access_errors_and_readonly_v5_database_preserve_historical_snapshots() {
    use super::super::is_transient_or_access_error;

    // 1. Unit-verify transient/access vs corruption classification.
    assert!(is_transient_or_access_error(&anyhow::anyhow!(
        "database is locked"
    )));
    assert!(is_transient_or_access_error(&anyhow::anyhow!(
        "SQLITE_BUSY: database table is locked"
    )));
    assert!(is_transient_or_access_error(&anyhow::anyhow!(
        "attempt to write a readonly database"
    )));
    assert!(is_transient_or_access_error(&anyhow::Error::new(
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied")
    )));
    assert!(!is_transient_or_access_error(&anyhow::anyhow!(
        "file is not a database"
    )));
    assert!(!is_transient_or_access_error(&anyhow::anyhow!(
        "database disk image is malformed"
    )));

    struct ReadOnlyGuard(std::path::PathBuf);
    impl Drop for ReadOnlyGuard {
        fn drop(&mut self) {
            if let Ok(meta) = fs::metadata(&self.0) {
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                let _ = fs::set_permissions(&self.0, perms);
            }
        }
    }

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");

        let config = SemanticConfig::default();
        let (cached_index, cached_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:readonly-v5-hit",
            false,
            &config,
            BTreeMap::new(),
        );
        let (uncached_index, uncached_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:readonly-v5-miss",
            false,
            &config,
            BTreeMap::new(),
        );
        let historical_snapshot =
            super::snapshot("readonly-commit", "snapshot-readonly", "preserve", 9);

        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("v5 store opens for seeding");
            store
                .put_snapshot(&historical_snapshot)
                .await
                .expect("historical snapshot persists");
            store
                .put_derived_index(&cached_index)
                .await
                .expect("derived index persists");
        }

        // (a) Opening an already-v5 database performs zero schema writes and hits CachedTurso.
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let db_bytes_before_reopen = fs::read(&db_path).expect("db bytes read before reopen");
        let wal_bytes_before_reopen = fs::read(&wal_path).ok();
        let hit = get_or_rebuild_derived_index(&db_path, &cached_provenance, || async {
            panic!("already-v5 cache hit must not rebuild")
        })
        .await
        .expect("already-v5 cache hit succeeds");
        assert_eq!(hit.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(hit.index, cached_index);
        assert_eq!(
            fs::read(&db_path).expect("db bytes read after reopen"),
            db_bytes_before_reopen,
            "opening an already-v5 database and reading a cached index must not write to the DB file"
        );
        assert_eq!(
            fs::read(&wal_path).ok(),
            wal_bytes_before_reopen,
            "opening an already-v5 database and reading a cached index must not append WAL bytes"
        );

        // (b) Mark the on-disk v5 database read-only with RAII cleanup before TempDir drops.
        let mut perms = fs::metadata(&db_path)
            .expect("db metadata reads")
            .permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_path, perms).expect("db set read-only");
        let readonly_guard = ReadOnlyGuard(db_path.clone());

        // Reading a read-only v5 DB either hits CachedTurso (if OS allows read-only open) or
        // falls back canonically on PermissionDenied without deleting the DB file.
        let readonly_hit = get_or_rebuild_derived_index(&db_path, &cached_provenance, || async {
            Ok(cached_index.clone())
        })
        .await
        .expect("read-only v5 lookup must succeed cleanly");
        assert!(
            matches!(
                readonly_hit.source,
                DerivedIndexLoadSource::CachedTurso
                    | DerivedIndexLoadSource::CanonicalFallback { .. }
            ),
            "read-only v5 lookup must never rebuild/unlink DB, got {:?}",
            readonly_hit.source
        );
        assert_eq!(readonly_hit.index, cached_index);
        assert!(
            db_path.is_file(),
            "read-only DB file must never be deleted on read-only open"
        );

        // Cache miss on the read-only DB must fall back canonically WITHOUT deleting the DB file.
        let miss = get_or_rebuild_derived_index(&db_path, &uncached_provenance, || async {
            Ok(uncached_index.clone())
        })
        .await
        .expect("read-only v5 cache miss must fall back canonically");
        assert!(
            matches!(
                miss.source,
                DerivedIndexLoadSource::CanonicalFallback { .. }
            ),
            "expected CanonicalFallback on read-only DB write, got {:?}",
            miss.source
        );
        assert_eq!(miss.index, uncached_index);
        assert!(
            db_path.is_file(),
            "read-only DB file must never be deleted on access error"
        );

        // Restore write permissions and verify both historical snapshot and cached derived index survive intact.
        drop(readonly_guard);
        let store = TursoSemanticStore::open(&db_path)
            .await
            .expect("store reopens after restoring permissions");
        let preserved = store
            .get_snapshot(&historical_snapshot.snapshot_id)
            .await
            .expect("historical snapshot query succeeds")
            .expect("historical snapshot must survive read-only fallback");
        assert_eq!(preserved.snapshot_id, historical_snapshot.snapshot_id);
        assert_eq!(preserved.entities, historical_snapshot.entities);
        let preserved_derived = store
            .get_derived_index(&cached_provenance)
            .await
            .expect("cached derived index query succeeds after restoring permissions")
            .expect("cached derived index must survive read-only fallback");
        assert_eq!(preserved_derived, cached_index);
    });
}

#[test]
fn corrupt_database_in_busy_readonly_named_directory_still_rebuilds_cleanly() {
    use super::super::is_transient_or_access_error;

    // Outer path-bearing context mentioning "busy" and "readonly" must NOT mask root corruption.
    let wrapped_corrupt = anyhow::anyhow!("file is not a database").context(
        "opening Turso semantic store at C:/projects/busy-readonly-clinic/semantic-snapshots.db",
    );
    assert!(
        !is_transient_or_access_error(&wrapped_corrupt),
        "outer directory names containing 'busy' or 'readonly' must not misclassify corruption"
    );

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let clinic_dir = dir.path().join("busy-readonly-clinic");
        fs::create_dir_all(&clinic_dir).expect("directory creates");
        let corrupt_db = clinic_dir.join("semantic-snapshots.db");
        fs::write(
            &corrupt_db,
            b"corrupted turso bytes inside busy-readonly-clinic",
        )
        .expect("corrupt bytes write");

        let (store, status) = TursoSemanticStore::open_or_rebuild(&corrupt_db)
            .await
            .expect("corrupt DB inside busy-readonly-clinic must rebuild cleanly");
        assert_eq!(status, DerivedStoreOpenStatus::RebuiltAfterCorruption);
        drop(store);
    });
}
