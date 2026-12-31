//! Turso persistence, identity lookup, and surgical purging for derived
//! semantic comparison results.

use std::io;

use anyhow::{Context, Result, bail, ensure};
use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, ComparisonIdentity,
    SemanticComparisonResult,
};

use super::TursoSemanticStore;
use super::snapshot::unix_time_ms;

const COMPARISON_ID_DOMAIN: &[u8] = b"nemeton.derived-comparison-id.v1\0";
/// Maximum serialized JSON payload persisted into `derived_comparisons.result_json`.
const MAX_PERSISTED_COMPARISON_JSON_BYTES: usize = 32 * 1024 * 1024;

/// Result of attempting to persist a derived semantic comparison into Turso.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::semantic::store) enum PutComparisonOutcome {
    Persisted,
    SkippedOversized { max_bytes: usize },
}

impl TursoSemanticStore {
    /// Persists a derived [`SemanticComparisonResult`] keyed by its canonical
    /// [`ComparisonIdentity`]. Re-inserting an identical payload is idempotent;
    /// a conflicting payload under the same comparison ID fails closed.
    /// Payloads exceeding [`MAX_PERSISTED_COMPARISON_JSON_BYTES`] are skipped
    /// cleanly without writing to Turso.
    pub(in crate::semantic::store) async fn put_comparison_result(
        &mut self,
        result: &SemanticComparisonResult,
    ) -> Result<PutComparisonOutcome> {
        ensure!(
            result.identity.recipe.schema_version == COMPARISON_RESULT_SCHEMA_VERSION,
            "unsupported derived comparison schema version {}",
            result.identity.recipe.schema_version
        );
        ensure!(
            result.identity.recipe.engine_recipe_version == COMPARISON_ENGINE_RECIPE_VERSION,
            "unsupported derived comparison engine recipe version {}",
            result.identity.recipe.engine_recipe_version
        );

        let Some(payload) = serialize_bounded_json(result, MAX_PERSISTED_COMPARISON_JSON_BYTES)
            .context("serializing derived semantic comparison result")?
        else {
            return Ok(PutComparisonOutcome::SkippedOversized {
                max_bytes: MAX_PERSISTED_COMPARISON_JSON_BYTES,
            });
        };
        let comparison_id = comparison_id_hex(&result.identity);

        let transaction = self
            .connection
            .transaction()
            .await
            .context("starting derived semantic comparison transaction")?;

        if let Some(existing_payload) =
            existing_comparison_json(&transaction, &comparison_id).await?
        {
            if existing_payload != payload {
                bail!("derived comparison {comparison_id} already exists with conflicting payload");
            }
            transaction
                .commit()
                .await
                .context("committing idempotent derived semantic comparison transaction")?;
            return Ok(PutComparisonOutcome::Persisted);
        }

        let identity = &result.identity;
        transaction
            .execute(
                "INSERT INTO derived_comparisons
                    (comparison_id, baseline_index_id, target_index_id,
                     baseline_revision_id, target_revision_id, recipe_key,
                     engine_recipe_version, schema_version, created_at_unix_ms,
                     result_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                turso::params![
                    comparison_id.clone(),
                    identity.baseline_index_id.to_hex(),
                    identity.target_index_id.to_hex(),
                    identity.baseline_revision_id.clone(),
                    identity.target_revision_id.clone(),
                    identity.recipe.to_canonical_key(),
                    turso::Value::Integer(i64::from(identity.recipe.engine_recipe_version)),
                    turso::Value::Integer(i64::from(identity.recipe.schema_version)),
                    unix_time_ms(),
                    payload,
                ],
            )
            .await
            .with_context(|| format!("inserting derived_comparisons row {comparison_id}"))?;

        transaction
            .commit()
            .await
            .with_context(|| format!("committing derived semantic comparison {comparison_id}"))?;
        Ok(PutComparisonOutcome::Persisted)
    }

    /// Looks up a cached [`SemanticComparisonResult`] by its canonical
    /// [`ComparisonIdentity`], verifying both indexed metadata columns and
    /// deserialized identity/version compatibility.
    pub(in crate::semantic::store) async fn get_comparison_result(
        &self,
        expected: &ComparisonIdentity,
    ) -> Result<Option<SemanticComparisonResult>> {
        let comparison_id = comparison_id_hex(expected);
        let mut rows = self
            .connection
            .query(
                "SELECT baseline_index_id, target_index_id, recipe_key,
                        engine_recipe_version, schema_version, result_json
                   FROM derived_comparisons
                  WHERE comparison_id = ?1",
                turso::params![comparison_id.clone()],
            )
            .await
            .with_context(|| format!("querying derived comparison {comparison_id}"))?;
        let Some(row) = rows
            .next()
            .await
            .with_context(|| format!("reading derived comparison row {comparison_id}"))?
        else {
            return Ok(None);
        };

        let baseline_index_id: String = row
            .get(0)
            .context("decoding derived comparison baseline_index_id column")?;
        let target_index_id: String = row
            .get(1)
            .context("decoding derived comparison target_index_id column")?;
        let recipe_key: String = row
            .get(2)
            .context("decoding derived comparison recipe_key column")?;
        let engine_recipe_version: i64 = row
            .get(3)
            .context("decoding derived comparison engine_recipe_version column")?;
        let schema_version: i64 = row
            .get(4)
            .context("decoding derived comparison schema_version column")?;
        let result_json: String = row
            .get(5)
            .context("decoding derived comparison result_json column")?;

        ensure!(
            baseline_index_id == expected.baseline_index_id.to_hex()
                && target_index_id == expected.target_index_id.to_hex()
                && recipe_key == expected.recipe.to_canonical_key()
                && engine_recipe_version == i64::from(COMPARISON_ENGINE_RECIPE_VERSION)
                && schema_version == i64::from(COMPARISON_RESULT_SCHEMA_VERSION),
            "derived comparison {comparison_id} indexed metadata does not match expected identity"
        );

        let result: SemanticComparisonResult = serde_json::from_str(&result_json)
            .with_context(|| format!("deserializing derived comparison {comparison_id}"))?;
        ensure!(
            result.matches_identity(expected),
            "derived comparison {comparison_id} payload identity does not match expected identity"
        );
        ensure!(
            result.identity.recipe.schema_version == COMPARISON_RESULT_SCHEMA_VERSION,
            "derived comparison {comparison_id} payload schema version {} is unsupported",
            result.identity.recipe.schema_version
        );
        ensure!(
            result.identity.recipe.engine_recipe_version == COMPARISON_ENGINE_RECIPE_VERSION,
            "derived comparison {comparison_id} payload engine recipe version {} is unsupported",
            result.identity.recipe.engine_recipe_version
        );
        Ok(Some(result))
    }

    /// Looks up a cached [`SemanticComparisonResult`] by its canonical
    /// comparison identity key string, failing closed on any version or
    /// canonical-key mismatch.
    pub(in crate::semantic::store) async fn get_comparison_result_by_key(
        &self,
        comparison_identity_key: &str,
    ) -> Result<Option<SemanticComparisonResult>> {
        let comparison_id = comparison_id_hex_from_key(comparison_identity_key);
        let mut rows = self
            .connection
            .query(
                "SELECT engine_recipe_version, schema_version, result_json
                   FROM derived_comparisons
                  WHERE comparison_id = ?1",
                turso::params![comparison_id.clone()],
            )
            .await
            .with_context(|| format!("querying derived comparison {comparison_id} by key"))?;
        let Some(row) = rows
            .next()
            .await
            .with_context(|| format!("reading derived comparison row {comparison_id}"))?
        else {
            return Ok(None);
        };

        let engine_recipe_version: i64 = row
            .get(0)
            .context("decoding derived comparison engine_recipe_version column")?;
        let schema_version: i64 = row
            .get(1)
            .context("decoding derived comparison schema_version column")?;
        let result_json: String = row
            .get(2)
            .context("decoding derived comparison result_json column")?;

        ensure!(
            engine_recipe_version == i64::from(COMPARISON_ENGINE_RECIPE_VERSION)
                && schema_version == i64::from(COMPARISON_RESULT_SCHEMA_VERSION),
            "derived comparison {comparison_id} indexed versions do not match supported versions"
        );

        let result: SemanticComparisonResult = serde_json::from_str(&result_json)
            .with_context(|| format!("deserializing derived comparison {comparison_id}"))?;
        ensure!(
            result.identity.recipe.schema_version == COMPARISON_RESULT_SCHEMA_VERSION,
            "derived comparison {comparison_id} payload schema version {} is unsupported",
            result.identity.recipe.schema_version
        );
        ensure!(
            result.identity.recipe.engine_recipe_version == COMPARISON_ENGINE_RECIPE_VERSION,
            "derived comparison {comparison_id} payload engine recipe version {} is unsupported",
            result.identity.recipe.engine_recipe_version
        );
        ensure!(
            result.identity.to_canonical_key() == comparison_identity_key,
            "derived comparison {comparison_id} payload canonical key does not match requested key"
        );
        Ok(Some(result))
    }

    /// Surgically deletes cached comparison rows matching `expected` in a single
    /// transaction, leaving `snapshots` and `derived_indices` untouched.
    pub(in crate::semantic::store) async fn purge_comparison_results_for_identity(
        &mut self,
        expected: &ComparisonIdentity,
    ) -> Result<usize> {
        let comparison_id = comparison_id_hex(expected);
        let transaction = self
            .connection
            .transaction()
            .await
            .context("starting derived comparison purge transaction")?;

        let deleted = transaction
            .execute(
                "DELETE FROM derived_comparisons WHERE comparison_id = ?1",
                turso::params![comparison_id.clone()],
            )
            .await
            .with_context(|| format!("purging corrupt derived comparison {comparison_id}"))?;

        transaction
            .commit()
            .await
            .context("committing derived comparison purge transaction")?;
        usize::try_from(deleted).context("deleted derived comparison count exceeds usize")
    }
}

fn comparison_id_hex(identity: &ComparisonIdentity) -> String {
    comparison_id_hex_from_key(&identity.to_canonical_key())
}

struct BoundedJsonBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
    exceeded: bool,
}

