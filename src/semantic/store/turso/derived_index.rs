//! Turso persistence, provenance lookup, and relational integrity verification
//! for derived semantic indices.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail, ensure};
use usd_model::{
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    EngineeringEntityKey, HashDigest, OccurrenceEngineeringBinding, RuntimeOccurrenceRef,
    SemanticIndexProvenance, TechnicalSpecKey,
};

const DERIVED_INSERT_CHUNK_SIZE: usize = 4_096;
const WAL_PASSIVE_CHECKPOINT_INTERVAL_CHUNKS: usize = 4;
const CANCEL_CHECK_ROW_STRIDE: usize = 512;

const DERIVED_RELATIONAL_TABLES: [&str; 6] = [
    "derived_dependencies",
    "derived_runtime_occurrence_map",
    "derived_occurrences",
    "derived_engineering_specs",
    "derived_type_instances",
    "derived_engineering_entities",
];

const DERIVED_INDEX_TABLES: [&str; 7] = [
    "derived_dependencies",
    "derived_runtime_occurrence_map",
    "derived_occurrences",
    "derived_engineering_specs",
    "derived_type_instances",
    "derived_engineering_entities",
    "derived_indices",
];

/// Outcome of a cancellable derived semantic index persistence call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PutDerivedOutcome {
    Persisted,
    Cancelled,
}

use super::TursoSemanticStore;
use super::entity::optional_text;
use super::payload_codec::{decode_derived_index_payload, encode_derived_index_payload};
use super::snapshot::unix_time_ms;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpectedRelationalCounts {
    engineering_entities: usize,
    type_instances: usize,
    engineering_specs: usize,
    occurrences: usize,
    runtime_occurrence_map: usize,
    dependencies: usize,
}

struct EngineeringRow<'a> {
    key: &'a EngineeringEntityKey,
    display_name: Option<&'a str>,
    type_key: Option<&'a EngineeringEntityKey>,
    signature: HashDigest,
}

fn is_cancelled(cancelled: Option<&AtomicBool>) -> bool {
    cancelled.is_some_and(|flag| flag.load(Ordering::Acquire))
}

async fn checkpoint_wal(connection: &turso::Connection, mode: &str) {
    if let Ok(mut rows) = connection
        .query(&format!("PRAGMA wal_checkpoint({mode})"), ())
        .await
    {
        while rows.next().await.ok().flatten().is_some() {}
    }
}

