//! Turso implementation of the durable semantic-store contract.

mod comparison;
mod connection;
mod derived_index;
mod entity;
mod payload_codec;
mod query;
mod snapshot;

pub(super) use comparison::PutComparisonOutcome;
pub(crate) use connection::{DerivedStoreOpenStatus, TursoSemanticStore};
pub(super) use connection::{is_database_corruption_error, is_transient_or_access_error};
pub(crate) use derived_index::PutDerivedOutcome;

use std::sync::atomic::AtomicBool;

use anyhow::Result;
use usd_model::{
    DerivedSemanticIndex, EntityKey, EntitySnapshot, SemanticIndexProvenance, SemanticSnapshot,
    SnapshotId,
};

use super::SemanticStore;
use crate::semantic::query::{SemanticQuery, SemanticQueryResult};

impl SemanticStore for TursoSemanticStore {
    async fn put_snapshot(&mut self, snapshot: &SemanticSnapshot) -> Result<()> {
        self.put_snapshot_impl(snapshot).await
    }

    async fn get_snapshot(&self, id: &SnapshotId) -> Result<Option<SemanticSnapshot>> {
        self.get_snapshot_impl(id).await
    }

    async fn get_entity(
        &self,
        snapshot: &SnapshotId,
        key: &EntityKey,
    ) -> Result<Option<EntitySnapshot>> {
        self.get_entity_impl(snapshot, key).await
    }

    async fn get_commit_snapshot(&self, git_oid: &str) -> Result<Option<SemanticSnapshot>> {
        self.get_commit_snapshot_impl(git_oid).await
    }

    async fn query(
        &self,
        snapshot: &SnapshotId,
        query: &SemanticQuery,
    ) -> Result<SemanticQueryResult> {
        self.query_impl(snapshot, query).await
    }

    async fn put_derived_index(
        &mut self,
        index: &DerivedSemanticIndex,
        cancelled: Option<&AtomicBool>,
    ) -> Result<PutDerivedOutcome> {
        self.put_derived_index_impl(index, cancelled).await
    }

    async fn get_derived_index(
        &self,
        expected: &SemanticIndexProvenance,
    ) -> Result<Option<DerivedSemanticIndex>> {
        self.get_derived_index_impl(expected).await
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/semantic_store/turso/tests/mod.rs"]
mod tests;
