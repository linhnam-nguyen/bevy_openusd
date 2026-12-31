use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use openusd::usd::Stage;
use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_model::{
    ChangeCategory, ChangePresence, ComparisonDiagnostic, DerivedSemanticIndex,
    GeometryComparisonMode, GeometryEquivalenceOutcome, HashDigest, ImpactCauseKind,
    ImpactedOccurrence, SemanticIndexProvenance, SourceDocumentScope, TechnicalChangeKind,
    UncertainImpactReason,
};
use usd_semantic::{
    DerivedExtractionInput, SemanticConfig, SemanticExtractor, compute_derived_provenance,
};

use super::super::TursoSemanticStore;
use super::runtime;
use crate::semantic::store::test_support::SCHEMA_VERSION;
use crate::semantic::store::{
    ComparisonLoadSource, SemanticStore, get_or_compute_comparison_result,
};

fn extract_stage_usda(
    dir: &Path,
    revision_dir: &str,
    usda: &str,
    revision_id: &str,
    config: &SemanticConfig,
) -> (DerivedSemanticIndex, SemanticIndexProvenance) {
    let rev_root = dir.join(revision_dir);
    fs::create_dir_all(&rev_root).expect("revision directory creates");
    let path = rev_root.join("stage.usda");
    fs::write(&path, usda).expect("USD fixture writes");
    let source_proof_hash = HashDigest::new(*blake3::hash(usda.as_bytes()).as_bytes());
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(&path.to_string_lossy())
        .expect("USD fixture opens");
    let input = DerivedExtractionInput {
        source_scope: SourceDocumentScope::try_new("model:plant-a").expect("valid scope"),
        source_proof_hash,
        revision_id: revision_id.to_owned(),
        is_dirty_working: false,
        profile: None,
        prior_profile_hash: None,
        logical_root_dir: Some(rev_root),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let expected = compute_derived_provenance(&input, config);
    let index = SemanticExtractor::new(config.clone())
        .extract_derived_index(&stage, &input)
        .expect("derived index extraction succeeds");
    assert!(index.matches_provenance(&expected));
    (index, expected)
}

const PUMP_BASELINE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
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
        double3 xformOp:translate = (1, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom double customFlowRate = 10.0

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
}
"#;

const PUMP_TARGET_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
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
        double3 xformOp:translate = (4, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        custom double customFlowRate = 25.5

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
            point3f[] points = [(0, 0, 1), (2, 0, 1), (0, 2, 1)]
        }
    }
}
"#;

