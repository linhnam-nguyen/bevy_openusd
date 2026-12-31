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
    DerivedIndexLoadSource, DerivedStoreOpenStatus, PutDerivedOutcome, SemanticStore,
    get_or_rebuild_derived_index,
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
            .put_derived_index(&extracted, None)
            .await
            .expect("derived index persists");
        // Idempotent re-put succeeds cleanly.
        store
            .put_derived_index(&extracted, None)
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
            .put_derived_index(&conflicting, None)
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
            .put_derived_index(&clean_index, None)
            .await
            .expect("clean index persists");
        store
            .put_derived_index(&dirty_index, None)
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
                .put_derived_index(&canonical_index, None)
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
                .put_derived_index(&cached_index, None)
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

#[test]
fn lock_sharing_violation_and_contention_never_destroy_valid_turso_database() {
    use super::super::{is_database_corruption_error, is_transient_or_access_error};

    // 1. Typed OS errors & Turso/SQLite contention messages classify as transient/access,
    // never as structural corruption.
    for raw_code in [5_i32, 32, 33] {
        let io_err = std::io::Error::from_raw_os_error(raw_code);
        let err = anyhow::Error::new(io_err);
        assert!(
            is_transient_or_access_error(&err),
            "OS error {raw_code} must classify as transient/access"
        );
        assert!(
            !is_database_corruption_error(&err),
            "OS error {raw_code} must never classify as corruption"
        );
    }
    for kind in [
        std::io::ErrorKind::WouldBlock,
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::ResourceBusy,
    ] {
        let err = anyhow::Error::new(std::io::Error::new(kind, "contention"));
        assert!(
            is_transient_or_access_error(&err),
            "io::ErrorKind::{kind:?} must classify as transient/access"
        );
        assert!(!is_database_corruption_error(&err));
    }
    // Unclassified I/O errors must NEVER be mistaken for database corruption.
    let unclassified_io = anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "transient read interruption",
    ));
    assert!(
        !is_database_corruption_error(&unclassified_io),
        "unclassified I/O error must never authorize deleting the database"
    );
    let unclassified_turso_io = anyhow::Error::new(turso::Error::IoError(
        std::io::ErrorKind::Interrupted,
        "read",
    ));
    assert!(!is_database_corruption_error(&unclassified_turso_io));
    let generic_unknown = anyhow::anyhow!("unexpected filesystem hiccup");
    assert!(!is_database_corruption_error(&generic_unknown));

    for message in [
        "database is locked",
        "database table is locked",
        "database schema is locked",
        "SQLITE_BUSY: retry later",
        "SQLITE_LOCKED",
        "SQLITE_READONLY",
        "attempt to write a readonly database",
        "read-only file system",
        "read-only filesystem",
        "permission denied",
        "access is denied",
        "sharing violation",
        "lock violation",
        "The process cannot access the file because it is being used by another process.",
        "Locking error: Failed locking file. File is locked by another process",
        "cannot acquire lock",
        "os error 5",
        "os error 32",
        "os error 33",
        "database busy",
        "resource locked",
    ] {
        let err = anyhow::anyhow!(message);
        assert!(
            is_transient_or_access_error(&err),
            "contention error '{message}' must classify as transient/access"
        );
        assert!(
            !is_database_corruption_error(&err),
            "contention error '{message}' must never classify as corruption"
        );
    }

    // Outer directory names containing busy/locked/readonly must NEVER mask genuine corruption.
    let wrapped_corrupt = anyhow::Error::new(turso::Error::Corrupt(
        "invalid value of database header magic bytes".to_owned(),
    ))
    .context("opening Turso semantic store at C:/locked-busy-readonly/semantic-snapshots.db");
    assert!(
        !is_transient_or_access_error(&wrapped_corrupt),
        "typed turso::Error::Corrupt must never classify as transient"
    );
    assert!(
        is_database_corruption_error(&wrapped_corrupt),
        "typed turso::Error::Corrupt must positively classify as corruption"
    );
    let wrapped_not_adb = anyhow::Error::new(turso::Error::NotAdb("not a db".to_owned()))
        .context("opening Turso semantic store at C:/busy-readonly-clinic/semantic-snapshots.db");
    assert!(is_database_corruption_error(&wrapped_not_adb));

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("canonical.usda");
        fs::write(&canonical_usda, RICH_DERIVED_STAGE_USDA).expect("canonical USD writes");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");

        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-lock-safety",
            false,
            &config,
            BTreeMap::new(),
        );
        let historical_snapshot =
            super::snapshot("lock-commit", "snapshot-lock-preserve", "keep intact", 17);

        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("seed store opens");
            store
                .put_snapshot(&historical_snapshot)
                .await
                .expect("historical snapshot persists");
            store
                .put_derived_index(&canonical_index, None)
                .await
                .expect("derived index persists");
        }
        let db_bytes_before = fs::read(&db_path).expect("seed DB reads");

        // 2. Exclusive OS sharing lock on Windows must fail closed without destroying the DB.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            let exclusive_lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&db_path)
                .expect("acquire exclusive Windows handle to simulate cross-process contention");

            let open_res = TursoSemanticStore::open_or_rebuild(&db_path).await;
            assert!(
                open_res.is_err(),
                "exclusive sharing contention must return Err instead of rebuilding valid DB"
            );
            assert!(db_path.is_file(), "valid DB file must never be unlinked");

            let fallback = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
                Ok(canonical_index.clone())
            })
            .await
            .expect("contention must fall back canonically without erroring");
            assert!(
                matches!(
                    fallback.source,
                    DerivedIndexLoadSource::CanonicalFallback { .. }
                ),
                "expected CanonicalFallback under exclusive lock, got {:?}",
                fallback.source
            );
            assert_eq!(fallback.index, canonical_index);
            drop(exclusive_lock);
        }

        // 3. Concurrent active write transaction must never cause RebuiltAfterCorruption.
        {
            let holder = TursoSemanticStore::open(&db_path)
                .await
                .expect("holder store opens");
            holder
                .connection()
                .execute("BEGIN IMMEDIATE", ())
                .await
                .expect("holder begins immediate write transaction");
            holder
                .connection()
                .execute(
                    "INSERT OR IGNORE INTO schema_migrations(version) VALUES (6)",
                    (),
                )
                .await
                .expect("holder acquires write lock");

            match TursoSemanticStore::open_or_rebuild(&db_path).await {
                Ok((store, status)) => {
                    assert_eq!(
                        status,
                        DerivedStoreOpenStatus::OpenedExisting,
                        "concurrent writer must never trigger RebuiltAfterCorruption"
                    );
                    drop(store);
                }
                Err(error) => {
                    assert!(
                        is_transient_or_access_error(&error),
                        "concurrent writer error must classify as transient, got: {error:#}"
                    );
                }
            }

            holder
                .connection()
                .execute("ROLLBACK", ())
                .await
                .expect("holder rolls back write transaction");
        }

        // 4. After contention clears, existing cache hits CachedTurso and all rows survive intact.
        assert_eq!(
            fs::read(&db_path).expect("DB bytes after contention"),
            db_bytes_before,
            "contention must leave existing database bytes completely untouched"
        );
        let warm_hit = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            panic!("preserved derived cache must hit CachedTurso without rebuilding")
        })
        .await
        .expect("warm cache hit succeeds after contention");
        assert_eq!(warm_hit.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(warm_hit.index, canonical_index);

        let verify_store = TursoSemanticStore::open(&db_path)
            .await
            .expect("verify store opens");
        let preserved = verify_store
            .get_snapshot(&historical_snapshot.snapshot_id)
            .await
            .expect("historical snapshot reads")
            .expect("historical snapshot must survive lock contention intact");
        assert_eq!(preserved.entities, historical_snapshot.entities);
    });
}