impl TursoSemanticStore {
    /// Persists `index` using bounded chunked relational transactions and a
    /// final atomic `derived_indices` visibility header commit.
    ///
    /// Existing committed rows are verified before serializing `index_json`.
    /// Partial relational rows left by an earlier cancelled or crashed write
    /// for an uncommitted `index_id` are cleaned before inserting. Returns
    /// [`PutDerivedOutcome::Cancelled`] cleanly if `cancelled` becomes `true`
    /// at any chunk or stride boundary without publishing a partial header row.
    pub(super) async fn put_derived_index_impl(
        &mut self,
        index: &DerivedSemanticIndex,
        cancelled: Option<&AtomicBool>,
    ) -> Result<PutDerivedOutcome> {
        ensure!(
            index.provenance.schema_version == DERIVED_INDEX_SCHEMA_VERSION,
            "unsupported derived semantic index schema version {}",
            index.provenance.schema_version
        );
        ensure!(
            index.provenance.extraction_recipe_version == DERIVED_EXTRACTION_RECIPE_VERSION,
            "unsupported derived semantic index extraction recipe version {}",
            index.provenance.extraction_recipe_version
        );

        if is_cancelled(cancelled) {
            return Ok(PutDerivedOutcome::Cancelled);
        }

        let index_id = index.index_id.to_hex();

        if let Some(existing_payload) =
            existing_derived_index_json(&self.connection, &index_id).await?
        {
            verify_existing_derived_payload(&self.connection, &index_id, index, existing_payload)
                .await?;
            return Ok(PutDerivedOutcome::Persisted);
        }

        if is_cancelled(cancelled) {
            return Ok(PutDerivedOutcome::Cancelled);
        }

        // Remove orphaned partial relational rows from a prior cancelled or
        // interrupted write only after re-confirming inside the transaction
        // that `index_id` has not been committed in `derived_indices`.
        let committed_concurrently = {
            let cleanup_tx = self
                .connection
                .transaction()
                .await
                .context("starting orphaned derived relational cleanup transaction")?;
            let exists = derived_index_header_exists(&cleanup_tx, &index_id).await?;
            if !exists {
                for table in DERIVED_RELATIONAL_TABLES {
                    cleanup_tx
                        .execute(
                            &format!("DELETE FROM {table} WHERE index_id = ?1"),
                            turso::params![index_id.clone()],
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "cleaning uncommitted rows from {table} for derived index {index_id}"
                            )
                        })?;
                }
            }
            cleanup_tx
                .commit()
                .await
                .context("committing orphaned derived relational cleanup transaction")?;
            exists
        };

        if committed_concurrently
            && let Some(existing_payload) =
                existing_derived_index_json(&self.connection, &index_id).await?
        {
            verify_existing_derived_payload(&self.connection, &index_id, index, existing_payload)
                .await?;
            return Ok(PutDerivedOutcome::Persisted);
        }

        let mut chunks_committed = 0usize;
        if insert_engineering_entities_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        if insert_type_instances_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        if insert_engineering_specs_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        if insert_occurrences_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        if insert_runtime_occurrence_map_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        if insert_dependencies_chunked(
            &mut self.connection,
            &index_id,
            index,
            cancelled,
            &mut chunks_committed,
        )
        .await?
            == PutDerivedOutcome::Cancelled
        {
            return Ok(PutDerivedOutcome::Cancelled);
        }

        if is_cancelled(cancelled) {
            return Ok(PutDerivedOutcome::Cancelled);
        }

        let expected_counts = expected_relational_counts(index);
        verify_relational_counts(&self.connection, &index_id, expected_counts).await?;

        // Serialize and LZ4-compress the payload only after all 6 relational
        // tables succeed and verify, dropping the raw JSON buffer before
        // opening the final visibility transaction.
        let encoded_payload = {
            let payload = serde_json::to_string(index)
                .context("serializing derived semantic index payload")?;
            encode_derived_index_payload(&payload)
        };

        if is_cancelled(cancelled) {
            return Ok(PutDerivedOutcome::Cancelled);
        }

        let provenance = &index.provenance;
        let final_tx = self
            .connection
            .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
            .await
            .context("starting final derived_indices visibility transaction")?;
        let header_exists = match derived_index_header_exists(&final_tx, &index_id).await {
            Ok(exists) => exists,
            Err(err) => {
                let _ = final_tx.rollback().await;
                return Err(err);
            }
        };
        if header_exists {
            let _ = final_tx.rollback().await;
            drop(encoded_payload);
            if let Some(existing_payload) =
                existing_derived_index_json(&self.connection, &index_id).await?
            {
                verify_existing_derived_payload(
                    &self.connection,
                    &index_id,
                    index,
                    existing_payload,
                )
                .await?;
                return Ok(PutDerivedOutcome::Persisted);
            }
            bail!(
                "derived_indices header {index_id} disappeared during concurrent commit verification"
            );
        }
        if let Err(err) =
            verify_relational_counts_in_tx(&final_tx, &index_id, expected_counts).await
        {
            let _ = final_tx.rollback().await;
            return Err(err);
        }
        if let Err(err) = final_tx
            .execute(
                "INSERT INTO derived_indices
                    (index_id, source_proof_hash, revision_id, is_dirty_working,
                     profile_id, profile_version, profile_hash, config_hash,
                     extraction_recipe_version, schema_version, created_at_unix_ms, index_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                turso::params![
                    index_id.clone(),
                    provenance.source_proof_hash.to_hex(),
                    provenance.revision_id.clone(),
                    turso::Value::Integer(i64::from(provenance.is_dirty_working)),
                    optional_text(provenance.profile_id.as_deref()),
                    optional_text(provenance.profile_version.as_deref()),
                    optional_text(provenance.profile_hash.map(|hash| hash.to_hex()).as_deref()),
                    provenance.config_hash.to_hex(),
                    turso::Value::Integer(i64::from(provenance.extraction_recipe_version)),
                    turso::Value::Integer(i64::from(provenance.schema_version)),
                    unix_time_ms(),
                    encoded_payload,
                ],
            )
            .await
            .with_context(|| format!("inserting derived_indices row {index_id}"))
        {
            let _ = final_tx.rollback().await;
            return Err(err);
        }
        final_tx
            .commit()
            .await
            .with_context(|| format!("committing derived semantic index {index_id}"))?;

        // Best-effort WAL truncation after bulk derived-index persistence so
        // steady-state `-wal` size returns to zero bytes on disk.
        checkpoint_wal(&self.connection, "TRUNCATE").await;
        Ok(PutDerivedOutcome::Persisted)
    }

    pub(super) async fn get_derived_index_impl(
        &self,
        expected: &SemanticIndexProvenance,
    ) -> Result<Option<DerivedSemanticIndex>> {
        let (where_clause, params) = build_provenance_where(expected);
        let sql = format!(
            "SELECT index_id, index_json
               FROM derived_indices
              WHERE {where_clause}
              ORDER BY created_at_unix_ms DESC, index_id DESC
              LIMIT 1"
        );

        let mut rows = self
            .connection
            .query(&sql, turso::params_from_iter(params))
            .await
            .context("querying derived semantic index by provenance")?;
        let Some(row) = rows
            .next()
            .await
            .context("reading derived semantic index row")?
        else {
            return Ok(None);
        };

        let index_id: String = row
            .get(0)
            .context("decoding derived semantic index_id column")?;
        let raw_payload = row
            .get_value(1)
            .context("decoding derived semantic index_json column")?;
        let index_json = decode_derived_index_payload(raw_payload)
            .with_context(|| format!("decoding derived semantic index {index_id} payload"))?;

        let index: DerivedSemanticIndex = serde_json::from_str(&index_json)
            .with_context(|| format!("deserializing derived semantic index {index_id}"))?;
        ensure!(
            index.index_id.to_hex() == index_id,
            "derived semantic index payload id '{}' does not match row id '{index_id}'",
            index.index_id.to_hex()
        );
        ensure!(
            index.matches_provenance(expected),
            "derived semantic index {index_id} provenance does not match query provenance"
        );

        let expected_counts = expected_relational_counts(&index);
        verify_relational_counts(&self.connection, &index_id, expected_counts).await?;
        Ok(Some(index))
    }

    /// Surgically removes corrupt or incomplete derived-index rows matching
    /// `expected` across all derived tables in a single transaction, leaving
    /// `snapshots`, `entities`, `properties`, and `snapshot_aliases` untouched.
    pub(in crate::semantic::store) async fn purge_derived_indices_for_provenance(
        &mut self,
        expected: &SemanticIndexProvenance,
    ) -> Result<usize> {
        let (where_clause, params) = build_provenance_where(expected);
        let select_sql = format!("SELECT index_id FROM derived_indices WHERE {where_clause}");

        let transaction = self
            .connection
            .transaction()
            .await
            .context("starting derived semantic index purge transaction")?;

        let mut index_ids = Vec::new();
        {
            let mut rows = transaction
                .query(&select_sql, turso::params_from_iter(params))
                .await
                .context("listing derived_indices rows matching provenance for purge")?;
            while let Some(row) = rows
                .next()
                .await
                .context("reading derived_indices row id for purge")?
            {
                index_ids.push(
                    row.get::<String>(0)
                        .context("decoding derived_indices row id for purge")?,
                );
            }
        }

        for index_id in &index_ids {
            for table in DERIVED_INDEX_TABLES {
                transaction
                    .execute(
                        &format!("DELETE FROM {table} WHERE index_id = ?1"),
                        turso::params![index_id.clone()],
                    )
                    .await
                    .with_context(|| {
                        format!("purging corrupt rows from {table} for derived index {index_id}")
                    })?;
            }
        }

        transaction
            .commit()
            .await
            .context("committing derived semantic index purge transaction")?;
        Ok(index_ids.len())
    }

    /// Surgically deletes derived semantic indices and derived comparisons that
    /// belong to `profile_id` with a stale (missing or non-matching) profile
    /// hash in one atomic transaction.
    ///
    /// Leaves `snapshots`, `entities`, `properties`, `snapshot_aliases`, rows
    /// for other profiles, and rows already matching `active_profile_hash`
    /// completely untouched.
    pub(in crate::semantic::store) async fn purge_stale_profile_derived_entries(
        &mut self,
        profile_id: &str,
        active_profile_hash: HashDigest,
    ) -> Result<(usize, usize)> {
        let active_hash_hex = active_profile_hash.to_hex();
        let transaction = self
            .connection
            .transaction()
            .await
            .context("starting stale profile derived cache purge transaction")?;

        let mut stale_index_ids = Vec::new();
        {
            let mut rows = transaction
                .query(
                    "SELECT index_id
                       FROM derived_indices
                      WHERE profile_id = ?1
                        AND (profile_hash IS NULL OR profile_hash != ?2)",
                    turso::params![profile_id.to_owned(), active_hash_hex.clone()],
                )
                .await
                .with_context(|| {
                    format!("listing stale derived_indices rows for profile '{profile_id}'")
                })?;
            while let Some(row) = rows
                .next()
                .await
                .context("reading stale derived_indices row id")?
            {
                stale_index_ids.push(
                    row.get::<String>(0)
                        .context("decoding stale derived_indices row id")?,
                );
            }
        }

        for index_id in &stale_index_ids {
            for table in DERIVED_INDEX_TABLES {
                transaction
                    .execute(
                        &format!("DELETE FROM {table} WHERE index_id = ?1"),
                        turso::params![index_id.clone()],
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "purging stale profile rows from {table} for derived index {index_id}"
                        )
                    })?;
            }
        }

        let stale_index_set: BTreeSet<&str> = stale_index_ids.iter().map(String::as_str).collect();
        let mut stale_comparison_ids = Vec::new();
        {
            let mut rows = transaction
                .query(
                    "SELECT comparison_id, baseline_index_id, target_index_id, result_json
                       FROM derived_comparisons",
                    (),
                )
                .await
                .context("listing derived_comparisons rows for stale profile purge")?;
            while let Some(row) = rows
                .next()
                .await
                .context("reading derived_comparisons row for stale profile purge")?
            {
                let comparison_id: String = row
                    .get(0)
                    .context("decoding derived_comparisons comparison_id")?;
                let baseline_index_id: String = row
                    .get(1)
                    .context("decoding derived_comparisons baseline_index_id")?;
                let target_index_id: String = row
                    .get(2)
                    .context("decoding derived_comparisons target_index_id")?;
                let result_json: String = row
                    .get(3)
                    .context("decoding derived_comparisons result_json")?;

                let references_stale_index = stale_index_set.contains(baseline_index_id.as_str())
                    || stale_index_set.contains(target_index_id.as_str());
                let carries_stale_profile = comparison_json_matches_stale_profile(
                    &result_json,
                    profile_id,
                    &active_hash_hex,
                );
                if references_stale_index || carries_stale_profile {
                    stale_comparison_ids.push(comparison_id);
                }
            }
        }

        for comparison_id in &stale_comparison_ids {
            transaction
                .execute(
                    "DELETE FROM derived_comparisons WHERE comparison_id = ?1",
                    turso::params![comparison_id.clone()],
                )
                .await
                .with_context(|| {
                    format!("purging stale profile derived comparison {comparison_id}")
                })?;
        }

        transaction
            .commit()
            .await
            .context("committing stale profile derived cache purge transaction")?;
        Ok((stale_index_ids.len(), stale_comparison_ids.len()))
    }
}