#[test]
fn v5_to_v6_migration_preserves_snapshots_and_derived_indices_and_reopens_zero_write() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        fs::create_dir_all(db_path.parent().expect("parent dir exists"))
            .expect("cache dir creates");

        let config = SemanticConfig::default();
        let (derived_index, derived_provenance) = extract_stage_usda(
            dir.path(),
            "stage.usda",
            PUMP_BASELINE_USDA,
            "rev:v5",
            &config,
        );
        let historical_snapshot = super::snapshot("commit-v5", "snapshot-v5", "preserved-v5", 5);

        // Seed a realistic v5 database (schema_migrations=5, snapshots + derived_indices,
        // without derived_comparisons).
        {
            let db_path_str = db_path.to_string_lossy().into_owned();
            let database = turso::Builder::new_local(&db_path_str)
                .build()
                .await
                .expect("v5 database builds");
            let connection = database.connect().expect("v5 connection opens");
            connection
                .execute_batch(
                    r#"
                    CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY NOT NULL);
                    INSERT INTO schema_migrations(version) VALUES (2);
                    INSERT INTO schema_migrations(version) VALUES (4);
                    INSERT INTO schema_migrations(version) VALUES (5);
                    CREATE TABLE snapshots (
                        snapshot_id TEXT PRIMARY KEY NOT NULL,
                        source_kind TEXT NOT NULL,
                        git_oid TEXT,
                        live_revision INTEGER,
                        config_hash TEXT NOT NULL,
                        created_at_unix_ms INTEGER NOT NULL,
                        snapshot_json TEXT NOT NULL
                    );
                    CREATE TABLE snapshot_aliases (
                        git_oid TEXT PRIMARY KEY NOT NULL,
                        snapshot_id TEXT NOT NULL
                    );
                    CREATE TABLE entities (
                        snapshot_id TEXT NOT NULL,
                        entity_key TEXT NOT NULL,
                        identity_source TEXT NOT NULL,
                        prim_path TEXT NOT NULL,
                        display_name TEXT,
                        category TEXT,
                        family TEXT,
                        type_name TEXT,
                        type_id TEXT,
                        bim_enabled INTEGER NOT NULL DEFAULT 0,
                        transform_hash TEXT NOT NULL,
                        topology_hash TEXT,
                        shape_hash TEXT,
                        metadata_hash TEXT NOT NULL,
                        full_hash TEXT NOT NULL,
                        tx_mm INTEGER,
                        ty_mm INTEGER,
                        tz_mm INTEGER,
                        PRIMARY KEY (snapshot_id, entity_key)
                    );
                    CREATE TABLE properties (
                        snapshot_id TEXT NOT NULL,
                        entity_key TEXT NOT NULL,
                        name TEXT NOT NULL,
                        value_kind TEXT NOT NULL,
                        value_text TEXT,
                        value_integer INTEGER,
                        value_real REAL,
                        value_hash TEXT NOT NULL,
                        quantity_id TEXT,
                        canonical_unit_id TEXT,
                        source_unit_id TEXT,
                        PRIMARY KEY (snapshot_id, entity_key, name)
                    );
                    CREATE TABLE derived_indices (
                        index_id TEXT PRIMARY KEY NOT NULL,
                        source_proof_hash TEXT NOT NULL,
                        revision_id TEXT NOT NULL,
                        is_dirty_working INTEGER NOT NULL,
                        profile_id TEXT,
                        profile_version TEXT,
                        profile_hash TEXT,
                        config_hash TEXT NOT NULL,
                        extraction_recipe_version INTEGER NOT NULL,
                        schema_version INTEGER NOT NULL,
                        created_at_unix_ms INTEGER NOT NULL,
                        index_json TEXT NOT NULL
                    );
                    CREATE TABLE derived_engineering_entities (
                        index_id TEXT NOT NULL,
                        engineering_key TEXT NOT NULL,
                        source_scope TEXT NOT NULL,
                        source_system TEXT NOT NULL,
                        role TEXT NOT NULL,
                        native_id TEXT NOT NULL,
                        display_name TEXT,
                        type_key TEXT,
                        signature TEXT NOT NULL,
                        PRIMARY KEY (index_id, engineering_key)
                    );
                    CREATE TABLE derived_type_instances (
                        index_id TEXT NOT NULL,
                        type_key TEXT NOT NULL,
                        instance_key TEXT NOT NULL,
                        PRIMARY KEY (index_id, type_key, instance_key)
                    );
                    CREATE TABLE derived_engineering_specs (
                        index_id TEXT NOT NULL,
                        engineering_key TEXT NOT NULL,
                        technical_spec_key TEXT NOT NULL,
                        layer_id TEXT NOT NULL,
                        spec_path TEXT NOT NULL,
                        spec_kind TEXT NOT NULL,
                        PRIMARY KEY (index_id, engineering_key, technical_spec_key)
                    );
                    CREATE TABLE derived_occurrences (
                        index_id TEXT NOT NULL,
                        occurrence_key TEXT NOT NULL,
                        prim_path TEXT NOT NULL,
                        binding_kind TEXT NOT NULL,
                        engineering_key TEXT,
                        owning_engineering_key TEXT,
                        type_key TEXT,
                        signature TEXT NOT NULL,
                        PRIMARY KEY (index_id, occurrence_key)
                    );
                    CREATE TABLE derived_runtime_occurrence_map (
                        index_id TEXT NOT NULL,
                        occurrence_key TEXT NOT NULL,
                        runtime_ref_key TEXT NOT NULL,
                        PRIMARY KEY (index_id, occurrence_key, runtime_ref_key)
                    );
                    CREATE TABLE derived_dependencies (
                        index_id TEXT NOT NULL,
                        edge_ordinal INTEGER NOT NULL,
                        source_ref TEXT NOT NULL,
                        target_ref TEXT NOT NULL,
                        edge_kind TEXT NOT NULL,
                        provenance_kind TEXT NOT NULL,
                        PRIMARY KEY (index_id, edge_ordinal)
                    );
                    "#,
                )
                .await
                .expect("v5 schema creates");

            let snapshot_json =
                serde_json::to_string(&historical_snapshot).expect("snapshot serializes");
            connection
                .execute(
                    "INSERT INTO snapshots
                        (snapshot_id, source_kind, git_oid, live_revision, config_hash,
                         created_at_unix_ms, snapshot_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    turso::params![
                        historical_snapshot.snapshot_id.0.clone(),
                        "git_commit".to_owned(),
                        "commit-v5".to_owned(),
                        turso::Value::Null,
                        historical_snapshot.config_hash.to_hex(),
                        100_i64,
                        snapshot_json,
                    ],
                )
                .await
                .expect("v5 snapshot inserts");
            connection
                .execute(
                    "INSERT INTO snapshot_aliases (git_oid, snapshot_id) VALUES (?1, ?2)",
                    turso::params![
                        "commit-v5".to_owned(),
                        historical_snapshot.snapshot_id.0.clone()
                    ],
                )
                .await
                .expect("v5 alias inserts");

            let index_json = serde_json::to_string(&derived_index).expect("derived serializes");
            connection
                .execute(
                    "INSERT INTO derived_indices
                        (index_id, source_proof_hash, revision_id, is_dirty_working,
                         profile_id, profile_version, profile_hash, config_hash,
                         extraction_recipe_version, schema_version, created_at_unix_ms, index_json)
                     VALUES (?1, ?2, ?3, ?4, NULL, NULL, NULL, ?5, ?6, ?7, ?8, ?9)",
                    turso::params![
                        derived_index.index_id.to_hex(),
                        derived_provenance.source_proof_hash.to_hex(),
                        derived_provenance.revision_id.clone(),
                        0_i64,
                        derived_provenance.config_hash.to_hex(),
                        i64::from(derived_provenance.extraction_recipe_version),
                        i64::from(derived_provenance.schema_version),
                        200_i64,
                        index_json,
                    ],
                )
                .await
                .expect("v5 derived_indices row inserts");
        }

        // Opening via TursoSemanticStore upgrades v5 -> v6 non-destructively.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("v5->v6 upgrade opens cleanly");
            let version = store
                .connection()
                .query(
                    "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
                    (),
                )
                .await
                .expect("version query succeeds")
                .next()
                .await
                .expect("version row reads")
                .expect("version row exists")
                .get::<i64>(0)
                .expect("version decodes");
            assert_eq!(version, SCHEMA_VERSION);

            let preserved_snapshot = store
                .get_snapshot(&historical_snapshot.snapshot_id)
                .await
                .expect("snapshot query succeeds")
                .expect("v5 snapshot preserved across v6 upgrade");
            assert_eq!(
                preserved_snapshot.snapshot_id,
                historical_snapshot.snapshot_id
            );
            assert_eq!(preserved_snapshot.entities, historical_snapshot.entities);

            let preserved_derived_count = store
                .connection()
                .query("SELECT COUNT(*) FROM derived_indices", ())
                .await
                .expect("derived_indices count queries")
                .next()
                .await
                .expect("derived_indices count reads")
                .expect("derived_indices count exists")
                .get::<i64>(0)
                .expect("derived_indices count decodes");
            assert_eq!(preserved_derived_count, 1);

            let comparison_table_count = store
                .connection()
                .query("SELECT COUNT(*) FROM derived_comparisons", ())
                .await
                .expect("derived_comparisons table exists after v5->v6 migration")
                .next()
                .await
                .expect("derived_comparisons count reads")
                .expect("derived_comparisons count exists")
                .get::<i64>(0)
                .expect("derived_comparisons count decodes");
            assert_eq!(comparison_table_count, 0);
        }

        // Reopening an already-v6 database uses the zero-write read-only fast path.
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let db_bytes_before = fs::read(&db_path).expect("db bytes read before reopen");
        let wal_bytes_before = fs::read(&wal_path).ok();
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("healthy v6 database reopens");
            let _ = store
                .get_snapshot(&historical_snapshot.snapshot_id)
                .await
                .expect("snapshot reads cleanly on v6 reopen");
        }
        assert_eq!(
            fs::read(&db_path).expect("db bytes read after reopen"),
            db_bytes_before,
            "reopening a healthy v6 database must not write to the database file"
        );
        assert_eq!(
            fs::read(&wal_path).ok(),
            wal_bytes_before,
            "reopening a healthy v6 database must not append WAL bytes"
        );
    });
}

