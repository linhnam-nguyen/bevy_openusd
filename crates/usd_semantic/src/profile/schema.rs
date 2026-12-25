//! Declarative engineering import profile schema, validation, and canonical hashing.

use serde::Deserialize;
use thiserror::Error;
use usd_model::HashDigest;

const SUPPORTED_SCHEMA_VERSION: u32 = 1;
const MAX_IDENTIFIER_LEN: usize = 64;
const MAX_VERSION_LEN: usize = 64;
const MAX_EXTENSION_LEN: usize = 32;
const MAX_USD_TOKEN_LEN: usize = 128;
const MAX_USD_ATTRIBUTE_LEN: usize = 256;
const PROFILE_HASH_DOMAIN: &[u8] = b"nemeton.engineering-profile.v1\0";
const NORMALIZATION_RECIPE_HASH_DOMAIN: &[u8] = b"nemeton.canonical-normalization-recipe.v1\0";
const NORMALIZATION_RECIPE_VERSION: u32 = 1;
const NORMALIZATION_SORT_CONVENTION: &str = "utf8_byte_lexical_prim_name";
const NORMALIZATION_WRITER_FORMAT: &str = "openusd-usda-text-v1";

/// Validation failure returned when parsing or checking a declarative engineering profile.
#[derive(Debug, Error)]
pub enum ProfileValidationError {
    #[error("failed to parse engineering profile JSON: {0}")]
    JsonParse(#[from] serde_json::Error),

    #[error("unsupported profile schema_version {found}; expected {SUPPORTED_SCHEMA_VERSION}")]
    UnsupportedSchemaVersion { found: u32 },

    #[error("invalid profile field '{field}': {reason}")]
    InvalidField { field: &'static str, reason: String },

    #[error("profile selector must specify at least one non-empty layer_creator matcher")]
    EmptySelector,

    #[error("profile boundary specifier '{specifier}' is not permitted; only 'def' is allowed")]
    UnsupportedSpecifier { specifier: &'static str },

    #[error("profile exclusions.exclude_non_owned_layers must be true")]
    NonOwnedLayersNotExcluded,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileSpecifier {
    Def,
    Over,
    Class,
}

impl ProfileSpecifier {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Def => "def",
            Self::Over => "over",
            Self::Class => "class",
        }
    }

    const fn hash_tag(self) -> u8 {
        match self {
            Self::Def => 1,
            Self::Over => 2,
            Self::Class => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileIdentitySource {
    RevitUniqueId,
    IfcGuid,
    ApplicationGuid,
    AssetIdentifier,
}

impl ProfileIdentitySource {
    const fn hash_tag(self) -> u8 {
        match self {
            Self::RevitUniqueId => 1,
            Self::IfcGuid => 2,
            Self::ApplicationGuid => 3,
            Self::AssetIdentifier => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileValueType {
    String,
    Token,
}

impl ProfileValueType {
    const fn hash_tag(self) -> u8 {
        match self {
            Self::String => 1,
            Self::Token => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TypeMappingMode {
    DerivedIndexOnly,
}

impl TypeMappingMode {
    const fn hash_tag(self) -> u8 {
        match self {
            Self::DerivedIndexOnly => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DuplicateIdPolicy {
    FailClosed,
}

impl DuplicateIdPolicy {
    const fn hash_tag(self) -> u8 {
        match self {
            Self::FailClosed => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExistingNamespacePolicy {
    IdempotentIfEqualElseFailClosed,
}

impl ExistingNamespacePolicy {
    const fn hash_tag(self) -> u8 {
        match self {
            Self::IdempotentIfEqualElseFailClosed => 1,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileSelector {
    pub(crate) layer_creator_prefix: Option<String>,
    pub(crate) layer_creator_contains: Option<String>,
    pub(crate) required_source_extensions: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileBoundary {
    pub(crate) allowed_specifiers: Vec<ProfileSpecifier>,
    pub(crate) allowed_prim_types: Vec<String>,
    pub(crate) allowed_kinds: Vec<String>,
    pub(crate) allow_nested_identified_prims: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileExclusions {
    pub(crate) excluded_path_segments: Vec<String>,
    pub(crate) exclude_prototype_subtrees: bool,
    pub(crate) exclude_non_owned_layers: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileIdentity {
    pub(crate) instance_id_attribute: String,
    pub(crate) instance_id_source: ProfileIdentitySource,
    pub(crate) allowed_value_types: Vec<ProfileValueType>,
    pub(crate) display_name_attribute: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileTypeMapping {
    pub(crate) type_id_attribute: String,
    pub(crate) type_name_attribute: Option<String>,
    pub(crate) mode: TypeMappingMode,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileClassification {
    pub(crate) category_attribute: Option<String>,
    pub(crate) family_name_attribute: Option<String>,
    pub(crate) type_name_attribute: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileNormalization {
    pub(crate) permit_safe_sibling_sort: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileCapabilities {
    pub(crate) engineering_identity: bool,
    pub(crate) bim_classification: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileConflictPolicy {
    pub(crate) duplicate_id: DuplicateIdPolicy,
    pub(crate) existing_nemeton_namespace: ExistingNamespacePolicy,
}

/// Declarative configuration describing how an exporter's USD layers map to
/// Nemeton engineering identities and classification metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineeringProfile {
    pub schema_version: u32,
    pub profile_id: String,
    pub profile_version: String,
    pub source_system: String,
    pub(crate) selector: ProfileSelector,
    pub(crate) boundary: ProfileBoundary,
    pub(crate) exclusions: ProfileExclusions,
    pub(crate) identity: ProfileIdentity,
    pub(crate) type_mapping: Option<ProfileTypeMapping>,
    pub(crate) classification: ProfileClassification,
    pub(crate) normalization: ProfileNormalization,
    pub(crate) capabilities: ProfileCapabilities,
    pub(crate) conflict_policy: ProfileConflictPolicy,
}

/// A schema-validated [`EngineeringProfile`] paired with its canonical BLAKE3 digest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedEngineeringProfile {
    profile: EngineeringProfile,
    profile_hash: HashDigest,
}

impl ValidatedEngineeringProfile {
    /// Parses a JSON string, validates every declarative safety invariant, and
    /// computes the canonical domain-separated BLAKE3 profile digest.
    pub fn from_json_str(raw: &str) -> Result<Self, ProfileValidationError> {
        let profile: EngineeringProfile = serde_json::from_str(raw)?;
        validate_profile(&profile)?;
        let profile_hash = compute_profile_hash(&profile);
        Ok(Self {
            profile,
            profile_hash,
        })
    }

    /// Returns the validated declarative profile definition.
    #[must_use]
    pub fn profile(&self) -> &EngineeringProfile {
        &self.profile
    }

    /// Returns the canonical domain-separated BLAKE3 digest of this profile.
    #[must_use]
    pub fn profile_hash(&self) -> HashDigest {
        self.profile_hash
    }

    /// Returns `true` when this profile enables engineering identity enrichment.
    #[must_use]
    pub const fn supports_engineering_identity(&self) -> bool {
        self.profile.capabilities.engineering_identity
    }

    /// Returns `true` when this profile permits deterministic sibling `primChildren` sorting.
    #[must_use]
    pub const fn permits_safe_sibling_sort(&self) -> bool {
        self.profile.normalization.permit_safe_sibling_sort
    }

    /// Returns `true` when `creator` and optional `source_extension` satisfy
    /// every configured selector condition on this profile.
    #[must_use]
    pub fn matches_creator(&self, creator: Option<&str>, source_extension: Option<&str>) -> bool {
        let selector = &self.profile.selector;
        if !selector.required_source_extensions.is_empty() {
            let Some(ext) = source_extension else {
                return false;
            };
            let normalized = ext.trim_start_matches('.').to_ascii_lowercase();
            if !selector
                .required_source_extensions
                .iter()
                .any(|required| required == &normalized)
            {
                return false;
            }
        }

        let Some(creator) = creator else {
            return false;
        };
        if let Some(prefix) = selector.layer_creator_prefix.as_deref()
            && !creator.starts_with(prefix)
        {
            return false;
        }
        if let Some(contains) = selector.layer_creator_contains.as_deref()
            && !creator.contains(contains)
        {
            return false;
        }
        true
    }
}

fn validate_profile(profile: &EngineeringProfile) -> Result<(), ProfileValidationError> {
    if profile.schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(ProfileValidationError::UnsupportedSchemaVersion {
            found: profile.schema_version,
        });
    }

    validate_profile_id(&profile.profile_id)?;
    validate_semver(&profile.profile_version)?;
    validate_source_system(&profile.source_system)?;
    validate_selector(&profile.selector)?;
    validate_boundary(&profile.boundary)?;
    validate_exclusions(&profile.exclusions)?;
    validate_identity(&profile.identity)?;

    if let Some(type_mapping) = &profile.type_mapping {
        validate_type_mapping(type_mapping)?;
    }

    validate_classification(&profile.classification)?;
    validate_conflict_policy(&profile.conflict_policy)?;
    Ok(())
}

fn validate_profile_id(value: &str) -> Result<(), ProfileValidationError> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN {
        return Err(ProfileValidationError::InvalidField {
            field: "profile_id",
            reason: format!("length must be between 1 and {MAX_IDENTIFIER_LEN}"),
        });
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ProfileValidationError::InvalidField {
            field: "profile_id",
            reason: "must contain only ASCII [a-z0-9_]".to_owned(),
        });
    }
    Ok(())
}

fn validate_semver(value: &str) -> Result<(), ProfileValidationError> {
    if value.is_empty() || value.len() > MAX_VERSION_LEN {
        return Err(ProfileValidationError::InvalidField {
            field: "profile_version",
            reason: format!("length must be between 1 and {MAX_VERSION_LEN}"),
        });
    }
    let segments: Vec<&str> = value.split('.').collect();
    let valid_segments = segments.len() == 3
        && segments
            .iter()
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()));
    if !valid_segments {
        return Err(ProfileValidationError::InvalidField {
            field: "profile_version",
            reason: "must be MAJOR.MINOR.PATCH using ASCII digits".to_owned(),
        });
    }
    Ok(())
}

fn validate_source_system(value: &str) -> Result<(), ProfileValidationError> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN {
        return Err(ProfileValidationError::InvalidField {
            field: "source_system",
            reason: format!("length must be between 1 and {MAX_IDENTIFIER_LEN}"),
        });
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(ProfileValidationError::InvalidField {
            field: "source_system",
            reason: "must contain only ASCII [a-z0-9_-]".to_owned(),
        });
    }
    Ok(())
}

fn validate_selector(selector: &ProfileSelector) -> Result<(), ProfileValidationError> {
    let mut has_matcher = false;
    if let Some(prefix) = selector.layer_creator_prefix.as_deref() {
        validate_creator_matcher("selector.layer_creator_prefix", prefix)?;
        has_matcher = true;
    }
    if let Some(contains) = selector.layer_creator_contains.as_deref() {
        validate_creator_matcher("selector.layer_creator_contains", contains)?;
        has_matcher = true;
    }
    if !has_matcher {
        return Err(ProfileValidationError::EmptySelector);
    }

    for ext in &selector.required_source_extensions {
        if ext.is_empty()
            || ext.len() > MAX_EXTENSION_LEN
            || !ext
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(ProfileValidationError::InvalidField {
                field: "selector.required_source_extensions",
                reason: format!("extension '{ext}' must be lowercase ASCII [a-z0-9_] without dots"),
            });
        }
    }
    Ok(())
}

fn validate_creator_matcher(
    field: &'static str,
    value: &str,
) -> Result<(), ProfileValidationError> {
    if value.trim().is_empty() {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: "matcher cannot be empty or whitespace-only".to_owned(),
        });
    }
    if value.chars().any(char::is_control) {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: "matcher cannot contain control characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_boundary(boundary: &ProfileBoundary) -> Result<(), ProfileValidationError> {
    if boundary.allowed_specifiers.is_empty() {
        return Err(ProfileValidationError::InvalidField {
            field: "boundary.allowed_specifiers",
            reason: "must contain at least one allowed specifier".to_owned(),
        });
    }
    for specifier in &boundary.allowed_specifiers {
        if *specifier != ProfileSpecifier::Def {
            return Err(ProfileValidationError::UnsupportedSpecifier {
                specifier: specifier.as_str(),
            });
        }
    }

    if boundary.allowed_prim_types.is_empty() {
        return Err(ProfileValidationError::InvalidField {
            field: "boundary.allowed_prim_types",
            reason: "must contain at least one allowed prim type".to_owned(),
        });
    }
    for prim_type in &boundary.allowed_prim_types {
        validate_usd_identifier("boundary.allowed_prim_types", prim_type)?;
    }
    for kind in &boundary.allowed_kinds {
        validate_usd_identifier("boundary.allowed_kinds", kind)?;
    }
    Ok(())
}

fn validate_exclusions(exclusions: &ProfileExclusions) -> Result<(), ProfileValidationError> {
    if !exclusions.exclude_non_owned_layers {
        return Err(ProfileValidationError::NonOwnedLayersNotExcluded);
    }
    for segment in &exclusions.excluded_path_segments {
        validate_usd_identifier("exclusions.excluded_path_segments", segment)?;
    }
    Ok(())
}

fn validate_identity(identity: &ProfileIdentity) -> Result<(), ProfileValidationError> {
    validate_usd_attribute_name(
        "identity.instance_id_attribute",
        &identity.instance_id_attribute,
    )?;
    if identity.allowed_value_types.is_empty() {
        return Err(ProfileValidationError::InvalidField {
            field: "identity.allowed_value_types",
            reason: "must specify at least one allowed value type".to_owned(),
        });
    }
    if let Some(display_attr) = identity.display_name_attribute.as_deref() {
        validate_usd_attribute_name("identity.display_name_attribute", display_attr)?;
    }
    Ok(())
}

fn validate_type_mapping(type_mapping: &ProfileTypeMapping) -> Result<(), ProfileValidationError> {
    validate_usd_attribute_name(
        "type_mapping.type_id_attribute",
        &type_mapping.type_id_attribute,
    )?;
    if let Some(type_name_attr) = type_mapping.type_name_attribute.as_deref() {
        validate_usd_attribute_name("type_mapping.type_name_attribute", type_name_attr)?;
    }
    match type_mapping.mode {
        TypeMappingMode::DerivedIndexOnly => Ok(()),
    }
}

fn validate_classification(
    classification: &ProfileClassification,
) -> Result<(), ProfileValidationError> {
    if let Some(attr) = classification.category_attribute.as_deref() {
        validate_usd_attribute_name("classification.category_attribute", attr)?;
    }
    if let Some(attr) = classification.family_name_attribute.as_deref() {
        validate_usd_attribute_name("classification.family_name_attribute", attr)?;
    }
    if let Some(attr) = classification.type_name_attribute.as_deref() {
        validate_usd_attribute_name("classification.type_name_attribute", attr)?;
    }
    Ok(())
}

fn validate_conflict_policy(policy: &ProfileConflictPolicy) -> Result<(), ProfileValidationError> {
    match (policy.duplicate_id, policy.existing_nemeton_namespace) {
        (
            DuplicateIdPolicy::FailClosed,
            ExistingNamespacePolicy::IdempotentIfEqualElseFailClosed,
        ) => Ok(()),
    }
}

fn validate_usd_identifier(field: &'static str, value: &str) -> Result<(), ProfileValidationError> {
    if value.is_empty() || value.len() > MAX_USD_TOKEN_LEN {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: format!("identifier '{value}' must be 1..={MAX_USD_TOKEN_LEN} bytes"),
        });
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: "identifier cannot be empty".to_owned(),
        });
    };
    let valid_first = first.is_ascii_alphabetic() || first == b'_';
    let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid_first || !valid_rest {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: format!("identifier '{value}' must match [A-Za-z_][A-Za-z0-9_]*"),
        });
    }
    Ok(())
}

fn validate_usd_attribute_name(
    field: &'static str,
    value: &str,
) -> Result<(), ProfileValidationError> {
    if value.is_empty() || value.len() > MAX_USD_ATTRIBUTE_LEN {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: format!("attribute name '{value}' must be 1..={MAX_USD_ATTRIBUTE_LEN} bytes"),
        });
    }
    if value.starts_with(':') || value.ends_with(':') || value.contains("::") {
        return Err(ProfileValidationError::InvalidField {
            field,
            reason: format!("attribute name '{value}' has empty namespace segment"),
        });
    }
    for segment in value.split(':') {
        let mut bytes = segment.bytes();
        let Some(first) = bytes.next() else {
            return Err(ProfileValidationError::InvalidField {
                field,
                reason: format!("attribute name '{value}' has empty namespace segment"),
            });
        };
        let valid_first = first.is_ascii_alphabetic() || first == b'_';
        let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_first || !valid_rest {
            return Err(ProfileValidationError::InvalidField {
                field,
                reason: format!(
                    "attribute name '{value}' contains invalid USD attribute segment '{segment}'"
                ),
            });
        }
    }
    Ok(())
}

fn compute_profile_hash(profile: &EngineeringProfile) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PROFILE_HASH_DOMAIN);
    hash_u32(&mut hasher, profile.schema_version);
    hash_str(&mut hasher, &profile.profile_id);
    hash_str(&mut hasher, &profile.profile_version);
    hash_str(&mut hasher, &profile.source_system);

    hash_option_str(
        &mut hasher,
        profile.selector.layer_creator_prefix.as_deref(),
    );
    hash_option_str(
        &mut hasher,
        profile.selector.layer_creator_contains.as_deref(),
    );
    hash_str_slice(&mut hasher, &profile.selector.required_source_extensions);

    hash_u64(
        &mut hasher,
        profile.boundary.allowed_specifiers.len() as u64,
    );
    for specifier in &profile.boundary.allowed_specifiers {
        hasher.update(&[specifier.hash_tag()]);
    }
    hash_str_slice(&mut hasher, &profile.boundary.allowed_prim_types);
    hash_str_slice(&mut hasher, &profile.boundary.allowed_kinds);
    hash_bool(&mut hasher, profile.boundary.allow_nested_identified_prims);

    hash_str_slice(&mut hasher, &profile.exclusions.excluded_path_segments);
    hash_bool(&mut hasher, profile.exclusions.exclude_prototype_subtrees);
    hash_bool(&mut hasher, profile.exclusions.exclude_non_owned_layers);

    hash_str(&mut hasher, &profile.identity.instance_id_attribute);
    hasher.update(&[profile.identity.instance_id_source.hash_tag()]);
    hash_u64(
        &mut hasher,
        profile.identity.allowed_value_types.len() as u64,
    );
    for value_type in &profile.identity.allowed_value_types {
        hasher.update(&[value_type.hash_tag()]);
    }
    hash_option_str(
        &mut hasher,
        profile.identity.display_name_attribute.as_deref(),
    );

    match &profile.type_mapping {
        Some(mapping) => {
            hasher.update(&[1]);
            hash_str(&mut hasher, &mapping.type_id_attribute);
            hash_option_str(&mut hasher, mapping.type_name_attribute.as_deref());
            hasher.update(&[mapping.mode.hash_tag()]);
        }
        None => {
            hasher.update(&[0]);
        }
    }

    hash_option_str(
        &mut hasher,
        profile.classification.category_attribute.as_deref(),
    );
    hash_option_str(
        &mut hasher,
        profile.classification.family_name_attribute.as_deref(),
    );
    hash_option_str(
        &mut hasher,
        profile.classification.type_name_attribute.as_deref(),
    );

    hash_bool(&mut hasher, profile.normalization.permit_safe_sibling_sort);
    hash_bool(&mut hasher, profile.capabilities.engineering_identity);
    hash_bool(&mut hasher, profile.capabilities.bim_classification);
    hasher.update(&[profile.conflict_policy.duplicate_id.hash_tag()]);
    hasher.update(&[profile
        .conflict_policy
        .existing_nemeton_namespace
        .hash_tag()]);

    HashDigest::new(*hasher.finalize().as_bytes())
}

pub(crate) fn compute_normalization_recipe_hash(
    profile_hash: HashDigest,
    permit_safe_sibling_sort: bool,
) -> HashDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(NORMALIZATION_RECIPE_HASH_DOMAIN);
    hash_u32(&mut hasher, NORMALIZATION_RECIPE_VERSION);
    hasher.update(profile_hash.as_bytes());
    hash_bool(&mut hasher, permit_safe_sibling_sort);
    hash_str(&mut hasher, NORMALIZATION_SORT_CONVENTION);
    hash_str(&mut hasher, NORMALIZATION_WRITER_FORMAT);
    HashDigest::new(*hasher.finalize().as_bytes())
}

fn hash_u32(hasher: &mut blake3::Hasher, value: u32) {
    hasher.update(&value.to_le_bytes());
}

fn hash_u64(hasher: &mut blake3::Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

fn hash_bool(hasher: &mut blake3::Hasher, value: bool) {
    hasher.update(&[u8::from(value)]);
}

fn hash_str(hasher: &mut blake3::Hasher, value: &str) {
    hash_u64(hasher, value.len() as u64);
    hasher.update(value.as_bytes());
}

fn hash_option_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_str_slice(hasher: &mut blake3::Hasher, values: &[String]) {
    hash_u64(hasher, values.len() as u64);
    for value in values {
        hash_str(hasher, value);
    }
}