#[derive(serde::Deserialize)]
struct ComparisonProfileEnvelope {
    identity: ComparisonIdentityProfileEnvelope,
}

#[derive(serde::Deserialize)]
struct ComparisonIdentityProfileEnvelope {
    recipe: ComparisonRecipeProfileEnvelope,
}

#[derive(serde::Deserialize)]
struct ComparisonRecipeProfileEnvelope {
    profile_id: Option<String>,
    profile_hash: Option<HashDigest>,
}

fn comparison_json_matches_stale_profile(
    result_json: &str,
    profile_id: &str,
    active_hash_hex: &str,
) -> bool {
    let Ok(envelope) = serde_json::from_str::<ComparisonProfileEnvelope>(result_json) else {
        return false;
    };
    if envelope.identity.recipe.profile_id.as_deref() != Some(profile_id) {
        return false;
    }
    envelope
        .identity
        .recipe
        .profile_hash
        .map(HashDigest::to_hex)
        .as_deref()
        != Some(active_hash_hex)
}

fn build_provenance_where(expected: &SemanticIndexProvenance) -> (String, Vec<turso::Value>) {
    let mut sql = String::from(
        "source_proof_hash = ?
         AND revision_id = ?
         AND is_dirty_working = ?
         AND config_hash = ?
         AND extraction_recipe_version = ?
         AND schema_version = ?",
    );
    let mut params = vec![
        turso::Value::Text(expected.source_proof_hash.to_hex()),
        turso::Value::Text(expected.revision_id.clone()),
        turso::Value::Integer(i64::from(expected.is_dirty_working)),
        turso::Value::Text(expected.config_hash.to_hex()),
        turso::Value::Integer(i64::from(expected.extraction_recipe_version)),
        turso::Value::Integer(i64::from(expected.schema_version)),
    ];

    append_nullable_text_filter(
        &mut sql,
        &mut params,
        "profile_id",
        expected.profile_id.as_deref(),
    );
    append_nullable_text_filter(
        &mut sql,
        &mut params,
        "profile_version",
        expected.profile_version.as_deref(),
    );
    let profile_hash_hex = expected.profile_hash.map(|hash| hash.to_hex());
    append_nullable_text_filter(
        &mut sql,
        &mut params,
        "profile_hash",
        profile_hash_hex.as_deref(),
    );
    (sql, params)
}

