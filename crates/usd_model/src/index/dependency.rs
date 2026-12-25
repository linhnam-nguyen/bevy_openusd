//! Typed dependency graph nodes, edges, and provenance records.

use serde::{Deserialize, Serialize};

use crate::identity::EngineeringEntityKey;
use crate::index::{PhysicalOccurrenceKey, TechnicalSpecKey, push_length_prefixed};

const DEPENDENCY_NODE_REF_PREFIX: &str = "node:v1:";

/// USD composition arc category represented on a dependency edge.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompositionArcKind {
    SubLayer,
    Reference,
    Payload,
    Inherits,
    Specializes,
    VariantSelection { set_name: String, selection: String },
}

/// Endpoint node identifier within the derived semantic dependency graph.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyNodeRef {
    Engineering { key: EngineeringEntityKey },
    TechnicalSpec { key: TechnicalSpecKey },
    PhysicalOccurrence { key: PhysicalOccurrenceKey },
    StagePrim { prim_path: String },
    Asset { identifier: String },
}

impl DependencyNodeRef {
    /// Encodes this node reference into an injective canonical string key.
    #[must_use]
    pub fn to_canonical_key(&self) -> String {
        let mut output = String::new();
        output.push_str(DEPENDENCY_NODE_REF_PREFIX);
        match self {
            Self::Engineering { key } => {
                output.push_str("engineering:");
                let encoded = key.to_entity_key();
                push_length_prefixed(&mut output, encoded.as_str());
            }
            Self::TechnicalSpec { key } => {
                output.push_str("technical_spec:");
                let encoded = key.to_canonical_key();
                push_length_prefixed(&mut output, &encoded);
            }
            Self::PhysicalOccurrence { key } => {
                output.push_str("physical_occurrence:");
                let encoded = key.to_canonical_key();
                push_length_prefixed(&mut output, &encoded);
            }
            Self::StagePrim { prim_path } => {
                output.push_str("stage_prim:");
                push_length_prefixed(&mut output, prim_path);
            }
            Self::Asset { identifier } => {
                output.push_str("asset:");
                push_length_prefixed(&mut output, identifier);
            }
        }
        output
    }
}

/// Semantic category and ordering metadata for a dependency edge.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyEdgeKind {
    EngineeringOwnsSpec,
    TypeToInstance,
    InstanceToOccurrence,
    ParentChild,
    MaterialBinding {
        purpose: Option<String>,
        strength: Option<String>,
        order_index: u32,
    },
    Relationship {
        name: String,
        order_index: u32,
    },
    Composition {
        arc_kind: CompositionArcKind,
        order_index: u32,
    },
}

impl DependencyEdgeKind {
    /// Returns the canonical snake-case kind string for this edge variant.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::EngineeringOwnsSpec => "engineering_owns_spec",
            Self::TypeToInstance => "type_to_instance",
            Self::InstanceToOccurrence => "instance_to_occurrence",
            Self::ParentChild => "parent_child",
            Self::MaterialBinding { .. } => "material_binding",
            Self::Relationship { .. } => "relationship",
            Self::Composition { .. } => "composition",
        }
    }
}

/// Evidence provenance describing how a dependency edge was produced.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EdgeProvenance {
    Authored { layer_id: String, spec_path: String },
    Composed { stage_path: String },
    Derived { rule: String },
    Uncertain { reason: String },
}

impl EdgeProvenance {
    /// Returns the canonical snake-case kind string for this provenance variant.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Authored { .. } => "authored",
            Self::Composed { .. } => "composed",
            Self::Derived { .. } => "derived",
            Self::Uncertain { .. } => "uncertain",
        }
    }
}

/// Directed typed edge connecting two nodes in the derived dependency graph.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DependencyEdge {
    pub source: DependencyNodeRef,
    pub target: DependencyNodeRef,
    pub kind: DependencyEdgeKind,
    pub provenance: EdgeProvenance,
}
