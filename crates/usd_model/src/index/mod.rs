//! Derived semantic index contracts for authored technical specs, verified
//! engineering identities, physical occurrences, and typed dependency graphs.

mod dependency;
mod derived;
mod engineering;
mod occurrence;
mod technical;

pub use dependency::{
    CompositionArcKind, DependencyEdge, DependencyEdgeKind, DependencyNodeRef, EdgeProvenance,
};
pub use derived::{
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    ExtractionDiagnostic, SemanticIndexProvenance, StageUnitContext,
};
pub use engineering::{
    EngineeringIdentityProvenance, EngineeringRecord, EngineeringTypeRecord, TypeAttributionStatus,
};
pub use occurrence::{
    OccurrenceEngineeringBinding, PhysicalOccurrenceKey, PhysicalOccurrenceRecord,
    RuntimeOccurrenceRef,
};
pub use technical::{
    TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord, TimedValueSample, TypedAuthoredField,
};

pub(super) fn push_length_prefixed(output: &mut String, segment: &str) {
    use std::fmt::Write;
    let _ = write!(output, "{}:{segment}:", segment.len());
}