fn append_nullable_text_filter(
    sql: &mut String,
    params: &mut Vec<turso::Value>,
    column: &str,
    value: Option<&str>,
) {
    match value {
        Some(text) => {
            sql.push_str(" AND ");
            sql.push_str(column);
            sql.push_str(" = ?");
            params.push(turso::Value::Text(text.to_owned()));
        }
        None => {
            sql.push_str(" AND ");
            sql.push_str(column);
            sql.push_str(" IS NULL");
        }
    }
}

async fn existing_derived_index_json(
    connection: &turso::Connection,
    index_id: &str,
) -> Result<Option<String>> {
    let mut rows = connection
        .query(
            "SELECT index_json FROM derived_indices WHERE index_id = ?1",
            turso::params![index_id.to_owned()],
        )
        .await
        .with_context(|| format!("checking existing derived semantic index {index_id}"))?;
    rows.next()
        .await
        .with_context(|| format!("reading existing derived semantic index {index_id}"))?
        .map(|row| {
            let value = row
                .get_value(0)
                .with_context(|| format!("decoding existing derived semantic index {index_id}"))?;
            decode_derived_index_payload(value)
                .with_context(|| format!("decoding existing derived semantic index {index_id}"))
        })
        .transpose()
}

async fn derived_index_header_exists(
    transaction: &turso::transaction::Transaction<'_>,
    index_id: &str,
) -> Result<bool> {
    let mut rows = transaction
        .query(
            "SELECT 1 FROM derived_indices WHERE index_id = ?1 LIMIT 1",
            turso::params![index_id.to_owned()],
        )
        .await
        .with_context(|| format!("checking derived_indices header existence for {index_id}"))?;
    Ok(rows
        .next()
        .await
        .with_context(|| format!("reading derived_indices header existence for {index_id}"))?
        .is_some())
}

