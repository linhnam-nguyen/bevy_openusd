//! Physical occurrence identity, runtime occurrence handoff, and occurrence records.

use serde::{Deserialize, Serialize};

use crate::hash::HashDigest;
use crate::identity::{EngineeringEntityKey, IdentityScopeError};
use crate::index::push_length_prefixed;
use crate::signature::{GeometrySignature, TransformSignature};

const PHYSICAL_OCCURRENCE_KEY_PREFIX: &str = "occ:v1:";
const RUNTIME_OCCURRENCE_REF_PREFIX: &str = "rt:v1:";

#[derive(Deserialize)]
struct RawPhysicalOccurrenceKey {
    #[serde(default)]
    placement_chain: Vec<String>,
    anchor_prim_path: String,
    #[serde(default)]
    point_instance_id: Option<i64>,
}

/// Validated identity for one composed physical occurrence in a stage.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "RawPhysicalOccurrenceKey")]
pub struct PhysicalOccurrenceKey {
    placement_chain: Vec<String>,
    anchor_prim_path: String,
    point_instance_id: Option<i64>,
}

impl PhysicalOccurrenceKey {
    /// Constructs a validated physical occurrence key.
    ///
    /// # Errors
    ///
    /// Returns an [`IdentityScopeError`] when any placement segment is empty or
    /// contains control characters, or when `anchor_prim_path` is empty, does
    /// not start with `'/'`, or contains control characters.
    pub fn try_new(
        placement_chain: Vec<String>,
        anchor_prim_path: impl Into<String>,
        point_instance_id: Option<i64>,
    ) -> Result<Self, IdentityScopeError> {
        for segment in &placement_chain {
            if segment.trim().is_empty() {
                return Err(IdentityScopeError::EmptyPlacementSegment);
            }
            if segment.chars().any(char::is_control) {
                return Err(IdentityScopeError::InvalidPlacementSegment);
            }
        }

        let anchor_prim_path = anchor_prim_path.into();
        if anchor_prim_path.trim().is_empty() {
            return Err(IdentityScopeError::EmptyAnchorPrimPath);
        }
        if !anchor_prim_path.starts_with('/') || anchor_prim_path.chars().any(char::is_control) {
            return Err(IdentityScopeError::InvalidAnchorPrimPath);
        }

        Ok(Self {
            placement_chain,
            anchor_prim_path,
            point_instance_id,
        })
    }

    /// Returns the ordered placement chain leading to this occurrence.
    #[must_use]
    pub fn placement_chain(&self) -> &[String] {
        &self.placement_chain
    }

    /// Returns the anchor prim path for this occurrence.
    #[must_use]
    pub fn anchor_prim_path(&self) -> &str {
        &self.anchor_prim_path
    }

    /// Returns the optional authored point instance identifier.
    #[must_use]
    pub const fn point_instance_id(&self) -> Option<i64> {
        self.point_instance_id
    }

    /// Encodes this key into an injective length-prefixed canonical string.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        use std::fmt::Write;

        let mut output = String::with_capacity(
            PHYSICAL_OCCURRENCE_KEY_PREFIX.len() + self.anchor_prim_path.len() + 32,
        );
        output.push_str(PHYSICAL_OCCURRENCE_KEY_PREFIX);
        let _ = write!(output, "{}:", self.placement_chain.len());
        for segment in &self.placement_chain {
            push_length_prefixed(&mut output, segment);
        }
        push_length_prefixed(&mut output, &self.anchor_prim_path);
        match self.point_instance_id {
            Some(id) => {
                let _ = write!(output, "some:{id}");
            }
            None => output.push_str("none"),
        }
        output
    }
}

impl TryFrom<RawPhysicalOccurrenceKey> for PhysicalOccurrenceKey {
    type Error = IdentityScopeError;

    fn try_from(raw: RawPhysicalOccurrenceKey) -> Result<Self, Self::Error> {
        Self::try_new(
            raw.placement_chain,
            raw.anchor_prim_path,
            raw.point_instance_id,
        )
    }
}

/// Revision-scoped reference connecting a physical occurrence to a runtime handle.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuntimeOccurrenceRef {
    PrimPath {
        prim_path: String,
    },
    SceneMember {
        member_id: String,
        local_prim_path: String,
    },
    PointInstance {
        instancer_path: String,
        instance_index: u32,
        authored_id: Option<i64>,
    },
}

impl RuntimeOccurrenceRef {
    /// Encodes this runtime occurrence reference into an injective canonical lookup key.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        use std::fmt::Write;

        let mut output = String::new();
        output.push_str(RUNTIME_OCCURRENCE_REF_PREFIX);
        match self {
            Self::PrimPath { prim_path } => {
                output.push_str("prim_path:");
                push_length_prefixed(&mut output, prim_path);
            }
            Self::SceneMember {
                member_id,
                local_prim_path,
            } => {
                output.push_str("scene_member:");
                push_length_prefixed(&mut output, member_id);
                push_length_prefixed(&mut output, local_prim_path);
            }
            Self::PointInstance {
                instancer_path,
                instance_index,
                authored_id,
            } => {
                output.push_str("point_instance:");
                push_length_prefixed(&mut output, instancer_path);
                let _ = write!(output, "{instance_index}:");
                match authored_id {
                    Some(id) => {
                        let _ = write!(output, "some:{id}");
                    }
                    None => output.push_str("none"),
                }
            }
        }
        output
    }
}

/// Engineering identity binding status for a composed physical occurrence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OccurrenceEngineeringBinding {
    VerifiedInstance {
        key: EngineeringEntityKey,
    },
    VerifiedType {
        key: EngineeringEntityKey,
    },
    GenericTechnical,
    UnresolvedCollision {
        conflicting_key: EngineeringEntityKey,
        reason: String,
    },
}

impl OccurrenceEngineeringBinding {
    /// Returns the canonical snake-case kind string for this binding variant.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::VerifiedInstance { .. } => "verified_instance",
            Self::VerifiedType { .. } => "verified_type",
            Self::GenericTechnical => "generic_technical",
            Self::UnresolvedCollision { .. } => "unresolved_collision",
        }
    }
}

/// Derived index record for one composed physical occurrence in a stage.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PhysicalOccurrenceRecord {
    pub key: PhysicalOccurrenceKey,
    pub prim_path: String,
    pub binding: OccurrenceEngineeringBinding,
    pub owning_engineering_key: Option<EngineeringEntityKey>,
    pub type_key: Option<EngineeringEntityKey>,
    pub prototype_path: Option<String>,
    pub is_instance: bool,
    pub is_instance_proxy: bool,
    pub local_transform: TransformSignature,
    pub world_transform: TransformSignature,
    pub geometry: Option<GeometrySignature>,
    pub runtime_occurrences: Vec<RuntimeOccurrenceRef>,
    pub signature: HashDigest,
}