#[test]
fn comparison_cache_miss_hit_config_isolation_and_fail_closed_compatibility() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();

        let (baseline, _) = extract_stage_usda(
            dir.path(),
            "base.usda",
            PUMP_BASELINE_USDA,
            "rev:base",
            &config,
        );
        let (target, _) = extract_stage_usda(
            dir.path(),
            "target.usda",
            PUMP_TARGET_USDA,
            "rev:target",
            &config,
        );

        let default_diff_config = TypedDiffConfig::default();

        // 1. Cache miss computes and persists into Turso.
        let first =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &default_diff_config)
                .await
                .expect("initial comparison succeeds");
        assert_eq!(first.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_eq!(first.result.summary.instances.modified, 1);

        // 2. Second request hits Turso cache with identical result.
        let second =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &default_diff_config)
                .await
                .expect("cached comparison succeeds");
        assert_eq!(second.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(second.result, first.result);

        // 3. Different collect_field_details misses old entry and persists distinct key.
        let mut no_details_config = TypedDiffConfig::default();
        no_details_config.collect_field_details = false;
        let third =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &no_details_config)
                .await
                .expect("comparison with collect_field_details=false succeeds");
        assert_eq!(third.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_ne!(
            third.result.identity.to_canonical_key(),
            first.result.identity.to_canonical_key()
        );

        // 4. Different geometry tolerance misses old entries and persists distinct key.
        let mut custom_tol_config = TypedDiffConfig::default();
        custom_tol_config.geometry.tolerance_nanometers = 500_000;
        let fourth =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &custom_tol_config)
                .await
                .expect("comparison with custom tolerance succeeds");
        assert_eq!(fourth.source, ComparisonLoadSource::ComputedIntoTurso);

        let fourth_hit =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &custom_tol_config)
                .await
                .expect("second comparison with custom tolerance hits cache");
        assert_eq!(fourth_hit.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(fourth_hit.result, fourth.result);

        // Verify 3 distinct rows stored.
        let count_before_error: i64 = {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for row count");
            store
                .connection()
                .query("SELECT COUNT(*) FROM derived_comparisons", ())
                .await
                .expect("count query succeeds")
                .next()
                .await
                .expect("count row reads")
                .expect("count row exists")
                .get(0)
                .expect("count decodes")
        };
        assert_eq!(count_before_error, 3);

        // 5. Incompatible profile fails closed with error without touching cache.
        let mut incompatible_target = target.clone();
        incompatible_target.provenance.profile_id = Some("revit.custom".to_owned());
        let err = get_or_compute_comparison_result(
            &db_path,
            &baseline,
            &incompatible_target,
            &default_diff_config,
        )
        .await
        .expect_err("incompatible profile must fail closed");
        assert!(
            err.to_string()
                .contains("validating derived comparison compatibility"),
            "unexpected compatibility error: {err:#}"
        );

        // 6. Incompatible semantic config hash also fails closed without touching cache.
        let mut incompatible_config_target = target.clone();
        incompatible_config_target.provenance.config_hash = HashDigest::new([0xEE; 32]);
        assert!(
            get_or_compute_comparison_result(
                &db_path,
                &baseline,
                &incompatible_config_target,
                &default_diff_config,
            )
            .await
            .is_err()
        );

        let count_after_error: i64 = {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens after failed compatibility checks");
            store
                .connection()
                .query("SELECT COUNT(*) FROM derived_comparisons", ())
                .await
                .expect("count query succeeds")
                .next()
                .await
                .expect("count row reads")
                .expect("count row exists")
                .get(0)
                .expect("count decodes")
        };
        assert_eq!(count_after_error, count_before_error);
    });
}

#[test]
fn corrupt_comparison_row_purges_surgically_and_readonly_db_falls_back_non_destructively() {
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
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();

        let (baseline, baseline_prov) = extract_stage_usda(
            dir.path(),
            "base.usda",
            PUMP_BASELINE_USDA,
            "rev:base",
            &config,
        );
        let (target, _) = extract_stage_usda(
            dir.path(),
            "target.usda",
            PUMP_TARGET_USDA,
            "rev:target",
            &config,
        );
        let historical_snapshot =
            super::snapshot("commit-preserve", "snapshot-preserve", "keep-me", 3);

        // Seed snapshot + derived index + cached comparison.
        {
            let mut store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for seeding");
            store
                .put_snapshot(&historical_snapshot)
                .await
                .expect("historical snapshot persists");
            store
                .put_derived_index(&baseline, None)
                .await
                .expect("baseline derived index persists");
        }
        let diff_config = TypedDiffConfig::default();
        let initial = get_or_compute_comparison_result(&db_path, &baseline, &target, &diff_config)
            .await
            .expect("initial comparison caches");
        assert_eq!(initial.source, ComparisonLoadSource::ComputedIntoTurso);

        // Corrupt the cached derived_comparisons row JSON inside the healthy DB.
        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for corruption injection");
            store
                .connection()
                .execute(
                    "UPDATE derived_comparisons SET result_json = '{not valid json'",
                    (),
                )
                .await
                .expect("corrupt JSON writes");
        }

        // Surgical purge repairs the comparison row while keeping snapshots and derived_indices intact.
        let repaired = get_or_compute_comparison_result(&db_path, &baseline, &target, &diff_config)
            .await
            .expect("surgical purge repairs corrupt comparison row");
        assert_eq!(repaired.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_eq!(repaired.result, initial.result);

        {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens after surgical purge");
            let preserved_snapshot = store
                .get_snapshot(&historical_snapshot.snapshot_id)
                .await
                .expect("snapshot query succeeds")
                .expect("historical snapshot must survive surgical comparison purge");
            assert_eq!(preserved_snapshot.entities, historical_snapshot.entities);
            let preserved_derived = store
                .get_derived_index(&baseline_prov)
                .await
                .expect("derived index query succeeds")
                .expect("derived index must survive surgical comparison purge");
            assert_eq!(preserved_derived, baseline);
        }

        // Make database read-only and request an uncached config -> CanonicalFallback without unlinking DB.
        let mut perms = fs::metadata(&db_path)
            .expect("db metadata reads")
            .permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_path, perms).expect("db marked read-only");
        let readonly_guard = ReadOnlyGuard(db_path.clone());

        let mut uncached_cfg = TypedDiffConfig::default();
        uncached_cfg.collect_field_details = false;
        let fallback =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &uncached_cfg)
                .await
                .expect("read-only cache miss falls back canonically");
        assert!(
            matches!(
                fallback.source,
                ComparisonLoadSource::CanonicalFallback { .. }
            ),
            "expected CanonicalFallback on read-only DB, got {:?}",
            fallback.source
        );
        assert_eq!(fallback.result.summary, initial.result.summary);
        assert!(
            db_path.is_file(),
            "read-only DB file must never be unlinked"
        );

        drop(readonly_guard);
        let store = TursoSemanticStore::open(&db_path)
            .await
            .expect("store reopens after restoring writable permissions");
        assert!(
            store
                .get_snapshot(&historical_snapshot.snapshot_id)
                .await
                .expect("snapshot reads")
                .is_some()
        );
        assert!(
            store
                .get_derived_index(&baseline_prov)
                .await
                .expect("derived index reads")
                .is_some()
        );
    });
}