#[test]
fn large_derived_index_payload_compresses_losslessly_and_recovers_from_corrupt_blob() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let canonical_usda = dir.path().join("large_payload.usda");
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
                string id = "PNL-{idx:03}"
                string name = "Acoustic Panel {idx:03}"
            }}
        }}
    ) {{
        double size = 1.5
        custom string BIM:Instance:Category = "Walls"
        custom string BIM:Instance:Family = "Acoustic Panel Family"
        custom string BIM:Instance:Type = "Acoustic Panel Type 200mm"
        custom string BIM:Instance:Comment = "Repeated engineering metadata payload for compression verification"
    }}
"#
            ));
        }
        usda.push_str("}\n");
        fs::write(&canonical_usda, usda).expect("large USDA writes");

        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) = extract_from_usda_file(
            &canonical_usda,
            "git:commit-compressed-payload",
            false,
            &config,
            BTreeMap::new(),
        );
        let raw_json = serde_json::to_string(&canonical_index).expect("index serializes");
        assert!(
            raw_json.len() > 16 * 1024,
            "fixture JSON must exceed compression threshold"
        );

        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens");
            store
                .put_derived_index(&canonical_index, None)
                .await
                .expect("large derived index persists");

            // Idempotent re-put must decode compressed BLOB and verify equality cleanly.
            store
                .put_derived_index(&canonical_index, None)
                .await
                .expect("idempotent re-put succeeds on compressed payload");

            let mut rows = store
                .connection()
                .query(
                    "SELECT index_json FROM derived_indices WHERE index_id = ?1",
                    turso::params![canonical_index.index_id.to_hex()],
                )
                .await
                .expect("query raw payload succeeds");
            let row = rows.next().await.expect("row reads").expect("row exists");
            let stored_value = row.get_value(0).expect("value decodes");
            let turso::Value::Blob(compressed_bytes) = stored_value else {
                panic!("large repetitive derived payload must be stored as compressed BLOB");
            };
            assert!(
                compressed_bytes.len() < raw_json.len() / 2,
                "LZ4 payload ({}) should be well under half of raw JSON ({})",
                compressed_bytes.len(),
                raw_json.len()
            );
        }
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            wal_len, 0,
            "best-effort WAL truncate after derived index commit must leave 0-byte WAL"
        );

        // Warm reopen must round-trip bit-for-bit identically via CachedTurso.
        let warm = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            panic!("compressed derived cache must hit CachedTurso without rebuilding")
        })
        .await
        .expect("warm compressed cache read succeeds");
        assert_eq!(warm.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(warm.index, canonical_index);

        // Corrupt compressed BLOB must trigger surgical repair and rebuild cleanly.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for tamper");
            store
                .connection()
                .execute(
                    "UPDATE derived_indices SET index_json = ?1 WHERE index_id = ?2",
                    turso::params![
                        turso::Value::Blob(b"USDHLZ41\x10\x00\x00\x00\x00\x00\x00\x00\xff".to_vec()),
                        canonical_index.index_id.to_hex()
                    ],
                )
                .await
                .expect("tamper blob writes");
        }
        let repaired = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("corrupt compressed blob repairs cleanly");
        assert_eq!(repaired.source, DerivedIndexLoadSource::RebuiltIntoTurso);
        assert_eq!(repaired.index, canonical_index);
    });
}