async fn verify_existing_derived_payload(
    connection: &turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    existing_payload: String,
) -> Result<()> {
    let payload =
        serde_json::to_string(index).context("serializing derived semantic index payload")?;
    if existing_payload != payload {
        bail!("derived semantic index {index_id} already exists with conflicting payload");
    }
    drop(payload);
    drop(existing_payload);
    verify_relational_counts(connection, index_id, expected_relational_counts(index)).await
}

fn expected_relational_counts(index: &DerivedSemanticIndex) -> ExpectedRelationalCounts {
    let engineering_entities = index.engineering_entities.len()
        + index
            .engineering_types
            .keys()
            .filter(|key| !index.engineering_entities.contains_key(*key))
            .count();

    let mut type_instances = 0usize;
    for record in index.engineering_types.values() {
        let mut seen = HashSet::with_capacity(record.instance_keys.len());
        for instance_key in &record.instance_keys {
            if seen.insert(instance_key) {
                type_instances += 1;
            }
        }
    }

    let mut engineering_specs = 0usize;
    for record in index.engineering_entities.values() {
        let mut seen = HashSet::with_capacity(record.owned_technical_specs.len());
        for spec_key in &record.owned_technical_specs {
            if seen.insert(spec_key) {
                engineering_specs += 1;
            }
        }
    }
    for (key, record) in &index.engineering_types {
        let mut seen: HashSet<&TechnicalSpecKey> = index
            .engineering_entities
            .get(key)
            .map(|entity| entity.owned_technical_specs.iter().collect())
            .unwrap_or_default();
        for spec_key in &record.owned_technical_specs {
            if seen.insert(spec_key) {
                engineering_specs += 1;
            }
        }
    }

    let mut runtime_occurrence_map = 0usize;
    for record in index.physical_occurrences.values() {
        let mut seen = HashSet::with_capacity(record.runtime_occurrences.len());
        for runtime_ref in &record.runtime_occurrences {
            if seen.insert(runtime_ref) {
                runtime_occurrence_map += 1;
            }
        }
    }

    ExpectedRelationalCounts {
        engineering_entities,
        type_instances,
        engineering_specs,
        occurrences: index.physical_occurrences.len(),
        runtime_occurrence_map,
        dependencies: index.dependencies.len(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_chunked_inserts<I, F>(
    connection: &mut turso::Connection,
    table_name: &str,
    index_id: &str,
    sql: &str,
    rows: I,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
    mut bind_row: F,
) -> Result<PutDerivedOutcome>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Result<Vec<turso::Value>>,
{
    let mut iter = rows.into_iter().peekable();
    while iter.peek().is_some() {
        if is_cancelled(cancelled) {
            return Ok(PutDerivedOutcome::Cancelled);
        }
        let transaction = connection.transaction().await.with_context(|| {
            format!("starting chunked {table_name} insert transaction for index {index_id}")
        })?;
        let mut stmt = transaction
            .prepare(sql)
            .await
            .with_context(|| format!("preparing {table_name} insert for index {index_id}"))?;

        let mut in_chunk = 0usize;
        while in_chunk < DERIVED_INSERT_CHUNK_SIZE {
            if in_chunk > 0
                && in_chunk.is_multiple_of(CANCEL_CHECK_ROW_STRIDE)
                && is_cancelled(cancelled)
            {
                drop(stmt);
                let _ = transaction.rollback().await;
                return Ok(PutDerivedOutcome::Cancelled);
            }
            let Some(item) = iter.next() else {
                break;
            };
            let params = bind_row(item)?;
            stmt.execute(turso::params_from_iter(params))
                .await
                .with_context(|| format!("inserting {table_name} row for index {index_id}"))?;
            in_chunk += 1;
        }
        drop(stmt);

        if is_cancelled(cancelled) {
            let _ = transaction.rollback().await;
            return Ok(PutDerivedOutcome::Cancelled);
        }

        transaction.commit().await.with_context(|| {
            format!("committing chunked {table_name} insert transaction for index {index_id}")
        })?;
        *chunks_committed += 1;
        if (*chunks_committed).is_multiple_of(WAL_PASSIVE_CHECKPOINT_INTERVAL_CHUNKS) {
            checkpoint_wal(connection, "PASSIVE").await;
        }
    }
    Ok(PutDerivedOutcome::Persisted)
}

async fn insert_engineering_entities_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    let entity_rows = index
        .engineering_entities
        .iter()
        .map(|(key, record)| EngineeringRow {
            key,
            display_name: record.display_name.as_deref(),
            type_key: record.type_key.as_ref(),
            signature: record.signature,
        });
    let type_only_rows = index
        .engineering_types
        .iter()
        .filter(|(key, _)| !index.engineering_entities.contains_key(*key))
        .map(|(key, record)| EngineeringRow {
            key,
            display_name: record.type_name.as_deref(),
            type_key: None,
            signature: record.signature,
        });

    stream_chunked_inserts(
        connection,
        "derived_engineering_entities",
        index_id,
        "INSERT INTO derived_engineering_entities
            (index_id, engineering_key, source_scope, source_system, role,
             native_id, display_name, type_key, signature)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        entity_rows.chain(type_only_rows),
        cancelled,
        chunks_committed,
        |row| {
            let encoded_type = row.type_key.map(|type_key| type_key.to_entity_key().0);
            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Text(row.key.to_entity_key().0),
                turso::Value::Text(row.key.source_scope().as_str().to_owned()),
                turso::Value::Text(row.key.source_system().to_owned()),
                turso::Value::Text(row.key.role().as_str().to_owned()),
                turso::Value::Text(row.key.native_id().to_owned()),
                optional_text(row.display_name),
                optional_text(encoded_type.as_deref()),
                turso::Value::Text(row.signature.to_hex()),
            ])
        },
    )
    .await
}