#[test]
fn end_to_end_multi_mesh_pump_modified_across_transform_properties_and_geometry() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (baseline, _) = extract_stage_usda(
        dir.path(),
        "pump_v1.usda",
        PUMP_BASELINE_USDA,
        "rev:1",
        &config,
    );
    let (target, _) = extract_stage_usda(
        dir.path(),
        "pump_v2.usda",
        PUMP_TARGET_USDA,
        "rev:2",
        &config,
    );

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instances.created, 0);
    assert_eq!(result.summary.instances.deleted, 0);
    assert_eq!(result.engineering_instances.len(), 1);

    let pump = &result.engineering_instances[0];
    assert_eq!(pump.presence, ChangePresence::Modified);
    assert!(pump.categories.contains(ChangeCategory::Transform));
    assert!(pump.categories.contains(ChangeCategory::Properties));
    assert!(pump.categories.contains(ChangeCategory::Geometry));

    // Non-additive per-category counts: one entity sets each independent category counter to 1.
    assert_eq!(result.summary.instance_categories.transform, 1);
    assert_eq!(result.summary.instance_categories.properties, 1);
    assert_eq!(result.summary.instance_categories.geometry, 1);
}

#[test]
fn end_to_end_verified_rename_reparent_vs_generic_prim_rename() {
    const BASELINE: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "GroupA"
    {
        def Xform "ValveA" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-1"
                    string name = "Supply Valve"
                }
            }
        )
        {
            double3 xformOp:translate = (1, 2, 3)
            uniform token[] xformOpOrder = ["xformOp:translate"]
        }

        def Xform "GenericBox"
        {
            double customTag = 1.0
        }
    }

    def Scope "GroupB"
    {
    }
}
"#;

    const RENAMED_REPARENTED_ONLY: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "GroupA"
    {
        def Xform "GenericBoxRenamed"
        {
            double customTag = 1.0
        }
    }

    def Scope "GroupB"
    {
        def Xform "ValveRenamed" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-1"
                    string name = "Supply Valve"
                }
            }
        )
        {
            double3 xformOp:translate = (1, 2, 3)
            uniform token[] xformOpOrder = ["xformOp:translate"]
        }
    }
}
"#;

    const RENAMED_REPARENTED_AND_MOVED: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "GroupA"
    {
    }

    def Scope "GroupB"
    {
        def Xform "ValveRenamed" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-1"
                    string name = "Supply Valve"
                }
            }
        )
        {
            double3 xformOp:translate = (10, 2, 3)
            uniform token[] xformOpOrder = ["xformOp:translate"]
        }
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (baseline, _) = extract_stage_usda(
        dir.path(),
        "rename_base.usda",
        BASELINE,
        "rev:base",
        &config,
    );
    let (reparented, _) = extract_stage_usda(
        dir.path(),
        "rename_only.usda",
        RENAMED_REPARENTED_ONLY,
        "rev:reparent",
        &config,
    );
    let (moved, _) = extract_stage_usda(
        dir.path(),
        "rename_moved.usda",
        RENAMED_REPARENTED_AND_MOVED,
        "rev:moved",
        &config,
    );

    // 1. Rename + reparent with identical transform -> Hierarchy only; generic prim -> Deleted + Created.
    let diff_hierarchy =
        compare_derived_indices(&baseline, &reparented, &TypedDiffConfig::default())
            .expect("hierarchy comparison succeeds");
    assert_eq!(diff_hierarchy.summary.instances.modified, 1);
    let valve = &diff_hierarchy.engineering_instances[0];
    assert_eq!(valve.old_prim_path.as_deref(), Some("/World/GroupA/ValveA"));
    assert_eq!(
        valve.new_prim_path.as_deref(),
        Some("/World/GroupB/ValveRenamed")
    );
    assert!(valve.categories.contains(ChangeCategory::Hierarchy));
    assert!(
        !valve.categories.contains(ChangeCategory::Transform),
        "reparent/rename without coordinate change must not set Transform: {:?}",
        valve.categories
    );

    assert!(
        diff_hierarchy
            .generic_technical_changes
            .iter()
            .any(|change| change.prim_path == "/World/GroupA/GenericBox"
                && change.presence == ChangePresence::Deleted),
        "renamed generic prim must appear as Deleted, never auto-matched"
    );
    assert!(
        diff_hierarchy
            .generic_technical_changes
            .iter()
            .any(
                |change| change.prim_path == "/World/GroupA/GenericBoxRenamed"
                    && change.presence == ChangePresence::Created
            ),
        "renamed generic prim must appear as Created, never auto-matched"
    );

    // 2. Rename + reparent + translate change -> Hierarchy | Transform.
    let diff_moved = compare_derived_indices(&baseline, &moved, &TypedDiffConfig::default())
        .expect("hierarchy+transform comparison succeeds");
    let valve_moved = &diff_moved.engineering_instances[0];
    assert!(valve_moved.categories.contains(ChangeCategory::Hierarchy));
    assert!(valve_moved.categories.contains(ChangeCategory::Transform));
}

