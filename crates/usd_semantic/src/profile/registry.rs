//! Deterministic registry for loading and matching validated engineering profiles.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use openusd::sdf::{AbstractData, FieldKey, Layer, Path as SdfPath};
use openusd::vt::Value;
use thiserror::Error;

use crate::profile::schema::{ProfileValidationError, ValidatedEngineeringProfile};

/// Optional environment variable pointing to a directory of declarative JSON
/// import profile overrides. When unset or empty, built-in committed profiles are loaded.
pub const IMPORT_PROFILES_DIR_ENV: &str = "USDHUB_IMPORT_PROFILES_DIR";

const MAX_PROFILE_BYTES: u64 = 256 * 1024;

const BUILTIN_PROFILES: [(&str, &str); 2] = [
    (
        "builtin:revit_hoops_cad.json",
        include_str!("../../../../import_profiles/revit_hoops_cad.json"),
    ),
    (
        "builtin:revit_omni_plugin_203.json",
        include_str!("../../../../import_profiles/revit_omni_plugin_203.json"),
    ),
];

/// Failure loading, validating, or matching an engineering profile registry.
#[derive(Debug, Error)]
pub enum ProfileRegistryError {
    #[error("invalid engineering profile directory '{}': {reason}", path.display())]
    InvalidDirectory { path: PathBuf, reason: String },

    #[error("I/O error reading engineering profile '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(
        "engineering profile '{}' exceeds maximum allowed size ({size} bytes > {max_bytes} bytes)",
        path.display()
    )]
    ProfileFileTooLarge {
        path: PathBuf,
        size: u64,
        max_bytes: u64,
    },

    #[error("symlink rejected while loading engineering profiles: '{}'", path.display())]
    SymlinkRejected { path: PathBuf },

    #[error("invalid engineering profile '{source_name}': {source}")]
    Validation {
        source_name: String,
        #[source]
        source: ProfileValidationError,
    },

    #[error(
        "duplicate engineering profile_id '{profile_id}' defined in '{first_source}' and '{duplicate_source}'"
    )]
    DuplicateProfileId {
        profile_id: String,
        first_source: String,
        duplicate_source: String,
    },

    #[error(
        "layer creator '{creator}' ambiguously matched multiple engineering profiles: {matched_profiles:?}"
    )]
    AmbiguousProfileMatch {
        creator: String,
        matched_profiles: Vec<String>,
    },

    #[error("failed to inspect layer '{}' for profile matching: {message}", path.display())]
    LayerRead { path: PathBuf, message: String },
}

/// Immutable snapshot of validated engineering import profiles.
///
/// Loading a registry once at the start of an import job isolates that job from
/// concurrent profile updates on disk.
#[derive(Clone, Debug)]
pub struct ProfileRegistry {
    profiles: Vec<ValidatedEngineeringProfile>,
}

impl ProfileRegistry {
    /// Loads the latest installed profile registry snapshot.
    ///
    /// When [`IMPORT_PROFILES_DIR_ENV`] is set and non-empty, loads strictly from
    /// that directory and fails closed on any directory, symlink, or schema error.
    /// Otherwise loads the committed built-in profiles.
    pub fn load_latest_installed() -> Result<Self, ProfileRegistryError> {
        match env::var_os(IMPORT_PROFILES_DIR_ENV) {
            Some(dir) if !dir.is_empty() => Self::load_from_directory(Path::new(&dir)),
            _ => Self::load_builtin(),
        }
    }

    /// Loads the committed built-in engineering profiles compiled into the crate.
    pub fn load_builtin() -> Result<Self, ProfileRegistryError> {
        let mut entries = Vec::with_capacity(BUILTIN_PROFILES.len());
        for (source_name, raw) in BUILTIN_PROFILES {
            let validated = ValidatedEngineeringProfile::from_json_str(raw).map_err(|source| {
                ProfileRegistryError::Validation {
                    source_name: source_name.to_owned(),
                    source,
                }
            })?;
            entries.push((source_name.to_owned(), validated));
        }
        Self::from_validated_entries(entries)
    }

    /// Loads and validates all `*.json` engineering profiles from `dir`.
    ///
    /// Rejects symlinks, non-directories, files larger than 256 KiB, malformed or
    /// invalid profile documents, duplicate `profile_id` values, and empty directories.
    pub fn load_from_directory(dir: &Path) -> Result<Self, ProfileRegistryError> {
        let dir_meta =
            fs::symlink_metadata(dir).map_err(|err| ProfileRegistryError::InvalidDirectory {
                path: dir.to_path_buf(),
                reason: err.to_string(),
            })?;
        if dir_meta.file_type().is_symlink() {
            return Err(ProfileRegistryError::SymlinkRejected {
                path: dir.to_path_buf(),
            });
        }
        if !dir_meta.is_dir() {
            return Err(ProfileRegistryError::InvalidDirectory {
                path: dir.to_path_buf(),
                reason: "path is not a directory".to_owned(),
            });
        }

        let read_dir = fs::read_dir(dir).map_err(|source| ProfileRegistryError::Io {
            path: dir.to_path_buf(),
            source,
        })?;

        let mut json_files: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| ProfileRegistryError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
            let path = entry.path();
            let is_json = path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if !is_json {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            json_files.push((file_name, path));
        }
        json_files.sort_by(|left, right| left.0.cmp(&right.0));

        if json_files.is_empty() {
            return Err(ProfileRegistryError::InvalidDirectory {
                path: dir.to_path_buf(),
                reason: "directory contains no .json engineering profiles".to_owned(),
            });
        }

        let mut entries = Vec::with_capacity(json_files.len());
        for (_, path) in json_files {
            let meta = fs::symlink_metadata(&path).map_err(|source| ProfileRegistryError::Io {
                path: path.clone(),
                source,
            })?;
            if meta.file_type().is_symlink() {
                return Err(ProfileRegistryError::SymlinkRejected { path });
            }
            if !meta.is_file() {
                return Err(ProfileRegistryError::InvalidDirectory {
                    path,
                    reason: "profile entry is not a regular file".to_owned(),
                });
            }
            if meta.len() > MAX_PROFILE_BYTES {
                return Err(ProfileRegistryError::ProfileFileTooLarge {
                    path,
                    size: meta.len(),
                    max_bytes: MAX_PROFILE_BYTES,
                });
            }

            let raw = read_bounded_utf8(&path, MAX_PROFILE_BYTES)?;
            let source_name = path.display().to_string();
            let validated = ValidatedEngineeringProfile::from_json_str(&raw).map_err(|source| {
                ProfileRegistryError::Validation {
                    source_name: source_name.clone(),
                    source,
                }
            })?;
            entries.push((source_name, validated));
        }

        Self::from_validated_entries(entries)
    }

