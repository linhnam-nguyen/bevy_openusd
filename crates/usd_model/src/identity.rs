//! Stable identity values for semantic model objects.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

const MAX_SOURCE_SYSTEM_BYTES: usize = 64;
const ENGINEERING_ENTITY_KEY_PREFIX: &str = "nemeton:v1:";

/// Identity of one logical model object across revisions.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct EntityKey(pub String);

impl EntityKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for EntityKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for EntityKey {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Source used to resolve an [`EntityKey`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum IdentitySource {
    RevitUniqueId,
    IfcGuid,
    ApplicationGuid,
    AssetIdentifier,
    PrimPath,
    Synthetic,
}

/// Validation errors for scoped semantic, technical, and occurrence identities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityScopeError {
    EmptySourceScope,
    InvalidSourceScope,
    InvalidSourceSystem,
    InvalidRole,
    EmptyNativeId,
    InvalidNativeId,
    EmptyLogicalLayerId,
    InvalidLogicalLayerId,
    EmptySpecPath,
    InvalidSpecPath,
    EmptyPlacementSegment,
    InvalidPlacementSegment,
    EmptyAnchorPrimPath,
    InvalidAnchorPrimPath,
}

impl fmt::Display for IdentityScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySourceScope => {
                formatter.write_str("source document scope must not be empty")
            }
            Self::InvalidSourceScope => {
                formatter.write_str("source document scope must not contain control characters")
            }
            Self::InvalidSourceSystem => formatter.write_str(
                "source system must be 1..=64 ASCII lowercase alphanumeric, '_', or '-' characters",
            ),
            Self::InvalidRole => {
                formatter.write_str("engineering role must be \"instance\" or \"type\"")
            }
            Self::EmptyNativeId => {
                formatter.write_str("native entity identifier must not be empty")
            }
            Self::InvalidNativeId => {
                formatter.write_str("native entity identifier must not contain control characters")
            }
            Self::EmptyLogicalLayerId => {
                formatter.write_str("logical layer identifier must not be empty")
            }
            Self::InvalidLogicalLayerId => {
                formatter.write_str("logical layer identifier must not contain control characters")
            }
            Self::EmptySpecPath => formatter.write_str("spec path must not be empty"),
            Self::InvalidSpecPath => formatter
                .write_str("spec path must start with '/' and must not contain control characters"),
            Self::EmptyPlacementSegment => {
                formatter.write_str("placement chain segment must not be empty")
            }
            Self::InvalidPlacementSegment => {
                formatter.write_str("placement chain segment must not contain control characters")
            }
            Self::EmptyAnchorPrimPath => formatter.write_str("anchor prim path must not be empty"),
            Self::InvalidAnchorPrimPath => formatter.write_str(
                "anchor prim path must start with '/' and must not contain control characters",
            ),
        }
    }
}

impl std::error::Error for IdentityScopeError {}

/// Role of a logical engineering entity within a source document scope.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringRole {
    Instance,
    Type,
}

impl EngineeringRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Type => "type",
        }
    }
}

impl fmt::Display for EngineeringRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for EngineeringRole {
    type Err = IdentityScopeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "instance" => Ok(Self::Instance),
            "type" => Ok(Self::Type),
            _ => Err(IdentityScopeError::InvalidRole),
        }
    }
}

/// Non-empty document scope isolating native identifiers across source files.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String")]
pub struct SourceDocumentScope(String);

impl SourceDocumentScope {
    pub fn try_new(value: impl Into<String>) -> Result<Self, IdentityScopeError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(IdentityScopeError::EmptySourceScope);
        }
        if value.chars().any(char::is_control) {
            return Err(IdentityScopeError::InvalidSourceScope);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SourceDocumentScope {
    type Error = IdentityScopeError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl fmt::Display for SourceDocumentScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Deserialize)]
struct RawEngineeringEntityKey {
    source_scope: SourceDocumentScope,
    source_system: String,
    role: EngineeringRole,
    native_id: String,
}