#[test]
fn end_to_end_sibling_declaration_reorder_vs_explicit_reorder_name_children() {
    const BASELINE: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "Group"
    {
        def Xform "Alpha" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-alpha"
                }
            }
        )
        {
        }

        def Xform "Beta" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-beta"
                }
            }
        )
        {
        }
    }
}
"#;

    const DECLARATION_SWAPPED: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "Group"
    {
        def Xform "Beta" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-beta"
                }
            }
        )
        {
        }

        def Xform "Alpha" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-alpha"
                }
            }
        )
        {
        }
    }
}
"#;

    const EXPLICIT_REORDER: &str = r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Scope "Group"
    {
        reorder nameChildren = ["Beta", "Alpha"]

        def Xform "Alpha" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-alpha"
                }
            }
        )
        {
        }

        def Xform "Beta" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "item-beta"
                }
            }
        )
        {
        }
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (baseline, _) =
        extract_stage_usda(dir.path(), "order_base.usda", BASELINE, "rev:base", &config);
    let (swapped, _) = extract_stage_usda(
        dir.path(),
        "order_swapped.usda",
        DECLARATION_SWAPPED,
        "rev:swapped",
        &config,
    );
    let (explicit, _) = extract_stage_usda(
        dir.path(),
        "order_explicit.usda",
        EXPLICIT_REORDER,
        "rev:explicit",
        &config,
    );

    // 1. Sibling declaration swap without reorder nameChildren -> RepresentationOrderOnly, 0 engineering changes.
    let diff_swapped = compare_derived_indices(&baseline, &swapped, &TypedDiffConfig::default())
        .expect("declaration swap comparison succeeds");
    assert_eq!(diff_swapped.summary.instances.created, 0);
    assert_eq!(diff_swapped.summary.instances.deleted, 0);
    assert_eq!(diff_swapped.summary.instances.modified, 0);
    assert_eq!(diff_swapped.summary.types.created, 0);
    assert_eq!(diff_swapped.summary.types.deleted, 0);
    assert_eq!(diff_swapped.summary.types.modified, 0);
    assert!(
        diff_swapped.summary.representation_only_change_count > 0,
        "sibling declaration swap must record RepresentationOrderOnly"
    );
    assert!(
        diff_swapped
            .technical_changes
            .iter()
            .any(|rec| rec.change_kind == TechnicalChangeKind::RepresentationOrderOnly)
    );

    // 2. Explicit `reorder nameChildren` -> Hierarchy change.
    let diff_explicit = compare_derived_indices(&baseline, &explicit, &TypedDiffConfig::default())
        .expect("explicit reorder comparison succeeds");
    assert!(
        diff_explicit
            .technical_changes
            .iter()
            .any(|rec| rec.category == ChangeCategory::Hierarchy
                && rec.change_kind != TechnicalChangeKind::RepresentationOrderOnly),
        "explicit reorder nameChildren must emit a Hierarchy change"
    );
    assert!(
        diff_explicit
            .generic_technical_changes
            .iter()
            .any(|change| change.prim_path == "/World/Group"
                && change.categories.contains(ChangeCategory::Hierarchy))
    );
}

#[test]
fn end_to_end_animated_translate_time_samples_and_interpolation_set_transform_and_temporal() {
    const BASELINE: &str = r#"#usda 1.0
(
    defaultPrim = "World"
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 10
)

def Xform "World"
{
    def Xform "Crane" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "crane-1"
            }
        }
    )
    {
        double3 xformOp:translate (
            interpolation = "linear"
        )
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            10: (1, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;

    const TARGET: &str = r#"#usda 1.0
(
    defaultPrim = "World"
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 10
)

def Xform "World"
{
    def Xform "Crane" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "crane-1"
            }
        }
    )
    {
        double3 xformOp:translate (
            interpolation = "held"
        )
        double3 xformOp:translate.timeSamples = {
            0: (0, 0, 0),
            5: (2, 0, 0),
            10: (5, 0, 0),
        }
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (baseline, _) = extract_stage_usda(dir.path(), "anim_v1.usda", BASELINE, "rev:1", &config);
    let (target, _) = extract_stage_usda(dir.path(), "anim_v2.usda", TARGET, "rev:2", &config);

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("animated comparison succeeds");
    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instance_categories.transform, 1);
    assert_eq!(result.summary.instance_categories.temporal_modified, 1);

    let crane = &result.engineering_instances[0];
    assert!(crane.categories.contains(ChangeCategory::Transform));
    assert!(!crane.temporal_qualifiers.is_empty());
    assert!(
        result
            .technical_changes
            .iter()
            .all(|rec| rec.category == ChangeCategory::Transform),
        "temporal edits on xformOp:translate must classify under Transform with zero separate timeline category"
    );
}

#[test]
fn end_to_end_shared_type_material_stage_units_and_unidentified_parent_stay_in_separate_buckets() {
    const BASELINE: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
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
            custom double customStrength = 8.8
        }
    }

    def Scope "Materials"
    {
        def Material "Steel"
        {
            custom double customRoughness = 0.4
        }
    }

    def Xform "UnidentifiedRack"
    {
        custom double customRackLoad = 100.0

        def Xform "Bolt_001" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-001"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }

        def Xform "Bolt_002" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-002"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }

        def Xform "Bolt_003" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-003"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }
    }
}
"#;

    const TARGET: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 0.01
    upAxis = "Z"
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
            custom double customStrength = 10.9
        }
    }

    def Scope "Materials"
    {
        def Material "Steel"
        {
            custom double customRoughness = 0.25
        }
    }

    def Xform "UnidentifiedRack"
    {
        custom double customRackLoad = 250.0

        def Xform "Bolt_001" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-001"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }

        def Xform "Bolt_002" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-002"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }

        def Xform "Bolt_003" (
            inherits = </Root/Types/BoltType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "bolt-003"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Steel>
        }
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (baseline, _) =
        extract_stage_usda(dir.path(), "shared_v1.usda", BASELINE, "rev:1", &config);
    let (target, _) = extract_stage_usda(dir.path(), "shared_v2.usda", TARGET, "rev:2", &config);

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("shared bucket comparison succeeds");

    // Zero multiplication of direct instance counts: all 3 bolts remain unchanged!
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.summary.instances.unchanged, 3);

    // Each shared/generic/stage domain stays in its dedicated bucket.
    assert_eq!(result.summary.types.modified, 1);
    assert_eq!(result.summary.shared_materials.modified, 1);
    assert!(result.summary.stage_and_layers.modified >= 1);
    assert!(result.summary.generic_technical.modified >= 1);
}

#[test]
fn end_to_end_duplicate_native_id_collision_emits_ambiguous_diagnostic_and_blocks_fast_path() {
    const COLLIDING_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
)

def Xform "Root"
{
    def Xform "DupA" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "dup-99"
            }
        }
    )
    {
    }

    def Xform "DupB" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "dup-99"
            }
        }
    )
    {
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();
    let (index, _) = extract_stage_usda(
        dir.path(),
        "collision.usda",
        COLLIDING_USDA,
        "rev:1",
        &config,
    );

    let result = compare_derived_indices(&index, &index, &TypedDiffConfig::default())
        .expect("collision comparison succeeds");

    assert!(
        !result.fast_path_unchanged,
        "identical colliding indices must never take the unchanged fast path"
    );
    assert!(result.summary.unresolved_identity_count >= 1);
    assert!(result.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::AmbiguousEngineeringIdentity { key, .. }
            if key.native_id() == "dup-99"
    )));
}