async fn insert_type_instances_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    let rows = index
        .engineering_types
        .iter()
        .flat_map(|(type_key, record)| {
            let mut seen = HashSet::with_capacity(record.instance_keys.len());
            let unique: Vec<&EngineeringEntityKey> = record
                .instance_keys
                .iter()
                .filter(|instance_key| seen.insert(*instance_key))
                .collect();
            let encoded_type = type_key.to_entity_key().0;
            unique
                .into_iter()
                .map(move |instance_key| (encoded_type.clone(), instance_key))
        });

    stream_chunked_inserts(
        connection,
        "derived_type_instances",
        index_id,
        "INSERT INTO derived_type_instances (index_id, type_key, instance_key)
         VALUES (?1, ?2, ?3)",
        rows,
        cancelled,
        chunks_committed,
        |(encoded_type, instance_key)| {
            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Text(encoded_type),
                turso::Value::Text(instance_key.to_entity_key().0),
            ])
        },
    )
    .await
}

async fn insert_engineering_specs_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    let entity_specs = index.engineering_entities.iter().flat_map(|(key, record)| {
        let mut seen = HashSet::with_capacity(record.owned_technical_specs.len());
        let unique: Vec<&TechnicalSpecKey> = record
            .owned_technical_specs
            .iter()
            .filter(|spec_key| seen.insert(*spec_key))
            .collect();
        let encoded_key = key.to_entity_key().0;
        unique
            .into_iter()
            .map(move |spec_key| (encoded_key.clone(), spec_key))
    });
    let type_specs = index.engineering_types.iter().flat_map(|(key, record)| {
        let mut seen: HashSet<&TechnicalSpecKey> = index
            .engineering_entities
            .get(key)
            .map(|entity| entity.owned_technical_specs.iter().collect())
            .unwrap_or_default();
        let unique: Vec<&TechnicalSpecKey> = record
            .owned_technical_specs
            .iter()
            .filter(|spec_key| seen.insert(*spec_key))
            .collect();
        let encoded_key = key.to_entity_key().0;
        unique
            .into_iter()
            .map(move |spec_key| (encoded_key.clone(), spec_key))
    });

    stream_chunked_inserts(
        connection,
        "derived_engineering_specs",
        index_id,
        "INSERT INTO derived_engineering_specs
            (index_id, engineering_key, technical_spec_key, layer_id, spec_path, spec_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        entity_specs.chain(type_specs),
        cancelled,
        chunks_committed,
        |(engineering_key, spec_key)| {
            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Text(engineering_key),
                turso::Value::Text(spec_key.to_canonical_key()),
                turso::Value::Text(spec_key.logical_layer_id().to_owned()),
                turso::Value::Text(spec_key.spec_path().to_owned()),
                turso::Value::Text(spec_key.spec_kind().as_str().to_owned()),
            ])
        },
    )
    .await
}