fn build_multi_chunk_elements_usda(element_count: u32) -> String {
    let mut usda = String::from(
        r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)
def Xform "Root"
{
"#,
    );
    for idx in 0..element_count {
        usda.push_str(&format!(
            r#"
    def Xform "Elem_{idx:04}" (
        customData = {{
            dictionary nemeton = {{
                string source = "revit"
                string role = "instance"
                string id = "elem-{idx:04}"
                string name = "Element {idx:04}"
            }}
        }}
    )
    {{
        double3 xformOp:translate = ({idx}, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom string BIM:Instance:Category = "Walls"
        custom string BIM:Instance:Family = "Basic Wall"
        custom string BIM:Instance:Mark = "M-{idx:04}"
    }}
"#
        ));
    }
    usda.push_str("}\n");
    usda
}

async fn count_derived_rows(connection: &turso::Connection, table: &str, index_id: &str) -> usize {
    let mut rows = connection
        .query(
            &format!("SELECT COUNT(*) FROM {table} WHERE index_id = ?1"),
            turso::params![index_id.to_owned()],
        )
        .await
        .unwrap_or_else(|err| panic!("count query on {table} succeeds: {err:#}"));
    let row = rows
        .next()
        .await
        .unwrap_or_else(|err| panic!("count row on {table} reads: {err:#}"))
        .unwrap_or_else(|| panic!("count query on {table} returned no row"));
    usize::try_from(
        row.get::<i64>(0)
            .unwrap_or_else(|err| panic!("count value on {table} decodes: {err:#}")),
    )
    .expect("row count is non-negative")
}

#[test]
fn chunked_derived_persistence_spans_multiple_chunks_and_truncates_wal_to_zero() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let usda_path = dir.path().join("chunked_many_rows.usda");

        // Build > 4,500 engineering specs & dependencies so inserts span multiple
        // 4,096-row chunked transactions cleanly.
        fs::write(&usda_path, build_multi_chunk_elements_usda(850))
            .expect("chunked fixture writes");

        let config = SemanticConfig::default();
        let (canonical_index, expected_provenance) =
            extract_from_usda_file(&usda_path, "clean:chunked", false, &config, BTreeMap::new());
        let total_spec_links: usize = canonical_index
            .engineering_entities
            .values()
            .map(|r| r.owned_technical_specs.len())
            .sum();
        assert!(
            total_spec_links > 4_096,
            "fixture must exceed one 4,096-row chunk ({total_spec_links} spec links)"
        );
        assert!(
            canonical_index.dependencies.len() > 4_096,
            "fixture dependencies must exceed one 4,096-row chunk ({} deps)",
            canonical_index.dependencies.len()
        );

        let db_path = dir.path().join("chunked.db");
        let loaded = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            Ok(canonical_index.clone())
        })
        .await
        .expect("chunked persistence succeeds");
        assert_eq!(loaded.source, DerivedIndexLoadSource::RebuiltIntoTurso);
        assert_eq!(loaded.index, canonical_index);

        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            wal_len, 0,
            "steady-state WAL must be truncated to 0 bytes after chunked commit"
        );

        let warm = get_or_rebuild_derived_index(&db_path, &expected_provenance, || async {
            panic!("subsequent reopen must hit CachedTurso without rebuilding")
        })
        .await
        .expect("warm chunked read succeeds");
        assert_eq!(warm.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(warm.index, canonical_index);
    });
}