#[test]
fn end_to_end_retriangulated_usda_persists_unchanged_and_proves_equivalent_with_zero_impacts() {
    const BASELINE_QUAD_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Xform "Panel" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "panel-001"
                string name = "Floor Panel"
            }
        }
    )
    {
        def Mesh "Face"
        {
            int[] faceVertexCounts = [4]
            int[] faceVertexIndices = [0, 1, 2, 3]
            point3f[] points = [(0, 0, 0), (2, 0, 0), (2, 2, 0), (0, 2, 0)]
        }
    }
}
"#;

    const TARGET_RETRIANGULATED_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Xform "Panel" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "panel-001"
                string name = "Floor Panel"
            }
        }
    )
    {
        def Mesh "Face"
        {
            int[] faceVertexCounts = [3, 3, 3, 3]
            int[] faceVertexIndices = [0, 1, 4, 1, 2, 4, 2, 3, 4, 3, 0, 4]
            point3f[] points = [(0, 0, 0), (2, 0, 0), (2, 2, 0), (0, 2, 0), (1, 1, 0)]
        }
    }
}
"#;

    let dir = tempfile::tempdir().expect("tempdir creates");
    let config = SemanticConfig::default();

    let (baseline, _) =
        extract_stage_usda(dir.path(), "retri_v1", BASELINE_QUAD_USDA, "rev:1", &config);
    let target_stage_path = dir.path().join("retri_v2").join("stage.usda");
    let (target, _) = extract_stage_usda(
        dir.path(),
        "retri_v2",
        TARGET_RETRIANGULATED_USDA,
        "rev:2",
        &config,
    );
    let persisted_before = fs::read(&target_stage_path).expect("target usda bytes read");

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("retriangulated comparison succeeds");

    // Newly converted re-triangulated .usda must remain untouched on disk.
    let persisted_after = fs::read(&target_stage_path).expect("target usda bytes re-read");
    assert_eq!(persisted_after, persisted_before);
    assert_eq!(
        String::from_utf8(persisted_after).expect("valid utf8"),
        TARGET_RETRIANGULATED_USDA
    );

    assert_eq!(result.geometry_evaluations.len(), 1);
    assert!(matches!(
        result.geometry_evaluations[0].outcome,
        GeometryEquivalenceOutcome::ProvenEquivalent { .. }
    ));
    assert_eq!(result.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(result.summary.geometry_uncertain_count, 0);

    // Zero engineering geometry changes, retained suppressed technical diffs, zero impacts.
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.summary.instances.unchanged, 1);
    assert_eq!(result.engineering_instances.len(), 1);
    assert_eq!(
        result.engineering_instances[0].presence,
        ChangePresence::Unchanged
    );
    assert!(
        !result.engineering_instances[0]
            .categories
            .contains(ChangeCategory::Geometry)
    );

    let geom_technical: Vec<_> = result
        .technical_changes
        .iter()
        .filter(|rec| rec.category == ChangeCategory::Geometry)
        .collect();
    assert!(
        !geom_technical.is_empty(),
        "raw geometry technical diffs must be retained for auditability"
    );
    assert!(
        geom_technical.iter().all(|rec| rec.engineering_suppressed
            && rec
                .classification_reason
                .contains("proven physically equivalent")),
        "retained geometry diffs must be marked suppressed with equivalence provenance"
    );

    assert!(result.impacted_occurrences.is_empty());
    assert_eq!(result.summary.impacted_occurrence_count, 0);
    assert!(result.uncertain_impacts.is_empty());
}