async fn insert_occurrences_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    stream_chunked_inserts(
        connection,
        "derived_occurrences",
        index_id,
        "INSERT INTO derived_occurrences
            (index_id, occurrence_key, prim_path, binding_kind,
             engineering_key, owning_engineering_key, type_key, signature)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        index.physical_occurrences.iter(),
        cancelled,
        chunks_committed,
        |(occ_key, record)| {
            let binding_engineering_key = match &record.binding {
                OccurrenceEngineeringBinding::VerifiedInstance { key }
                | OccurrenceEngineeringBinding::VerifiedType { key } => Some(key.to_entity_key().0),
                OccurrenceEngineeringBinding::UnresolvedCollision {
                    conflicting_key, ..
                } => Some(conflicting_key.to_entity_key().0),
                OccurrenceEngineeringBinding::GenericTechnical => None,
            };
            let owning_engineering_key = record
                .owning_engineering_key
                .as_ref()
                .map(|key| key.to_entity_key().0);
            let type_key = record.type_key.as_ref().map(|key| key.to_entity_key().0);

            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Text(occ_key.to_canonical_key()),
                turso::Value::Text(record.prim_path.clone()),
                turso::Value::Text(record.binding.kind_str().to_owned()),
                optional_text(binding_engineering_key.as_deref()),
                optional_text(owning_engineering_key.as_deref()),
                optional_text(type_key.as_deref()),
                turso::Value::Text(record.signature.to_hex()),
            ])
        },
    )
    .await
}