impl io::Write for BoundedJsonBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.max_bytes {
            self.exceeded = true;
            return Err(io::Error::other("comparison JSON payload exceeded limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialize_bounded_json(
    result: &SemanticComparisonResult,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut writer = BoundedJsonBuffer {
        bytes: Vec::new(),
        max_bytes,
        exceeded: false,
    };
    match serde_json::to_writer(&mut writer, result) {
        Ok(()) => {
            let payload = String::from_utf8(writer.bytes)
                .context("serialized comparison JSON is not valid UTF-8")?;
            Ok(Some(payload))
        }
        Err(_) if writer.exceeded => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn comparison_id_hex_from_key(canonical_key: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(COMPARISON_ID_DOMAIN);
    hasher.update(canonical_key.as_bytes());
    hasher.finalize().to_hex().to_string()
}

async fn existing_comparison_json(
    transaction: &turso::transaction::Transaction<'_>,
    comparison_id: &str,
) -> Result<Option<String>> {
    let mut rows = transaction
        .query(
            "SELECT result_json FROM derived_comparisons WHERE comparison_id = ?1",
            turso::params![comparison_id.to_owned()],
        )
        .await
        .with_context(|| format!("checking existing derived comparison {comparison_id}"))?;
    rows.next()
        .await
        .with_context(|| format!("reading existing derived comparison {comparison_id}"))?
        .map(|row| {
            row.get(0)
                .with_context(|| format!("decoding existing derived comparison {comparison_id}"))
        })
        .transpose()
}
