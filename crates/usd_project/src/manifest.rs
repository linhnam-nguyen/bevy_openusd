use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{ModelId, ModelSourceKind, ProjectRoot, SceneId};

pub const PROJECT_MANIFEST_SCHEMA_VERSION: u32 = 3;

/// Git ref namespace prefix for immutable per-model source-baseline snapshots.
pub const SOURCE_BASELINE_REF_PREFIX: &str = "refs/nemeton/sources/";

const SNAPSHOT_SHA1_HEX_LEN: usize = 40;
const PROFILE_HASH_HEX_LEN: usize = 64;

/// Builds the canonical hidden Git reference name for a Model source-baseline
/// snapshot.
pub fn source_baseline_ref_name(model_id: ModelId, snapshot_id: &str) -> String {
    format!("{SOURCE_BASELINE_REF_PREFIX}{model_id}/{snapshot_id}")
}

/// Errors raised by the versioned Project manifest contract.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProjectManifestError {
    #[error("unsupported Project manifest schema version {actual}; expected {expected}")]
    UnsupportedSchemaVersion { expected: u32, actual: u32 },
    #[error("Project name must not be empty")]
    EmptyProjectName,
    #[error("Project content display name must not be empty")]
    EmptyDisplayName,
    #[error("invalid storage key: {value}")]
    InvalidStorageKey { value: String },
    #[error("duplicate SceneId in Project manifest: {id}")]
    DuplicateSceneId { id: SceneId },
    #[error("duplicate ModelId in Project manifest: {id}")]
    DuplicateModelId { id: ModelId },
    #[error("duplicate storage key in Project manifest: {value}")]
    DuplicateStorageKey { value: String },
    #[error("invalid model source kind in Project manifest")]
    InvalidModelSourceKind,
    #[error("Project root SceneId is not registered: {id}")]
    MissingRootScene { id: SceneId },
    #[error("Project root ModelId is not registered: {id}")]
    MissingRootModel { id: ModelId },
    #[error("invalid engineering profile provenance in Project manifest for Model {id}")]
    InvalidEngineeringProfileProvenance { id: ModelId },
    #[error("invalid source baseline association in Project manifest for Model {id}")]
    InvalidSourceBaseline { id: ModelId },
}

/// A validated one-component token used for Git-tracked Project storage.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct StorageKey(String);

