//! Engineering profile migration reconciliation records and summary contracts.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hash::HashDigest;
use crate::identity::EngineeringEntityKey;

/// Reconciliation status for one prim evaluated under an upgraded engineering profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileMigrationMappingStatus {
    Preserved,
    Reconciled,
    BoundaryAdded,
    BoundaryRemoved,
    Unresolved,
}

impl ProfileMigrationMappingStatus {
    /// Returns the canonical snake-case string representation of this mapping status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preserved => "preserved",
            Self::Reconciled => "reconciled",
            Self::BoundaryAdded => "boundary_added",
            Self::BoundaryRemoved => "boundary_removed",
            Self::Unresolved => "unresolved",
        }
    }
}

impl fmt::Display for ProfileMigrationMappingStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Deterministic reconciliation mapping record for a single prim across profile versions.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ProfileMigrationEntry {
    pub layer_id: String,
    pub prim_path: String,
    pub status: ProfileMigrationMappingStatus,
    pub prior_key: Option<EngineeringEntityKey>,
    pub current_key: Option<EngineeringEntityKey>,
    pub prior_type_key: Option<EngineeringEntityKey>,
    pub current_type_key: Option<EngineeringEntityKey>,
    pub reason: String,
}

/// Summary of profile migration effects separated from engineering revision deltas.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileMigrationSummary {
    pub prior_profile_id: Option<String>,
    pub prior_profile_version: Option<String>,
    pub prior_profile_hash: Option<HashDigest>,
    pub active_profile_id: Option<String>,
    pub active_profile_version: Option<String>,
    pub active_profile_hash: Option<HashDigest>,
    pub preserved_count: usize,
    pub reconciled_count: usize,
    pub boundary_added_count: usize,
    pub boundary_removed_count: usize,
    pub unresolved_count: usize,
    pub entries: Vec<ProfileMigrationEntry>,
    pub diagnostics: Vec<String>,
}

impl ProfileMigrationSummary {
    /// Returns `true` when profile reconciliation observed any identity remapping,
    /// boundary change, unresolved prim, or active profile hash change.
    #[must_use]
    pub fn has_migration_effects(&self) -> bool {
        self.reconciled_count > 0
            || self.boundary_added_count > 0
            || self.boundary_removed_count > 0
            || self.unresolved_count > 0
            || (self.prior_profile_hash.is_some()
                && self.prior_profile_hash != self.active_profile_hash)
    }
}