    /// Matches a layer's `customLayerData.creator` string and optional source
    /// extension against the loaded profiles.
    ///
    /// Returns `Ok(None)` when no profile matches, `Ok(Some(profile))` on an exact
    /// unique match, and fails closed with [`ProfileRegistryError::AmbiguousProfileMatch`]
    /// if two or more profiles match.
    pub fn match_layer_creator(
        &self,
        creator: Option<&str>,
        source_extension: Option<&str>,
    ) -> Result<Option<&ValidatedEngineeringProfile>, ProfileRegistryError> {
        let mut matched: Vec<&ValidatedEngineeringProfile> = Vec::new();
        for profile in &self.profiles {
            if profile.matches_creator(creator, source_extension) {
                matched.push(profile);
            }
        }
        match matched.as_slice() {
            [] => Ok(None),
            [single] => Ok(Some(*single)),
            multiple => Err(ProfileRegistryError::AmbiguousProfileMatch {
                creator: creator.unwrap_or_default().to_owned(),
                matched_profiles: multiple
                    .iter()
                    .map(|p| p.profile().profile_id.clone())
                    .collect(),
            }),
        }
    }

    /// Opens `layer_path` read-only, inspects `customLayerData.creator`, and
    /// matches it against this registry.
    pub fn matches_layer_file(
        &self,
        layer_path: &Path,
        source_extension: Option<&str>,
    ) -> Result<Option<&ValidatedEngineeringProfile>, ProfileRegistryError> {
        let path_str = layer_path
            .to_str()
            .ok_or_else(|| ProfileRegistryError::LayerRead {
                path: layer_path.to_path_buf(),
                message: "layer path is not valid UTF-8".to_owned(),
            })?;
        let layer = Layer::open(path_str).map_err(|err| ProfileRegistryError::LayerRead {
            path: layer_path.to_path_buf(),
            message: err.to_string(),
        })?;
        let creator =
            read_layer_creator(&layer).map_err(|message| ProfileRegistryError::LayerRead {
                path: layer_path.to_path_buf(),
                message,
            })?;
        self.match_layer_creator(creator.as_deref(), source_extension)
    }

    fn from_validated_entries(
        entries: Vec<(String, ValidatedEngineeringProfile)>,
    ) -> Result<Self, ProfileRegistryError> {
        let mut by_id: BTreeMap<String, (String, ValidatedEngineeringProfile)> = BTreeMap::new();
        for (source_name, profile) in entries {
            let profile_id = profile.profile().profile_id.clone();
            if let Some((first_source, _)) = by_id.get(&profile_id) {
                return Err(ProfileRegistryError::DuplicateProfileId {
                    profile_id,
                    first_source: first_source.clone(),
                    duplicate_source: source_name,
                });
            }
            by_id.insert(profile_id, (source_name, profile));
        }

        let profiles = by_id.into_values().map(|(_, profile)| profile).collect();
        Ok(Self { profiles })
    }
}

pub(crate) fn read_layer_creator(layer: &Layer) -> Result<Option<String>, String> {
    read_layer_creator_from_data(layer.data())
}

pub(crate) fn read_layer_creator_from_data(
    data: &dyn AbstractData,
) -> Result<Option<String>, String> {
    let Some(value) = data
        .try_field(&SdfPath::abs_root(), FieldKey::CustomLayerData.as_str())
        .map_err(|err| err.to_string())?
    else {
        return Ok(None);
    };
    let Value::Dictionary(dict) = value.as_ref() else {
        return Ok(None);
    };
    Ok(match dict.get("creator") {
        Some(Value::String(creator)) => Some(creator.clone()),
        Some(Value::Token(creator)) => Some(creator.as_str().to_owned()),
        _ => None,
    })
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, ProfileRegistryError> {
    use std::io::Read;

    let file = fs::File::open(path).map_err(|source| ProfileRegistryError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ProfileRegistryError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(ProfileRegistryError::ProfileFileTooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            max_bytes,
        });
    }
    String::from_utf8(bytes).map_err(|err| ProfileRegistryError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, err),
    })
}
