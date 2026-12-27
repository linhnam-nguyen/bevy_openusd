//! Typed technical and engineering comparison result contracts.

mod category;
mod engineering;
mod geometry;
mod impact;
mod migration;
mod result;
mod technical;

pub use category::{
    ChangeCategory, ChangeCategorySet, ChangePresence, TemporalChangeDetail, TemporalQualifier,
};
pub use engineering::{
    ComparisonDiagnostic, ComparisonSide, EngineeringEntityChange, FieldMetadataDelta,
    GenericTechnicalChange, SharedMaterialChange, StageLayerChange,
};
pub use geometry::{
    GeometryEquivalenceMethod, GeometryEquivalenceOutcome, GeometryEquivalenceRecord,
};
pub use impact::{
    ImpactCause, ImpactCauseKind, ImpactedOccurrence, UncertainImpactReason, UncertainImpactRecord,
};
pub use migration::{
    ProfileMigrationEntry, ProfileMigrationMappingStatus, ProfileMigrationSummary,
};
pub use result::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, CategoryCounts,
    ComparisonIdentity, ComparisonRecipe, ComparisonSummary, DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS,
    GeometryComparisonMode, GeometryEquivalenceConfig, PresenceCounts, SemanticComparisonResult,
};
pub use technical::{TechnicalChangeKind, TechnicalChangeRecord, TechnicalScopeKind};