#[test]
fn comparison_cache_isolates_geometry_mode_and_tolerance_and_round_trips_equivalence_and_impacts() {
    const BASELINE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Scope "Materials"
    {
        def Material "Steel"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.4
            }
        }
    }

    def Xform "Panel" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "panel-tol-001"
                string name = "Tolerance Panel"
            }
        }
    )
    {
        rel material:binding = </Root/Materials/Steel>

        def Mesh "Face"
        {
            int[] faceVertexCounts = [4]
            int[] faceVertexIndices = [0, 1, 2, 3]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
        }
    }

    def Xform "SubdivShell" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "subdiv-001"
                string name = "Subdiv Shell"
            }
        }
    )
    {
        def Mesh "Shell"
        {
            uniform token subdivisionScheme = "catmullClark"
            int[] faceVertexCounts = [4]
            int[] faceVertexIndices = [0, 1, 2, 3]
            point3f[] points = [(2, 0, 0), (3, 0, 0), (3, 1, 0), (2, 1, 0)]
        }
    }
}
"#;

    const TARGET_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Scope "Materials"
    {
        def Material "Steel"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.2
            }
        }
    }

    def Xform "Panel" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "panel-tol-001"
                string name = "Tolerance Panel"
            }
        }
    )
    {
        rel material:binding = </Root/Materials/Steel>

        def Mesh "Face"
        {
            int[] faceVertexCounts = [3, 3]
            int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
            point3f[] points = [(0, 0, 0.00005), (1, 0, 0.00005), (1, 1, 0.00005), (0, 1, 0.00005)]
        }
    }

    def Xform "SubdivShell" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "subdiv-001"
                string name = "Subdiv Shell"
            }
        }
    )
    {
        def Mesh "Shell"
        {
            uniform token subdivisionScheme = "catmullClark"
            int[] faceVertexCounts = [3, 3]
            int[] faceVertexIndices = [0, 1, 2, 0, 2, 3]
            point3f[] points = [(2, 0, 0), (3, 0, 0), (3, 1, 0), (2, 1, 0)]
        }
    }
}
"#;

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();

        let (baseline, _) =
            extract_stage_usda(dir.path(), "mode_base", BASELINE_USDA, "rev:base", &config);
        let (target, _) = extract_stage_usda(
            dir.path(),
            "mode_target",
            TARGET_USDA,
            "rev:target",
            &config,
        );

        // 1. ProgressiveEquivalence at default 100_000 nm tolerance.
        let progressive_cfg = TypedDiffConfig::default();
        let prog_miss =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &progressive_cfg)
                .await
                .expect("progressive comparison computes");
        assert_eq!(prog_miss.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_eq!(prog_miss.result.summary.geometry_proven_equivalent_count, 1);
        assert_eq!(prog_miss.result.summary.geometry_uncertain_count, 1);
        assert_eq!(prog_miss.result.geometry_evaluations.len(), 2);
        // Only Panel (SharedMaterialChange) is a verified impact; uncertain-only SubdivShell stays strictly in uncertain_impacts.
        assert_eq!(prog_miss.result.summary.impacted_occurrence_count, 1);
        assert_eq!(
            prog_miss.result.impacted_occurrences[0].prim_path,
            "/Root/Panel"
        );
        assert!(
            prog_miss
                .result
                .impacted_occurrences
                .iter()
                .all(|occ| occ.prim_path != "/Root/SubdivShell")
        );
        assert_eq!(prog_miss.result.summary.uncertain_impact_count, 1);
        assert!(prog_miss.result.uncertain_impacts.iter().any(|u| {
            u.prim_path == "/Root/SubdivShell"
                && matches!(
                    u.reason,
                    UncertainImpactReason::UncertainGeometryEquivalence { .. }
                )
        }));

        let panel_prog = prog_miss
            .result
            .engineering_instances
            .iter()
            .find(|inst| inst.key.native_id() == "panel-tol-001")
            .expect("panel instance present");
        assert_eq!(panel_prog.presence, ChangePresence::Unchanged);
        let subdiv_prog = prog_miss
            .result
            .engineering_instances
            .iter()
            .find(|inst| inst.key.native_id() == "subdiv-001")
            .expect("subdiv instance present");
        assert_eq!(subdiv_prog.presence, ChangePresence::Modified);
        assert!(subdiv_prog.categories.contains(ChangeCategory::Geometry));

        let prog_hit =
            get_or_compute_comparison_result(&db_path, &baseline, &target, &progressive_cfg)
                .await
                .expect("progressive comparison hits cache");
        assert_eq!(prog_hit.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(prog_hit.result, prog_miss.result);

        // 2. ExactSignatureOnly mode misses cache and suppresses nothing.
        let mut exact_cfg = TypedDiffConfig::default();
        exact_cfg.geometry.mode = GeometryComparisonMode::ExactSignatureOnly;
        let exact_miss = get_or_compute_comparison_result(&db_path, &baseline, &target, &exact_cfg)
            .await
            .expect("exact-only comparison computes");
        assert_eq!(exact_miss.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_ne!(
            exact_miss.result.identity.to_canonical_key(),
            prog_miss.result.identity.to_canonical_key()
        );
        assert!(exact_miss.result.geometry_evaluations.is_empty());
        assert_eq!(
            exact_miss.result.summary.geometry_proven_equivalent_count,
            0
        );
        assert_eq!(exact_miss.result.summary.geometry_uncertain_count, 0);
        assert_eq!(exact_miss.result.summary.uncertain_impact_count, 0);
        assert_eq!(exact_miss.result.summary.impacted_occurrence_count, 2);
        let panel_exact = exact_miss
            .result
            .engineering_instances
            .iter()
            .find(|inst| inst.key.native_id() == "panel-tol-001")
            .expect("panel instance present");
        assert_eq!(panel_exact.presence, ChangePresence::Modified);
        assert!(panel_exact.categories.contains(ChangeCategory::Geometry));

        let exact_hit = get_or_compute_comparison_result(&db_path, &baseline, &target, &exact_cfg)
            .await
            .expect("exact-only comparison hits cache");
        assert_eq!(exact_hit.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(exact_hit.result, exact_miss.result);

        // 3. ProgressiveEquivalence with tighter 10_000 nm tolerance misses cache and flags 50_000 nm shift.
        let mut tight_cfg = TypedDiffConfig::default();
        tight_cfg.geometry.tolerance_nanometers = 10_000;
        let tight_miss = get_or_compute_comparison_result(&db_path, &baseline, &target, &tight_cfg)
            .await
            .expect("tight-tolerance comparison computes");
        assert_eq!(tight_miss.source, ComparisonLoadSource::ComputedIntoTurso);
        assert_ne!(
            tight_miss.result.identity.to_canonical_key(),
            prog_miss.result.identity.to_canonical_key()
        );
        assert_eq!(
            tight_miss.result.summary.geometry_proven_equivalent_count,
            0
        );
        let panel_tight = tight_miss
            .result
            .engineering_instances
            .iter()
            .find(|inst| inst.key.native_id() == "panel-tol-001")
            .expect("panel instance present");
        assert_eq!(panel_tight.presence, ChangePresence::Modified);
        assert!(panel_tight.categories.contains(ChangeCategory::Geometry));

        let tight_hit = get_or_compute_comparison_result(&db_path, &baseline, &target, &tight_cfg)
            .await
            .expect("tight-tolerance comparison hits cache");
        assert_eq!(tight_hit.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(tight_hit.result, tight_miss.result);

        // All 3 configs persisted as distinct cache entries.
        let row_count: i64 = {
            let store = TursoSemanticStore::open(&db_path)
                .await
                .expect("store opens for row count");
            store
                .connection()
                .query("SELECT COUNT(*) FROM derived_comparisons", ())
                .await
                .expect("count query succeeds")
                .next()
                .await
                .expect("count row reads")
                .expect("count row exists")
                .get(0)
                .expect("count decodes")
        };
        assert_eq!(row_count, 3);
    });
}

#[test]
fn end_to_end_usda_shared_type_material_and_parent_group_move_round_trips_in_turso() {
    const BASELINE_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Scope "Types"
    {
        def Xform "ValveType" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "type"
                    string id = "valve-type-dn50"
                    string name = "Gate Valve DN50"
                }
            }
        )
        {
            custom double customPressureRating = 16.0
        }
    }

    def Scope "Materials"
    {
        def Material "Coating"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.4
            }
        }

        def Material "Chrome"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.1
            }
        }
    }

    def Xform "Rack"
    {
        double3 xformOp:translate = (0, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Xform "Valve_01" (
            inherits = </Root/Types/ValveType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-001"
                    string name = "Supply Valve 01"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Coating>

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }
        }

        def Xform "Valve_02" (
            inherits = </Root/Types/ValveType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-002"
                    string name = "Return Valve 02"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Chrome>

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
            }
        }
    }
}
"#;

    const TARGET_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Root"
    metersPerUnit = 1.0
    upAxis = "Z"
)

