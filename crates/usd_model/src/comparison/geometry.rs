//! Physical geometry equivalence methods, outcomes, and evaluation records.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::identity::EngineeringEntityKey;

/// Progressive equivalence strategy that proved two geometry representations match.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GeometryEquivalenceMethod {
    CanonicalPrimitiveParameters,
    CanonicalMeshFaceSignature,
    CanonicalPolylineSignature,
    BidirectionalSurfaceEquivalence,
    BidirectionalCurveEquivalence,
}

impl GeometryEquivalenceMethod {
    /// Returns the canonical snake-case string representation of this equivalence method.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CanonicalPrimitiveParameters => "canonical_primitive_parameters",
            Self::CanonicalMeshFaceSignature => "canonical_mesh_face_signature",
            Self::CanonicalPolylineSignature => "canonical_polyline_signature",
            Self::BidirectionalSurfaceEquivalence => "bidirectional_surface_equivalence",
            Self::BidirectionalCurveEquivalence => "bidirectional_curve_equivalence",
        }
    }
}

impl fmt::Display for GeometryEquivalenceMethod {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Result of evaluating physical geometry equivalence between baseline and target prims.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GeometryEquivalenceOutcome {
    ExactEqual,
    ProvenEquivalent {
        method: GeometryEquivalenceMethod,
        max_observed_deviation_nanometers: u64,
    },
    Changed {
        reason: String,
        observed_deviation_nanometers: Option<u64>,
    },
    Uncertain {
        reason: String,
    },
}

/// Structured audit record for one geometry equivalence check across revisions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GeometryEquivalenceRecord {
    pub layer_id: String,
    pub baseline_prim_path: String,
    pub target_prim_path: String,
    pub schema_type: Option<String>,
    pub attributed_engineering_key: Option<EngineeringEntityKey>,
    pub tolerance_nanometers: u64,
    pub outcome: GeometryEquivalenceOutcome,
    pub technical_change_ids: Vec<u32>,
}