#[test]
fn mid_chunk_cancellation_and_orphan_cleanup_preserve_prior_rows_and_recover_cleanly() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let usda_path_a = dir.path().join("prior_committed.usda");
        fs::write(&usda_path_a, RICH_DERIVED_STAGE_USDA).expect("prior fixture writes");
        let usda_path_b = dir.path().join("target_cancelled_multi_chunk.usda");
        fs::write(&usda_path_b, build_multi_chunk_elements_usda(2_200))
            .expect("multi-chunk target fixture writes");

        let config = SemanticConfig::default();
        let (prior_index, prior_provenance) =
            extract_from_usda_file(&usda_path_a, "clean:prior", false, &config, BTreeMap::new());
        let (target_index, target_provenance) = extract_from_usda_file(
            &usda_path_b,
            "clean:target",
            false,
            &config,
            BTreeMap::new(),
        );
        assert_ne!(prior_index.index_id, target_index.index_id);

        let expected_specs: usize = target_index
            .engineering_entities
            .values()
            .map(|r| r.owned_technical_specs.len())
            .sum();
        let expected_entities = target_index.engineering_entities.len();
        let expected_occurrences = target_index.physical_occurrences.len();
        let expected_runtime_map: usize = target_index
            .physical_occurrences
            .values()
            .map(|r| r.runtime_occurrences.len())
            .sum();
        let expected_deps = target_index.dependencies.len();
        let total_expected_rows = expected_entities
            + expected_specs
            + expected_occurrences
            + expected_runtime_map
            + expected_deps;
        assert!(
            expected_specs > 4_096 * 2 && expected_deps > 4_096 * 2,
            "fixture must span multiple 4,096-row chunks (specs={expected_specs}, deps={expected_deps})"
        );

        let db_path = dir.path().join("cancel_and_orphans.db");
        let preserved_snapshot = super::snapshot("cancel-preserve", "commit-keep", "preserved", 7);
        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens");
            store
                .put_snapshot(&preserved_snapshot)
                .await
                .expect("prior snapshot persists");
            store
                .put_derived_index(&prior_index, None)
                .await
                .expect("prior committed derived index persists");

            // Spawn a concurrent reader on the same DB file that flips `cancelled`
            // as soon as >= 1 full 4,096-row chunk of derived_engineering_specs
            // has genuinely committed, forcing a real mid-chunk cancellation.
            let target_id_hex = target_index.index_id.to_hex();
            let cancelled = Arc::new(AtomicBool::new(false));
            let cancel_for_watcher = Arc::clone(&cancelled);
            let stop_watcher = Arc::new(AtomicBool::new(false));
            let stop_for_watcher = Arc::clone(&stop_watcher);
            let watcher_db = db_path.clone();
            let watcher_id = target_id_hex.clone();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();

            let watcher = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("cancel watcher runtime");
                rt.block_on(async move {
                    let reader = TursoSemanticStore::open(&watcher_db)
                        .await
                        .expect("cancel watcher opens store");
                    let _ = ready_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !stop_for_watcher.load(Ordering::Acquire) && Instant::now() < deadline {
                        let spec_count = {
                            let query_res = reader
                                .connection()
                                .query(
                                    "SELECT COUNT(*) FROM derived_engineering_specs WHERE index_id = ?1",
                                    turso::params![watcher_id.clone()],
                                )
                                .await;
                            match query_res {
                                Ok(mut rows) => match rows.next().await {
                                    Ok(Some(row)) => row.get::<i64>(0).unwrap_or(0),
                                    _ => 0,
                                },
                                Err(_) => 0,
                            }
                        };
                        if spec_count >= 4_096 {
                            cancel_for_watcher.store(true, Ordering::Release);
                            return spec_count as usize;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    0
                })
            });

            ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("cancel watcher ready");

            let outcome = store
                .put_derived_index(&target_index, Some(&cancelled))
                .await
                .expect("mid-chunk cancellable put returns cleanly");
            stop_watcher.store(true, Ordering::Release);
            let observed_chunk_specs = watcher.join().expect("cancel watcher joined");
            assert!(
                observed_chunk_specs >= 4_096,
                "watcher must observe >= 1 committed spec chunk before cancelling (saw {observed_chunk_specs})"
            );
            assert_eq!(outcome, PutDerivedOutcome::Cancelled);

            // Prove partial relational rows genuinely committed on disk while
            // the write aborted mid-flight before finishing all relational rows
            // and without publishing any derived_indices visibility header.
            let partial_entities =
                count_derived_rows(store.connection(), "derived_engineering_entities", &target_id_hex)
                    .await;
            let partial_specs =
                count_derived_rows(store.connection(), "derived_engineering_specs", &target_id_hex)
                    .await;
            let partial_occurrences =
                count_derived_rows(store.connection(), "derived_occurrences", &target_id_hex).await;
            let partial_runtime_map = count_derived_rows(
                store.connection(),
                "derived_runtime_occurrence_map",
                &target_id_hex,
            )
            .await;
            let partial_deps =
                count_derived_rows(store.connection(), "derived_dependencies", &target_id_hex).await;
            let total_partial_rows = partial_entities
                + partial_specs
                + partial_occurrences
                + partial_runtime_map
                + partial_deps;
            assert!(
                partial_specs >= 4_096
                    && total_partial_rows > 0
                    && total_partial_rows < total_expected_rows,
                "expected partial committed rows after mid-chunk cancel (specs={partial_specs}, total={total_partial_rows}/{total_expected_rows})"
            );
            assert_eq!(
                count_derived_rows(store.connection(), "derived_indices", &target_id_hex).await,
                0,
                "cancelled mid-chunk write must leave 0 derived_indices rows"
            );

            // Pre-cancelled put must also return Cancelled immediately without publishing.
            let pre_cancelled = AtomicBool::new(true);
            assert_eq!(
                store
                    .put_derived_index(&target_index, Some(&pre_cancelled))
                    .await
                    .expect("pre-cancelled put returns cleanly"),
                PutDerivedOutcome::Cancelled
            );

            // Target must remain completely invisible to get_derived_index (zero partial publication).
            assert!(
                store
                    .get_derived_index(&target_provenance)
                    .await
                    .expect("get target succeeds")
                    .is_none(),
                "uncommitted/cancelled relational rows must never publish a partial derived index"
            );
            store
                .verify_integrity()
                .await
                .expect("database integrity remains intact after mid-chunk abort");

            // Prior snapshot and prior committed derived index remain untouched.
            assert_eq!(
                store
                    .get_snapshot(&preserved_snapshot.snapshot_id)
                    .await
                    .expect("prior snapshot reads")
                    .expect("prior snapshot exists")
                    .entities,
                preserved_snapshot.entities
            );
            assert_eq!(
                store
                    .get_derived_index(&prior_provenance)
                    .await
                    .expect("prior derived reads")
                    .expect("prior derived exists"),
                prior_index
            );

            // Subsequent uncancelled put cleans up the genuine partial orphans for
            // target_index without touching prior_index or snapshots, and commits cleanly.
            let active = AtomicBool::new(false);
            let persisted = store
                .put_derived_index(&target_index, Some(&active))
                .await
                .expect("subsequent put cleans orphans and commits");
            assert_eq!(persisted, PutDerivedOutcome::Persisted);

            // Verify prior snapshot + prior derived index + new target all coexist cleanly.
            assert_eq!(
                store
                    .get_derived_index(&prior_provenance)
                    .await
                    .expect("prior derived still intact")
                    .expect("prior derived still present"),
                prior_index
            );
            assert_eq!(
                store
                    .get_derived_index(&target_provenance)
                    .await
                    .expect("target derived reads")
                    .expect("target derived exists"),
                target_index
            );
        }

        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "WAL truncated to 0 bytes after orphan recovery");

        let warm = get_or_rebuild_derived_index(&db_path, &target_provenance, || async {
            panic!("recovered target must hit CachedTurso on warm reopen")
        })
        .await
        .expect("warm hit succeeds");
        assert_eq!(warm.source, DerivedIndexLoadSource::CachedTurso);
        assert_eq!(warm.index, target_index);
    });
}

