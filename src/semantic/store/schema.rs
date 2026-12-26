//! Durable semantic-store schema.

pub(crate) const SCHEMA_VERSION: i64 = 6;

pub(super) const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY NOT NULL
);

INSERT OR IGNORE INTO schema_migrations(version) VALUES (2);

CREATE TABLE IF NOT EXISTS snapshots (
    snapshot_id        TEXT PRIMARY KEY NOT NULL,
    source_kind        TEXT NOT NULL,
    git_oid            TEXT,
    live_revision      INTEGER,
    config_hash        TEXT NOT NULL,
    created_at_unix_ms INTEGER NOT NULL,
    snapshot_json     TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_snapshots_git_oid
ON snapshots(git_oid);

CREATE TABLE IF NOT EXISTS snapshot_aliases (
    git_oid     TEXT PRIMARY KEY NOT NULL,
    snapshot_id TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_snapshot_aliases_snapshot_id
ON snapshot_aliases(snapshot_id);

CREATE TABLE IF NOT EXISTS entities (
    snapshot_id      TEXT NOT NULL,
    entity_key       TEXT NOT NULL,
    identity_source  TEXT NOT NULL,
    prim_path        TEXT NOT NULL,
    display_name     TEXT,
    category         TEXT,
    family           TEXT,
    type_name        TEXT,
    type_id          TEXT,
    bim_enabled      INTEGER NOT NULL DEFAULT 0,
    transform_hash   TEXT NOT NULL,
    topology_hash    TEXT,
    shape_hash       TEXT,
    metadata_hash    TEXT NOT NULL,
    full_hash        TEXT NOT NULL,
    tx_mm            INTEGER,
    ty_mm            INTEGER,
    tz_mm            INTEGER,
    PRIMARY KEY (snapshot_id, entity_key)
);

CREATE INDEX IF NOT EXISTS idx_entities_path
ON entities(snapshot_id, prim_path);

CREATE INDEX IF NOT EXISTS idx_entities_category
ON entities(snapshot_id, category);

CREATE INDEX IF NOT EXISTS idx_entities_family
ON entities(snapshot_id, family);

CREATE INDEX IF NOT EXISTS idx_entities_type
ON entities(snapshot_id, type_name);

CREATE TABLE IF NOT EXISTS properties (
    snapshot_id   TEXT NOT NULL,
    entity_key    TEXT NOT NULL,
    name          TEXT NOT NULL,
    value_kind    TEXT NOT NULL,
    value_text    TEXT,
    value_integer INTEGER,
    value_real    REAL,
    value_hash    TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, entity_key, name)
);

CREATE INDEX IF NOT EXISTS idx_properties_name_text
ON properties(snapshot_id, name, value_text);

CREATE INDEX IF NOT EXISTS idx_properties_name_integer
ON properties(snapshot_id, name, value_integer);

CREATE INDEX IF NOT EXISTS idx_properties_name_real
ON properties(snapshot_id, name, value_real);

CREATE TABLE IF NOT EXISTS derived_indices (
    index_id                  TEXT PRIMARY KEY NOT NULL,
    source_proof_hash         TEXT NOT NULL,
    revision_id               TEXT NOT NULL,
    is_dirty_working          INTEGER NOT NULL,
    profile_id                TEXT,
    profile_version           TEXT,
    profile_hash              TEXT,
    config_hash               TEXT NOT NULL,
    extraction_recipe_version INTEGER NOT NULL,
    schema_version            INTEGER NOT NULL,
    created_at_unix_ms        INTEGER NOT NULL,
    index_json                TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_derived_indices_provenance
ON derived_indices(
    source_proof_hash,
    revision_id,
    is_dirty_working,
    config_hash,
    extraction_recipe_version,
    schema_version
);

CREATE TABLE IF NOT EXISTS derived_engineering_entities (
    index_id        TEXT NOT NULL,
    engineering_key TEXT NOT NULL,
    source_scope    TEXT NOT NULL,
    source_system   TEXT NOT NULL,
    role            TEXT NOT NULL,
    native_id       TEXT NOT NULL,
    display_name    TEXT,
    type_key        TEXT,
    signature       TEXT NOT NULL,
    PRIMARY KEY (index_id, engineering_key)
);

CREATE TABLE IF NOT EXISTS derived_type_instances (
    index_id     TEXT NOT NULL,
    type_key     TEXT NOT NULL,
    instance_key TEXT NOT NULL,
    PRIMARY KEY (index_id, type_key, instance_key)
);

CREATE INDEX IF NOT EXISTS idx_derived_type_instances_type
ON derived_type_instances(index_id, type_key);

CREATE TABLE IF NOT EXISTS derived_engineering_specs (
    index_id           TEXT NOT NULL,
    engineering_key    TEXT NOT NULL,
    technical_spec_key TEXT NOT NULL,
    layer_id           TEXT NOT NULL,
    spec_path          TEXT NOT NULL,
    spec_kind          TEXT NOT NULL,
    PRIMARY KEY (index_id, engineering_key, technical_spec_key)
);

CREATE TABLE IF NOT EXISTS derived_occurrences (
    index_id               TEXT NOT NULL,
    occurrence_key         TEXT NOT NULL,
    prim_path              TEXT NOT NULL,
    binding_kind           TEXT NOT NULL,
    engineering_key        TEXT,
    owning_engineering_key TEXT,
    type_key               TEXT,
    signature              TEXT NOT NULL,
    PRIMARY KEY (index_id, occurrence_key)
);

CREATE TABLE IF NOT EXISTS derived_runtime_occurrence_map (
    index_id        TEXT NOT NULL,
    occurrence_key  TEXT NOT NULL,
    runtime_ref_key TEXT NOT NULL,
    PRIMARY KEY (index_id, occurrence_key, runtime_ref_key)
);

CREATE INDEX IF NOT EXISTS idx_derived_runtime_occurrence_ref
ON derived_runtime_occurrence_map(index_id, runtime_ref_key);

CREATE TABLE IF NOT EXISTS derived_dependencies (
    index_id        TEXT NOT NULL,
    edge_ordinal    INTEGER NOT NULL,
    source_ref      TEXT NOT NULL,
    target_ref      TEXT NOT NULL,
    edge_kind       TEXT NOT NULL,
    provenance_kind TEXT NOT NULL,
    PRIMARY KEY (index_id, edge_ordinal)
);

CREATE INDEX IF NOT EXISTS idx_derived_dependencies_source
ON derived_dependencies(index_id, source_ref);

CREATE INDEX IF NOT EXISTS idx_derived_dependencies_target
ON derived_dependencies(index_id, target_ref);

CREATE TABLE IF NOT EXISTS derived_comparisons (
    comparison_id         TEXT PRIMARY KEY NOT NULL,
    baseline_index_id     TEXT NOT NULL,
    target_index_id       TEXT NOT NULL,
    baseline_revision_id  TEXT NOT NULL,
    target_revision_id    TEXT NOT NULL,
    recipe_key            TEXT NOT NULL,
    engine_recipe_version INTEGER NOT NULL,
    schema_version        INTEGER NOT NULL,
    created_at_unix_ms    INTEGER NOT NULL,
    result_json           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_derived_comparisons_lookup
ON derived_comparisons(
    baseline_index_id,
    target_index_id,
    recipe_key,
    engine_recipe_version,
    schema_version
);
"#;
