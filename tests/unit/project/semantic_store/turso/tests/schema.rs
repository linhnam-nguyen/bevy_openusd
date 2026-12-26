use super::super::TursoSemanticStore;
use super::runtime;
use crate::semantic::store::test_support::SCHEMA_VERSION;

#[test]
fn schema_migration_creates_durable_snapshot_tables() {
    runtime().block_on(async {
        let store = TursoSemanticStore::open_memory()
            .await
            .expect("durable store opens");
        let mut rows = store
            .connection()
            .query(
                "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
                (),
            )
            .await
            .expect("migration query succeeds");
        let row = rows
            .next()
            .await
            .expect("migration row reads")
            .expect("migration row exists");
        assert_eq!(row.get::<i64>(0).expect("version decodes"), SCHEMA_VERSION);

        let row = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM pragma_table_info('properties')
                 WHERE name IN ('quantity_id', 'canonical_unit_id', 'source_unit_id')",
                (),
            )
            .await
            .expect("property schema query succeeds")
            .next()
            .await
            .expect("property schema row reads")
            .expect("property schema row exists");
        assert_eq!(row.get::<i64>(0).expect("property column count decodes"), 3);

        let row = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM pragma_table_info('snapshots')
                 WHERE name = 'snapshot_json'",
                (),
            )
            .await
            .expect("snapshot schema query succeeds")
            .next()
            .await
            .expect("snapshot schema row reads")
            .expect("snapshot schema row exists");
        assert_eq!(row.get::<i64>(0).expect("snapshot_json count decodes"), 1);

        for derived_table in [
            "derived_indices",
            "derived_engineering_entities",
            "derived_type_instances",
            "derived_engineering_specs",
            "derived_occurrences",
            "derived_runtime_occurrence_map",
            "derived_dependencies",
            "derived_comparisons",
        ] {
            let row = store
                .connection()
                .query(
                    &format!("SELECT COUNT(*) FROM pragma_table_info('{derived_table}')"),
                    (),
                )
                .await
                .unwrap_or_else(|err| panic!("schema query for {derived_table} failed: {err}"))
                .next()
                .await
                .expect("derived schema row reads")
                .expect("derived schema row exists");
            assert!(
                row.get::<i64>(0).expect("column count decodes") > 0,
                "expected derived table {derived_table} to be created"
            );
        }
    });
}