async fn insert_runtime_occurrence_map_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    let rows = index
        .physical_occurrences
        .iter()
        .flat_map(|(occ_key, record)| {
            let mut seen = HashSet::with_capacity(record.runtime_occurrences.len());
            let unique: Vec<&RuntimeOccurrenceRef> = record
                .runtime_occurrences
                .iter()
                .filter(|runtime_ref| seen.insert(*runtime_ref))
                .collect();
            let encoded_occ = occ_key.to_canonical_key();
            unique
                .into_iter()
                .map(move |runtime_ref| (encoded_occ.clone(), runtime_ref))
        });

    stream_chunked_inserts(
        connection,
        "derived_runtime_occurrence_map",
        index_id,
        "INSERT INTO derived_runtime_occurrence_map
            (index_id, occurrence_key, runtime_ref_key)
         VALUES (?1, ?2, ?3)",
        rows,
        cancelled,
        chunks_committed,
        |(encoded_occ, runtime_ref)| {
            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Text(encoded_occ),
                turso::Value::Text(runtime_ref.to_canonical_key()),
            ])
        },
    )
    .await
}

async fn insert_dependencies_chunked(
    connection: &mut turso::Connection,
    index_id: &str,
    index: &DerivedSemanticIndex,
    cancelled: Option<&AtomicBool>,
    chunks_committed: &mut usize,
) -> Result<PutDerivedOutcome> {
    stream_chunked_inserts(
        connection,
        "derived_dependencies",
        index_id,
        "INSERT INTO derived_dependencies
            (index_id, edge_ordinal, source_ref, target_ref, edge_kind, provenance_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        index.dependencies.iter().enumerate(),
        cancelled,
        chunks_committed,
        |(ordinal, edge)| {
            let ordinal = i64::try_from(ordinal)
                .context("derived dependency edge ordinal exceeds SQLite integer range")?;
            Ok(vec![
                turso::Value::Text(index_id.to_owned()),
                turso::Value::Integer(ordinal),
                turso::Value::Text(edge.source.to_canonical_key()),
                turso::Value::Text(edge.target.to_canonical_key()),
                turso::Value::Text(edge.kind.kind_str().to_owned()),
                turso::Value::Text(edge.provenance.kind_str().to_owned()),
            ])
        },
    )
    .await
}

fn relational_count_checks(expected: ExpectedRelationalCounts) -> [(&'static str, usize); 6] {
    [
        (
            "derived_engineering_entities",
            expected.engineering_entities,
        ),
        ("derived_type_instances", expected.type_instances),
        ("derived_engineering_specs", expected.engineering_specs),
        ("derived_occurrences", expected.occurrences),
        (
            "derived_runtime_occurrence_map",
            expected.runtime_occurrence_map,
        ),
        ("derived_dependencies", expected.dependencies),
    ]
}

async fn verify_relational_counts(
    connection: &turso::Connection,
    index_id: &str,
    expected: ExpectedRelationalCounts,
) -> Result<()> {
    for (table, expected_count) in relational_count_checks(expected) {
        let mut rows = connection
            .query(
                &format!("SELECT COUNT(*) FROM {table} WHERE index_id = ?1"),
                turso::params![index_id.to_owned()],
            )
            .await
            .with_context(|| format!("counting rows in {table} for derived index {index_id}"))?;
        let row = rows
            .next()
            .await
            .with_context(|| format!("reading row count in {table} for derived index {index_id}"))?
            .with_context(|| format!("count query in {table} returned no row"))?;
        let actual = usize::try_from(
            row.get::<i64>(0)
                .with_context(|| format!("decoding row count in {table}"))?,
        )
        .with_context(|| format!("negative row count in {table}"))?;
        ensure!(
            actual == expected_count,
            "derived semantic index {index_id} table '{table}' count mismatch: expected {expected_count}, found {actual}"
        );
    }
    Ok(())
}

async fn verify_relational_counts_in_tx(
    transaction: &turso::transaction::Transaction<'_>,
    index_id: &str,
    expected: ExpectedRelationalCounts,
) -> Result<()> {
    verify_relational_counts(transaction, index_id, expected).await
}