impl StorageKey {
    pub fn new(value: impl Into<String>) -> Result<Self, ProjectManifestError> {
        let value = value.into();
        let drive_relative = value.as_bytes().get(1) == Some(&b':');
        let unsafe_component = value.is_empty()
            || value == "."
            || value == ".."
            || value.contains('/')
            || value.contains('\\')
            || value.contains('\0')
            || drive_relative;

        if unsafe_component {
            return Err(ProjectManifestError::InvalidStorageKey { value });
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StorageKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for StorageKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for StorageKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// The canonical Git-tracked Project metadata schema.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectManifestV1 {
    pub schema_version: u32,
    pub project_id: crate::ProjectId,
    pub name: String,
    pub root: ProjectRoot,
    pub scenes: Vec<SceneManifestEntry>,
    pub models: Vec<ModelManifestEntry>,
}

impl ProjectManifestV1 {
    pub fn new(
        project_id: crate::ProjectId,
        name: impl Into<String>,
        root: ProjectRoot,
        scenes: Vec<SceneManifestEntry>,
        models: Vec<ModelManifestEntry>,
    ) -> Self {
        Self {
            schema_version: PROJECT_MANIFEST_SCHEMA_VERSION,
            project_id,
            name: name.into(),
            root,
            scenes,
            models,
        }
    }

    pub fn validate_schema_version(&self) -> Result<(), ProjectManifestError> {
        if self.schema_version != PROJECT_MANIFEST_SCHEMA_VERSION {
            return Err(ProjectManifestError::UnsupportedSchemaVersion {
                expected: PROJECT_MANIFEST_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        Ok(())
    }

    /// Upgrades legacy Project manifests (v1 and v2) to the current schema
    /// version without changing stable IDs or storage keys. Legacy v1 storage
    /// keys were the only human label available, so they backfill missing
    /// display names deterministically. Legacy v2 manifests preserve absent
    /// `source_baseline` entries rather than fabricating a baseline.
    pub fn migrate_legacy(mut self) -> Result<Self, ProjectManifestError> {
        match self.schema_version {
            1 => {
                for scene in &mut self.scenes {
                    if scene.display_name.trim().is_empty() {
                        scene.display_name = scene.storage_key.to_string();
                    }
                }
                for model in &mut self.models {
                    if model.display_name.trim().is_empty() {
                        model.display_name = model.storage_key.to_string();
                    }
                }
                self.schema_version = PROJECT_MANIFEST_SCHEMA_VERSION;
            }
            2 => {
                self.schema_version = PROJECT_MANIFEST_SCHEMA_VERSION;
            }
            _ => {}
        }
        self.validate_schema_version()?;
        Ok(self)
    }

    /// Returns a value whose sequence fields have stable ID ordering.
    pub fn canonicalized(&self) -> Self {
        let mut canonical = self.clone();
        canonical.scenes.sort_by_key(|entry| entry.id);
        canonical.models.sort_by_key(|entry| entry.id);
        canonical
    }

    pub fn validate(&self) -> Result<(), ProjectManifestError> {
        self.validate_schema_version()?;
        if self.name.trim().is_empty() {
            return Err(ProjectManifestError::EmptyProjectName);
        }

        let mut scene_ids = HashSet::with_capacity(self.scenes.len());
        let mut model_ids = HashSet::with_capacity(self.models.len());
        let mut storage_keys = HashSet::with_capacity(self.scenes.len() + self.models.len());

        for scene in &self.scenes {
            if !scene_ids.insert(scene.id) {
                return Err(ProjectManifestError::DuplicateSceneId { id: scene.id });
            }
            if !storage_keys.insert(&scene.storage_key) {
                return Err(ProjectManifestError::DuplicateStorageKey {
                    value: scene.storage_key.to_string(),
                });
            }
            if scene.display_name.trim().is_empty() {
                return Err(ProjectManifestError::EmptyDisplayName);
            }
        }

        for model in &self.models {
            if !model_ids.insert(model.id) {
                return Err(ProjectManifestError::DuplicateModelId { id: model.id });
            }
            if !storage_keys.insert(&model.storage_key) {
                return Err(ProjectManifestError::DuplicateStorageKey {
                    value: model.storage_key.to_string(),
                });
            }
            if model.display_name.trim().is_empty() {
                return Err(ProjectManifestError::EmptyDisplayName);
            }
            if model.source_kind.validate().is_err() {
                return Err(ProjectManifestError::InvalidModelSourceKind);
            }
            if model
                .engineering_profile
                .as_ref()
                .is_some_and(|provenance| !is_valid_engineering_profile_provenance(provenance))
            {
                return Err(ProjectManifestError::InvalidEngineeringProfileProvenance {
                    id: model.id,
                });
            }
            if model
                .source_baseline
                .as_ref()
                .is_some_and(|baseline| !is_valid_source_baseline(model.id, baseline))
            {
                return Err(ProjectManifestError::InvalidSourceBaseline { id: model.id });
            }
        }

        match self.root {
            ProjectRoot::Empty => {}
            ProjectRoot::Scene(id) if !scene_ids.contains(&id) => {
                return Err(ProjectManifestError::MissingRootScene { id });
            }
            ProjectRoot::Model(id) if !model_ids.contains(&id) => {
                return Err(ProjectManifestError::MissingRootModel { id });
            }
            ProjectRoot::Scene(_) | ProjectRoot::Model(_) => {}
        }

        Ok(())
    }

    pub fn validate_and_index(&self) -> Result<ValidatedProjectManifest, ProjectManifestError> {
        self.clone().try_into()
    }
}

/// Validated manifest state with stable-ID indexes for runtime lookups.
#[derive(Clone, Debug)]
pub struct ValidatedProjectManifest {
    raw: ProjectManifestV1,
    scene_index: HashMap<SceneId, usize>,
    model_index: HashMap<ModelId, usize>,
}

impl ValidatedProjectManifest {
    pub fn raw(&self) -> &ProjectManifestV1 {
        &self.raw
    }

    pub fn scene(&self, id: SceneId) -> Option<&SceneManifestEntry> {
        self.scene_index
            .get(&id)
            .map(|index| &self.raw.scenes[*index])
    }

    pub fn model(&self, id: ModelId) -> Option<&ModelManifestEntry> {
        self.model_index
            .get(&id)
            .map(|index| &self.raw.models[*index])
    }

    pub fn scenes(&self) -> &[SceneManifestEntry] {
        &self.raw.scenes
    }

    pub fn models(&self) -> &[ModelManifestEntry] {
        &self.raw.models
    }
}

impl TryFrom<ProjectManifestV1> for ValidatedProjectManifest {
    type Error = ProjectManifestError;

    fn try_from(manifest: ProjectManifestV1) -> Result<Self, Self::Error> {
        manifest.validate()?;

        let mut scene_index = HashMap::with_capacity(manifest.scenes.len());
        for (index, scene) in manifest.scenes.iter().enumerate() {
            scene_index.insert(scene.id, index);
        }

        let mut model_index = HashMap::with_capacity(manifest.models.len());
        for (index, model) in manifest.models.iter().enumerate() {
            model_index.insert(model.id, index);
        }

        Ok(Self {
            raw: manifest,
            scene_index,
            model_index,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SceneManifestEntry {
    pub id: SceneId,
    pub storage_key: StorageKey,
    #[serde(default)]
    pub display_name: String,
}

/// Historical record of an engineering profile previously applied to a Model
/// before upgrading to a newer installed profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PriorEngineeringProfileRecord {
    pub profile_id: String,
    pub profile_version: String,
    pub profile_hash: String,
    pub source_system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalization_recipe_hash: Option<String>,
}

impl PriorEngineeringProfileRecord {
    fn from_active(active: &EngineeringProfileProvenance) -> Self {
        Self {
            profile_id: active.profile_id.clone(),
            profile_version: active.profile_version.clone(),
            profile_hash: active.profile_hash.clone(),
            source_system: active.source_system.clone(),
            normalization_recipe_hash: active.normalization_recipe_hash.clone(),
        }
    }
}

/// Historical provenance of the engineering profile applied when a Model was
/// ingested. Future imports always resolve the latest installed profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EngineeringProfileProvenance {
    pub profile_id: String,
    pub profile_version: String,
    pub profile_hash: String,
    pub source_system: String,
    pub enriched_instance_count: u64,
    pub derived_type_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalization_recipe_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_profiles: Vec<PriorEngineeringProfileRecord>,
}

impl EngineeringProfileProvenance {
    /// Returns `next` with this provenance recorded into `previous_profiles`
    /// while carrying existing history forward and deduplicating identical
    /// `(profile_id, profile_version, profile_hash)` records.
    #[must_use]
    pub fn with_migrated_profile(&self, mut next: Self) -> Self {
        let mut history: Vec<PriorEngineeringProfileRecord> = Vec::new();
        for record in self
            .previous_profiles
            .iter()
            .chain(next.previous_profiles.iter())
        {
            if same_active_profile_identity(record, &next) {
                continue;
            }
            if !history
                .iter()
                .any(|existing| same_prior_profile_identity(existing, record))
            {
                history.push(record.clone());
            }
        }

        let current_as_prior = PriorEngineeringProfileRecord::from_active(self);
        if !same_active_profile_identity(&current_as_prior, &next) {
            history.retain(|existing| !same_prior_profile_identity(existing, &current_as_prior));
            history.push(current_as_prior);
        }

        next.previous_profiles = history;
        next
    }
}

/// Association between a canonical Project Model and its retained immutable
/// source-baseline snapshot stored under `refs/nemeton/sources/`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceBaselineAssociation {
    pub snapshot_id: String,
    pub ref_name: String,
    pub source_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalization_recipe_hash: Option<String>,
    pub source_document_scope: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelManifestEntry {
    pub id: ModelId,
    pub source_kind: ModelSourceKind,
    pub storage_key: StorageKey,
    #[serde(default)]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engineering_profile: Option<EngineeringProfileProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_baseline: Option<SourceBaselineAssociation>,
}

fn is_valid_provenance_token(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn is_lowercase_hex_with_len(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_sha256_hex(value: &str) -> bool {
    is_lowercase_hex_with_len(value, PROFILE_HASH_HEX_LEN)
}

fn is_valid_snapshot_id(value: &str) -> bool {
    is_lowercase_hex_with_len(value, SNAPSHOT_SHA1_HEX_LEN)
        || is_lowercase_hex_with_len(value, PROFILE_HASH_HEX_LEN)
}

fn same_prior_profile_identity(
    left: &PriorEngineeringProfileRecord,
    right: &PriorEngineeringProfileRecord,
) -> bool {
    left.profile_id == right.profile_id
        && left.profile_version == right.profile_version
        && left.profile_hash == right.profile_hash
}

fn same_active_profile_identity(
    record: &PriorEngineeringProfileRecord,
    active: &EngineeringProfileProvenance,
) -> bool {
    record.profile_id == active.profile_id
        && record.profile_version == active.profile_version
        && record.profile_hash == active.profile_hash
}

fn is_valid_prior_profile_record(record: &PriorEngineeringProfileRecord) -> bool {
    is_valid_provenance_token(&record.profile_id)
        && is_valid_provenance_token(&record.profile_version)
        && is_valid_provenance_token(&record.source_system)
        && is_valid_sha256_hex(&record.profile_hash)
        && record
            .normalization_recipe_hash
            .as_deref()
            .is_none_or(is_valid_sha256_hex)
}

fn is_valid_engineering_profile_provenance(provenance: &EngineeringProfileProvenance) -> bool {
    let active_valid = is_valid_provenance_token(&provenance.profile_id)
        && is_valid_provenance_token(&provenance.profile_version)
        && is_valid_provenance_token(&provenance.source_system)
        && is_valid_sha256_hex(&provenance.profile_hash)
        && provenance
            .normalization_recipe_hash
            .as_deref()
            .is_none_or(is_valid_sha256_hex);
    if !active_valid {
        return false;
    }

    if !provenance
        .previous_profiles
        .iter()
        .all(is_valid_prior_profile_record)
    {
        return false;
    }

    if provenance
        .previous_profiles
        .windows(2)
        .any(|pair| same_prior_profile_identity(&pair[0], &pair[1]))
    {
        return false;
    }

    if let Some(last) = provenance.previous_profiles.last()
        && same_active_profile_identity(last, provenance)
    {
        return false;
    }

    true
}

fn is_valid_source_baseline(model_id: ModelId, baseline: &SourceBaselineAssociation) -> bool {
    is_valid_snapshot_id(&baseline.snapshot_id)
        && baseline.ref_name == source_baseline_ref_name(model_id, &baseline.snapshot_id)
        && is_valid_sha256_hex(&baseline.source_fingerprint)
        && baseline
            .profile_hash
            .as_deref()
            .is_none_or(is_valid_sha256_hex)
        && baseline
            .normalization_recipe_hash
            .as_deref()
            .is_none_or(is_valid_sha256_hex)
        && is_valid_provenance_token(&baseline.source_document_scope)
}

#[cfg(test)]
#[path = "../tests/contracts/manifest_tests.rs"]
mod tests;