def Xform "Root"
{
    def Scope "Types"
    {
        def Xform "ValveType" (
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "type"
                    string id = "valve-type-dn50"
                    string name = "Gate Valve DN50"
                }
            }
        )
        {
            custom double customPressureRating = 25.0
        }
    }

    def Scope "Materials"
    {
        def Material "Coating"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.2
            }
        }

        def Material "Chrome"
        {
            def Shader "Surface"
            {
                float inputs:roughness = 0.1
            }
        }
    }

    def Xform "Rack"
    {
        double3 xformOp:translate = (5, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]

        def Xform "Valve_01" (
            inherits = </Root/Types/ValveType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-001"
                    string name = "Supply Valve 01"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Coating>

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }
        }

        def Xform "Valve_02" (
            inherits = </Root/Types/ValveType>
            customData = {
                dictionary nemeton = {
                    string source = "revit"
                    string role = "instance"
                    string id = "valve-002"
                    string name = "Return Valve 02"
                }
            }
        )
        {
            rel material:binding = </Root/Materials/Chrome>

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
            }
        }
    }
}
"#;

    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();

        let (baseline, _) = extract_stage_usda(
            dir.path(),
            "impact_base",
            BASELINE_USDA,
            "rev:base",
            &config,
        );
        let (target, _) = extract_stage_usda(
            dir.path(),
            "impact_target",
            TARGET_USDA,
            "rev:target",
            &config,
        );

        let diff_config = TypedDiffConfig::default();
        let miss = get_or_compute_comparison_result(&db_path, &baseline, &target, &diff_config)
            .await
            .expect("impact comparison computes");
        assert_eq!(miss.source, ComparisonLoadSource::ComputedIntoTurso);

        let res = &miss.result;
        // Zero direct instance multiplication.
        assert_eq!(res.summary.instances.modified, 0);
        assert_eq!(res.summary.instances.unchanged, 2);
        assert_eq!(res.summary.types.modified, 1);
        assert_eq!(res.summary.shared_materials.modified, 1);
        assert!(res.summary.generic_technical.modified >= 1);

        // Two deduplicated indirectly impacted valve occurrences (sub-meshes rolled up).
        assert_eq!(res.summary.impacted_occurrence_count, 2);
        assert_eq!(res.summary.direct_impacted_occurrence_count, 0);
        assert_eq!(res.summary.indirect_impacted_occurrence_count, 2);
        assert_eq!(res.impacted_occurrences.len(), 2);

        let by_path: BTreeMap<&str, &ImpactedOccurrence> = res
            .impacted_occurrences
            .iter()
            .map(|occ| (occ.prim_path.as_str(), occ))
            .collect();

        let v1 = by_path["/Root/Rack/Valve_01"];
        assert!(!v1.is_direct);
        assert!(v1.is_indirect);
        assert!(v1.effective_world_transform_changed);
        assert!(v1.effective_material_changed);
        assert!(v1.causes.iter().any(|c| matches!(
            &c.kind,
            ImpactCauseKind::SharedTypeChange { type_key, .. }
                if type_key.native_id() == "valve-type-dn50" && !c.is_direct
        )));
        assert!(v1.causes.iter().any(|c| matches!(
            &c.kind,
            ImpactCauseKind::SharedMaterialChange { material_prim_path, .. }
                if material_prim_path == "/Root/Materials/Coating" && !c.is_direct
        )));
        assert!(v1.causes.iter().any(|c| matches!(
            &c.kind,
            ImpactCauseKind::ParentGroupChange { prim_path, .. }
                if prim_path == "/Root/Rack" && !c.is_direct
        )));

        let v2 = by_path["/Root/Rack/Valve_02"];
        assert!(!v2.is_direct);
        assert!(v2.is_indirect);
        assert!(v2.effective_world_transform_changed);
        assert!(!v2.effective_material_changed);
        assert!(v2.causes.iter().any(|c| matches!(
            &c.kind,
            ImpactCauseKind::SharedTypeChange { type_key, .. }
                if type_key.native_id() == "valve-type-dn50" && !c.is_direct
        )));
        assert!(v2.causes.iter().any(|c| matches!(
            &c.kind,
            ImpactCauseKind::ParentGroupChange { prim_path, .. }
                if prim_path == "/Root/Rack" && !c.is_direct
        )));
        assert!(
            !v2.causes
                .iter()
                .any(|c| matches!(&c.kind, ImpactCauseKind::SharedMaterialChange { .. }))
        );

        // Lossless Turso cache round-trip.
        let hit = get_or_compute_comparison_result(&db_path, &baseline, &target, &diff_config)
            .await
            .expect("impact comparison hits cache");
        assert_eq!(hit.source, ComparisonLoadSource::CachedTurso);
        assert_eq!(hit.result, miss.result);
    });
}

#[test]
fn oversized_comparison_result_exceeding_persistence_ceiling_falls_back_without_writing_turso() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir creates");
        let db_path = dir.path().join("cache").join("semantic-snapshots.db");
        let config = SemanticConfig::default();

        let (baseline, _) = extract_stage_usda(
            dir.path(),
            "oversized_base",
            PUMP_BASELINE_USDA,
            "rev:base",
            &config,
        );
        let (mut target, _) = extract_stage_usda(
            dir.path(),
            "oversized_target",
            PUMP_TARGET_USDA,
            "rev:target",
            &config,
        );

        // Inflate target engineering entity display names so the serialized
        // SemanticComparisonResult JSON cleanly exceeds the 32 MiB ceiling.
        let scope = SourceDocumentScope::try_new("model:plant-a").expect("valid scope");
        let template_record = target
            .engineering_entities
            .values()
            .next()
            .expect("target has at least one engineering entity")
            .clone();
        let large_name = "X".repeat(1024 * 1024);
        for idx in 0..34_u32 {
            let key = usd_model::EngineeringEntityKey::try_new(
                scope.clone(),
                "revit",
                usd_model::EngineeringRole::Instance,
                format!("bulk-entity-{idx:03}"),
            )
            .expect("valid engineering key");
            let mut record = template_record.clone();
            record.key = key.clone();
            record.display_name = Some(large_name.clone());
            target.engineering_entities.insert(key, record);
        }

        let diff_config = TypedDiffConfig::default();
        let outcome = get_or_compute_comparison_result(&db_path, &baseline, &target, &diff_config)
            .await
            .expect("oversized comparison computes cleanly via canonical fallback");
        assert!(
            matches!(
                &outcome.source,
                ComparisonLoadSource::CanonicalFallback { reason }
                    if reason.contains("exceeded")
            ),
            "expected CanonicalFallback due to size ceiling, got {:?}",
            outcome.source
        );
        assert!(
            outcome.result.summary.instances.created >= 34,
            "canonical comparison result must still be complete and accurate"
        );

        // Turso must NOT contain any persisted oversized row and DB size must stay small.
        let store = TursoSemanticStore::open(&db_path)
            .await
            .expect("store opens after oversized comparison fallback");
        let row_count: i64 = store
            .connection()
            .query("SELECT COUNT(*) FROM derived_comparisons", ())
            .await
            .expect("count query succeeds")
            .next()
            .await
            .expect("count row reads")
            .expect("count row exists")
            .get(0)
            .expect("count decodes");
        assert_eq!(
            row_count, 0,
            "oversized comparison must never be inserted into derived_comparisons"
        );
        drop(store);

        let db_len = fs::metadata(&db_path).expect("db metadata").len();
        assert!(
            db_len < 4 * 1024 * 1024,
            "Turso DB must stay compact instead of bloating on oversized comparison (len={db_len})"
        );
    });
}