#[test]
fn concurrent_chunk_deletion_before_final_commit_rejects_corrupt_visibility_header() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let usda_path_a = dir.path().join("prior_committed.usda");
        fs::write(&usda_path_a, RICH_DERIVED_STAGE_USDA).expect("prior fixture writes");
        let usda_path_b = dir.path().join("multi_chunk_concurrent_delete.usda");
        fs::write(&usda_path_b, build_multi_chunk_elements_usda(2_200))
            .expect("multi-chunk fixture writes");

        let config = SemanticConfig::default();
        let (prior_index, prior_provenance) =
            extract_from_usda_file(&usda_path_a, "clean:prior", false, &config, BTreeMap::new());
        let (target_index, target_provenance) = extract_from_usda_file(
            &usda_path_b,
            "clean:concurrent-delete",
            false,
            &config,
            BTreeMap::new(),
        );
        let expected_specs: usize = target_index
            .engineering_entities
            .values()
            .map(|r| r.owned_technical_specs.len())
            .sum();
        assert!(
            expected_specs > 4_096 * 2,
            "fixture must span multiple spec chunks ({expected_specs} specs)"
        );

        let db_path = dir.path().join("concurrent_delete.db");
        let preserved_snapshot = super::snapshot("delete-preserve", "commit-keep", "preserved", 11);
        let mut store = TursoSemanticStore::open(&db_path)
            .await
            .expect("store opens");
        store
            .put_snapshot(&preserved_snapshot)
            .await
            .expect("prior snapshot persists");
        store
            .put_derived_index(&prior_index, None)
            .await
            .expect("prior committed derived index persists");

        let target_id_hex = target_index.index_id.to_hex();
        let stop_watcher = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop_watcher);
        let watcher_db = db_path.clone();
        let watcher_id = target_id_hex.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();

        let interferer = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("interferer runtime");
            rt.block_on(async move {
                let conn_store = TursoSemanticStore::open(&watcher_db)
                    .await
                    .expect("interferer opens store");
                let _ = ready_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(30);
                while !stop_for_thread.load(Ordering::Acquire) && Instant::now() < deadline {
                    let spec_count = {
                        let query_res = conn_store
                            .connection()
                            .query(
                                "SELECT COUNT(*) FROM derived_engineering_specs WHERE index_id = ?1",
                                turso::params![watcher_id.clone()],
                            )
                            .await;
                        match query_res {
                            Ok(mut rows) => match rows.next().await {
                                Ok(Some(row)) => row.get::<i64>(0).unwrap_or(0),
                                _ => 0,
                            },
                            Err(_) => 0,
                        }
                    };
                    if spec_count >= 4_096 {
                        // Simulate a concurrent writer's cleanup_tx deleting earlier
                        // committed relational rows while derived_indices has no row yet.
                        if let Ok(deleted) = conn_store
                            .connection()
                            .execute(
                                "DELETE FROM derived_engineering_entities WHERE index_id = ?1",
                                turso::params![watcher_id.clone()],
                            )
                            .await
                            && deleted > 0
                        {
                            return deleted;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                0
            })
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("interferer store ready");

        let write_result = store.put_derived_index(&target_index, None).await;
        stop_watcher.store(true, Ordering::Release);
        let deleted_rows = interferer.join().expect("interferer thread joined");
        assert!(
            deleted_rows > 0,
            "interferer must delete already-committed engineering entity rows mid-flight"
        );

        let err = write_result
            .expect_err("put_derived_index must fail closed when relational rows were deleted");
        assert!(
            err.to_string().contains("count mismatch")
                && err.to_string().contains("derived_engineering_entities"),
            "expected relational count mismatch error, got: {err:#}"
        );

        assert_eq!(
            count_derived_rows(store.connection(), "derived_indices", &target_id_hex).await,
            0,
            "failed verification must never publish a corrupt derived_indices visibility row"
        );
        assert!(
            store
                .get_derived_index(&target_provenance)
                .await
                .expect("get_derived_index returns cleanly")
                .is_none(),
            "incomplete uncommitted target must remain invisible"
        );
        assert_eq!(
            store
                .get_derived_index(&prior_provenance)
                .await
                .expect("prior index query succeeds"),
            Some(prior_index)
        );
        assert_eq!(
            store
                .get_snapshot(&preserved_snapshot.snapshot_id)
                .await
                .expect("prior snapshot query succeeds")
                .expect("prior snapshot preserved")
                .entities,
            preserved_snapshot.entities
        );

        // Subsequent clean retry removes remaining partial orphans and commits cleanly.
        assert_eq!(
            store
                .put_derived_index(&target_index, None)
                .await
                .expect("retry after rejected partial write succeeds"),
            PutDerivedOutcome::Persisted
        );
        assert_eq!(
            store
                .get_derived_index(&target_provenance)
                .await
                .expect("recovered target reads cleanly"),
            Some(target_index)
        );
    });
}
