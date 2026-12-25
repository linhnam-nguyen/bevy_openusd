//! Verified engineering instance and type records with explicit provenance.

use serde::{Deserialize, Serialize};

use crate::hash::HashDigest;
use crate::identity::EngineeringEntityKey;
use crate::index::TechnicalSpecKey;

/// Provenance explaining how a verified engineering identity was established.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngineeringIdentityProvenance {
    AuthoredNemetonCustomData { layer_id: String, prim_path: String },
}

/// Attribution status describing how an engineering type relationship was verified.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypeAttributionStatus {
    VerifiedAuthoredTypePrim { layer_id: String, prim_path: String },
    VerifiedInstanceMetadata { attribute: String },
    Unknown { reason: String },
}

/// Derived index record for a verified engineering entity instance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EngineeringRecord {
    pub key: EngineeringEntityKey,
    pub display_name: Option<String>,
    pub provenance: EngineeringIdentityProvenance,
    pub type_key: Option<EngineeringEntityKey>,
    pub type_attribution: TypeAttributionStatus,
    pub owned_technical_specs: Vec<TechnicalSpecKey>,
    pub signature: HashDigest,
}

/// Derived index record for a verified engineering type and its linked instances.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EngineeringTypeRecord {
    pub key: EngineeringEntityKey,
    pub type_name: Option<String>,
    pub attribution: TypeAttributionStatus,
    pub instance_keys: Vec<EngineeringEntityKey>,
    pub owned_technical_specs: Vec<TechnicalSpecKey>,
    pub signature: HashDigest,
}