/// Scoped engineering entity identity that encodes injectively into [`EntityKey`].
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "RawEngineeringEntityKey")]
pub struct EngineeringEntityKey {
    source_scope: SourceDocumentScope,
    source_system: String,
    role: EngineeringRole,
    native_id: String,
}

impl EngineeringEntityKey {
    pub fn try_new(
        source_scope: SourceDocumentScope,
        source_system: impl Into<String>,
        role: EngineeringRole,
        native_id: impl Into<String>,
    ) -> Result<Self, IdentityScopeError> {
        let source_system = source_system.into();
        if source_system.is_empty()
            || source_system.len() > MAX_SOURCE_SYSTEM_BYTES
            || !source_system.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            })
        {
            return Err(IdentityScopeError::InvalidSourceSystem);
        }

        let native_id = native_id.into();
        if native_id.trim().is_empty() {
            return Err(IdentityScopeError::EmptyNativeId);
        }
        if native_id.chars().any(char::is_control) {
            return Err(IdentityScopeError::InvalidNativeId);
        }

        Ok(Self {
            source_scope,
            source_system,
            role,
            native_id,
        })
    }

    #[must_use]
    pub fn source_scope(&self) -> &SourceDocumentScope {
        &self.source_scope
    }

    #[must_use]
    pub fn source_system(&self) -> &str {
        &self.source_system
    }

    #[must_use]
    pub const fn role(&self) -> EngineeringRole {
        self.role
    }

    #[must_use]
    pub fn native_id(&self) -> &str {
        &self.native_id
    }

    /// Encodes this scoped key into a canonical length-prefixed [`EntityKey`].
    #[must_use]
    pub fn to_entity_key(&self) -> EntityKey {
        EntityKey::new(format!(
            "{ENGINEERING_ENTITY_KEY_PREFIX}{}:{}:{}:{}:{}:{}",
            self.source_scope.as_str().len(),
            self.source_scope.as_str(),
            self.source_system.len(),
            self.source_system,
            self.role.as_str(),
            self.native_id
        ))
    }

    /// Parses a canonical length-prefixed [`EntityKey`] produced by [`Self::to_entity_key`].
    #[must_use]
    pub fn parse_entity_key(key: &EntityKey) -> Option<Self> {
        let rest = key.as_str().strip_prefix(ENGINEERING_ENTITY_KEY_PREFIX)?;
        let (scope_raw, rest) = take_length_prefixed(rest)?;
        let (system_raw, rest) = take_length_prefixed(rest)?;
        let (role_raw, native_id_raw) = rest.split_once(':')?;

        let source_scope = SourceDocumentScope::try_new(scope_raw).ok()?;
        let role = EngineeringRole::from_str(role_raw).ok()?;
        Self::try_new(source_scope, system_raw, role, native_id_raw).ok()
    }
}

impl TryFrom<RawEngineeringEntityKey> for EngineeringEntityKey {
    type Error = IdentityScopeError;

    fn try_from(raw: RawEngineeringEntityKey) -> Result<Self, Self::Error> {
        Self::try_new(raw.source_scope, raw.source_system, raw.role, raw.native_id)
    }
}

fn parse_canonical_len(segment: &str) -> Option<usize> {
    let first = *segment.as_bytes().first()?;
    if !matches!(first, b'1'..=b'9') || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    segment.parse::<usize>().ok()
}

fn take_length_prefixed(input: &str) -> Option<(&str, &str)> {
    let (len_str, rest) = input.split_once(':')?;
    let byte_len = parse_canonical_len(len_str)?;
    if byte_len > rest.len() || !rest.is_char_boundary(byte_len) {
        return None;
    }
    let (value, after_value) = rest.split_at(byte_len);
    let remainder = after_value.strip_prefix(':')?;
    Some((value, remainder))
}

#[cfg(test)]
#[path = "../tests/unit/identity_tests.rs"]
mod tests;