#[test]
fn v4_to_v5_migration_preserves_existing_snapshot_rows_and_adds_derived_tables() {
    runtime().block_on(async {
        let database = turso::Builder::new_local(":memory:")
            .build()
            .await
            .expect("v4 database builds");
        let mut connection = database.connect().expect("v4 connection opens");
        connection
            .execute_batch(
                r#"
                CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY NOT NULL);
                INSERT INTO schema_migrations(version) VALUES (2);
                INSERT INTO schema_migrations(version) VALUES (4);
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
                "#,
            )
            .await
            .expect("v4 schema creates");

        let semantic_snapshot = super::snapshot("commit-v4", "snapshot-v4", "preserved", 7);
        let entity = semantic_snapshot
            .entities
            .values()
            .next()
            .expect("v4 snapshot has entity");
        let payload = serde_json::to_string(&semantic_snapshot).expect("snapshot serializes");
        connection
            .execute(
                "INSERT INTO snapshots
                    (snapshot_id, source_kind, git_oid, live_revision, config_hash,
                     created_at_unix_ms, snapshot_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                turso::params![
                    "snapshot-v4".to_owned(),
                    "git_commit".to_owned(),
                    "commit-v4".to_owned(),
                    turso::Value::Null,
                    semantic_snapshot.config_hash.to_hex(),
                    10_i64,
                    payload,
                ],
            )
            .await
            .expect("v4 snapshot inserts");
        connection
            .execute(
                "INSERT INTO snapshot_aliases (git_oid, snapshot_id) VALUES (?1, ?2)",
                turso::params!["commit-v4".to_owned(), "snapshot-v4".to_owned()],
            )
            .await
            .expect("v4 alias inserts");
        connection
            .execute(
                "INSERT INTO entities
                    (snapshot_id, entity_key, identity_source, prim_path, display_name,
                     category, family, type_name, type_id, bim_enabled, transform_hash,
                     topology_hash, shape_hash, metadata_hash, full_hash, tx_mm, ty_mm, tz_mm)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                turso::params![
                    "snapshot-v4".to_owned(),
                    entity.key.0.clone(),
                    "prim_path".to_owned(),
                    entity.prim_path.clone(),
                    "Wall".to_owned(),
                    "Architecture".to_owned(),
                    "Wall".to_owned(),
                    "IfcWall".to_owned(),
                    "wall-type".to_owned(),
                    0_i64,
                    entity.transform.hash.to_hex(),
                    turso::Value::Null,
                    turso::Value::Null,
                    entity.metadata_hash.to_hex(),
                    entity.full_hash.to_hex(),
                    7_i64,
                    0_i64,
                    0_i64,
                ],
            )
            .await
            .expect("v4 entity inserts");
        connection
            .execute(
                "INSERT INTO properties
                    (snapshot_id, entity_key, name, value_kind, value_text,
                     value_integer, value_real, value_hash, quantity_id,
                     canonical_unit_id, source_unit_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                turso::params![
                    "snapshot-v4".to_owned(),
                    entity.key.0.clone(),
                    "Comments".to_owned(),
                    "text".to_owned(),
                    "preserved".to_owned(),
                    turso::Value::Null,
                    turso::Value::Null,
                    "hash-v4".to_owned(),
                    turso::Value::Null,
                    turso::Value::Null,
                    turso::Value::Null,
                ],
            )
            .await
            .expect("v4 property inserts");

        crate::semantic::store::migration::apply(&mut connection)
            .await
            .expect("v4 to v5 migration succeeds");

        let version = connection
            .query(
                "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
                (),
            )
            .await
            .expect("migration version queries")
            .next()
            .await
            .expect("migration version reads")
            .expect("migration version exists")
            .get::<i64>(0)
            .expect("migration version decodes");
        assert_eq!(version, SCHEMA_VERSION);

        let preserved_comment = connection
            .query(
                "SELECT value_text FROM properties WHERE snapshot_id = ?1 AND name = 'Comments'",
                turso::params!["snapshot-v4".to_owned()],
            )
            .await
            .expect("preserved property queries")
            .next()
            .await
            .expect("preserved property reads")
            .expect("preserved property exists")
            .get::<String>(0)
            .expect("preserved property decodes");
        assert_eq!(preserved_comment, "preserved");

        let alias_target = connection
            .query(
                "SELECT snapshot_id FROM snapshot_aliases WHERE git_oid = ?1",
                turso::params!["commit-v4".to_owned()],
            )
            .await
            .expect("preserved alias queries")
            .next()
            .await
            .expect("preserved alias reads")
            .expect("preserved alias exists")
            .get::<String>(0)
            .expect("preserved alias decodes");
        assert_eq!(alias_target, "snapshot-v4");

        let derived_count = connection
            .query("SELECT COUNT(*) FROM derived_indices", ())
            .await
            .expect("derived_indices table exists after migration")
            .next()
            .await
            .expect("derived_indices count reads")
            .expect("derived_indices count exists")
            .get::<i64>(0)
            .expect("derived_indices count decodes");
        assert_eq!(derived_count, 0);

        let comparison_count = connection
            .query("SELECT COUNT(*) FROM derived_comparisons", ())
            .await
            .expect("derived_comparisons table exists after migration")
            .next()
            .await
            .expect("derived_comparisons count reads")
            .expect("derived_comparisons count exists")
            .get::<i64>(0)
            .expect("derived_comparisons count decodes");
        assert_eq!(comparison_count, 0);
    });
}

#[test]
fn legacy_bim_rows_are_backfilled_transactionally_and_idempotently() {
    runtime().block_on(async {
        let database = turso::Builder::new_local(":memory:")
            .build()
            .await
            .expect("legacy durable database builds");
        let mut connection = database.connect().expect("legacy durable connection opens");
        connection
            .execute_batch(
                r#"
                CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY NOT NULL);
                INSERT INTO schema_migrations(version) VALUES (2);
                CREATE TABLE snapshots (
                    snapshot_id TEXT PRIMARY KEY NOT NULL,
                    source_kind TEXT NOT NULL,
                    git_oid TEXT,
                    live_revision INTEGER,
                    config_hash TEXT NOT NULL,
                    created_at_unix_ms INTEGER NOT NULL,
                    snapshot_json TEXT NOT NULL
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
                    PRIMARY KEY (snapshot_id, entity_key, name)
                );
                "#,
            )
            .await
            .expect("legacy durable schema creates");

        let mut semantic_snapshot = super::snapshot("commit-a", "snapshot-a", "A", 1);
        semantic_snapshot
            .entities
            .values_mut()
            .next()
            .expect("legacy BIM entity exists")
            .semantic
            .bim
            .element_id = Some("element-42".to_owned());
        let payload = serde_json::to_string(&semantic_snapshot).expect("snapshot serializes");
        connection
            .execute(
                "INSERT INTO snapshots
                    (snapshot_id, source_kind, git_oid, live_revision, config_hash,
                     created_at_unix_ms, snapshot_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                turso::params![
                    "snapshot-a".to_owned(),
                    "git_commit".to_owned(),
                    "commit-a".to_owned(),
                    turso::Value::Null,
                    semantic_snapshot.config_hash.to_hex(),
                    1_i64,
                    payload,
                ],
            )
            .await
            .expect("legacy durable snapshot inserts");
        connection
            .execute(
                "INSERT INTO entities
                    (snapshot_id, entity_key, identity_source, prim_path, display_name,
                     category, family, type_name, type_id, transform_hash, topology_hash,
                     shape_hash, metadata_hash, full_hash, tx_mm, ty_mm, tz_mm)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                turso::params![
                    "snapshot-a".to_owned(),
                    "/World/Wall".to_owned(),
                    "prim_path".to_owned(),
                    "/World/Wall".to_owned(),
                    "Wall".to_owned(),
                    "Architecture".to_owned(),
                    "Wall".to_owned(),
                    "IfcWall".to_owned(),
                    "wall-type".to_owned(),
                    semantic_snapshot.entities.values().next().unwrap().transform.hash.to_hex(),
                    turso::Value::Null,
                    turso::Value::Null,
                    semantic_snapshot.entities.values().next().unwrap().metadata_hash.to_hex(),
                    semantic_snapshot.entities.values().next().unwrap().full_hash.to_hex(),
                    1_i64,
                    0_i64,
                    0_i64,
                ],
            )
            .await
            .expect("legacy durable entity inserts");

        crate::semantic::store::migration::apply(&mut connection)
            .await
            .expect("legacy durable BIM backfill succeeds");
        let mut rows = connection
            .query(
                "SELECT bim_enabled FROM entities WHERE snapshot_id = ?1 AND entity_key = ?2",
                turso::params!["snapshot-a".to_owned(), "/World/Wall".to_owned()],
            )
            .await
            .expect("backfilled BIM query succeeds");
        let row = rows
            .next()
            .await
            .expect("backfilled BIM row reads")
            .expect("backfilled BIM row exists");
        assert_eq!(row.get::<i64>(0).expect("backfilled BIM flag decodes"), 1);

        crate::semantic::store::migration::apply(&mut connection)
            .await
            .expect("idempotent durable BIM backfill succeeds");
        let mut rows = connection
            .query(
                "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
                (),
            )
            .await
            .expect("idempotent migration version query succeeds");
        let row = rows
            .next()
            .await
            .expect("idempotent migration version reads")
            .expect("idempotent migration version exists");
        assert_eq!(row.get::<i64>(0).expect("schema version decodes"), SCHEMA_VERSION);
    });
}
