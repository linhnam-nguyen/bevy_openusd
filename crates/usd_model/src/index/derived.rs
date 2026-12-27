//! Root derived semantic index, provenance, stage units, and diagnostics.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::comparison::ProfileMigrationEntry;
use crate::hash::HashDigest;
use crate::identity::EngineeringEntityKey;
use crate::index::{
    DependencyEdge, EngineeringRecord, EngineeringTypeRecord, OccurrenceEngineeringBinding,
    PhysicalOccurrenceKey, PhysicalOccurrenceRecord, TechnicalSpecKey, TechnicalSpecRecord,
};

/// Schema version of the derived semantic index contract.
pub const DERIVED_INDEX_SCHEMA_VERSION: u32 = 1;

/// Extraction recipe version for deterministic derived semantic indexing.
pub const DERIVED_EXTRACTION_RECIPE_VERSION: u32 = 2;

/// Stage-level physical units and temporal framing metadata.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StageUnitContext {
    pub meters_per_unit: f64,
    pub up_axis: String,
    pub time_codes_per_second: Option<f64>,
    pub frames_per_second: Option<f64>,
    pub start_time_code: Option<f64>,
    pub end_time_code: Option<f64>,
}

/// Revision, source proof, profile, and recipe provenance for a derived index.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SemanticIndexProvenance {
    pub source_proof_hash: HashDigest,
    pub revision_id: String,
    pub is_dirty_working: bool,
    pub profile_id: Option<String>,
    pub profile_version: Option<String>,
    pub profile_hash: Option<HashDigest>,
    pub config_hash: HashDigest,
    pub extraction_recipe_version: u32,
    pub schema_version: u32,
}

/// Explicit non-silent diagnostic emitted during derived semantic extraction.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtractionDiagnostic {
    DuplicateEngineeringIdentity {
        key: EngineeringEntityKey,
        first_layer: String,
        first_prim_path: String,
        duplicate_layer: String,
        duplicate_prim_path: String,
    },
    InvalidNemetonCustomData {
        layer_id: String,
        prim_path: String,
        reason: String,
    },
    UnknownTypeAttribution {
        instance_key: EngineeringEntityKey,
        prim_path: String,
        reason: String,
    },
    UncertainDependency {
        prim_path: String,
        detail: String,
    },
    UnsupportedFieldValue {
        layer_id: String,
        spec_path: String,
        field: String,
        detail: String,
    },
}

/// Complete derived semantic index spanning authored specs, engineering entities,
/// physical occurrences, dependency edges, and extraction diagnostics.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DerivedSemanticIndex {
    pub index_id: HashDigest,
    pub provenance: SemanticIndexProvenance,
    pub stage_units: StageUnitContext,
    #[serde(with = "map_entries")]
    pub technical_specs: BTreeMap<TechnicalSpecKey, TechnicalSpecRecord>,
    #[serde(with = "map_entries")]
    pub engineering_entities: BTreeMap<EngineeringEntityKey, EngineeringRecord>,
    #[serde(with = "map_entries")]
    pub engineering_types: BTreeMap<EngineeringEntityKey, EngineeringTypeRecord>,
    #[serde(with = "map_entries")]
    pub physical_occurrences: BTreeMap<PhysicalOccurrenceKey, PhysicalOccurrenceRecord>,
    pub dependencies: Vec<DependencyEdge>,
    pub diagnostics: Vec<ExtractionDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migration_entries: Vec<ProfileMigrationEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_profile_hash: Option<HashDigest>,
}

impl DerivedSemanticIndex {
    /// Returns `true` when this index matches the expected provenance exactly.
    #[must_use]
    pub fn matches_provenance(&self, expected: &SemanticIndexProvenance) -> bool {
        &self.provenance == expected
    }

    /// Returns `true` if any duplicate identity diagnostic or unresolved collision binding exists.
    #[must_use]
    pub fn has_identity_collisions(&self) -> bool {
        let has_diagnostic = self.diagnostics.iter().any(|diagnostic| {
            matches!(
                diagnostic,
                ExtractionDiagnostic::DuplicateEngineeringIdentity { .. }
            )
        });
        if has_diagnostic {
            return true;
        }
        self.physical_occurrences.values().any(|record| {
            matches!(
                record.binding,
                OccurrenceEngineeringBinding::UnresolvedCollision { .. }
            )
        })
    }
}

mod map_entries {
    use std::collections::BTreeMap;

    use serde::de;
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<K, V, S>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(map.len()))?;
        for entry in map {
            seq.serialize_element(&entry)?;
        }
        seq.end()
    }

    pub fn deserialize<'de, K, V, D>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let entries = Vec::<(K, V)>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for (key, value) in entries {
            if map.insert(key, value).is_some() {
                return Err(de::Error::custom(
                    "duplicate map key in derived semantic index",
                ));
            }
        }
        Ok(map)
    }
}
