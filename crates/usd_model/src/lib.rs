//! Pure semantic and diff domain types shared by USDHub subsystems.
//!
//! This crate deliberately has no dependency on Bevy, OpenUSD, Turso, gix, or
//! any transport implementation. It contains stable values that can be
//! produced from a live stage and compared across revisions.

pub mod change;
pub mod comparison;
pub mod hash;
pub mod identity;
pub mod index;
pub mod measurement;
pub mod semantic;
pub mod signature;
pub mod snapshot;
pub mod value;

pub use change::{ChangeFlags, PresenceState};
pub use comparison::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, CategoryCounts,
    ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonDiagnostic, ComparisonIdentity,
    ComparisonRecipe, ComparisonSide, ComparisonSummary, DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS,
    EngineeringEntityChange, FieldMetadataDelta, GenericTechnicalChange, GeometryComparisonMode,
    GeometryEquivalenceConfig, GeometryEquivalenceMethod, GeometryEquivalenceOutcome,
    GeometryEquivalenceRecord, ImpactCause, ImpactCauseKind, ImpactedOccurrence, PresenceCounts,
    ProfileMigrationEntry, ProfileMigrationMappingStatus, ProfileMigrationSummary,
    SemanticComparisonResult, SharedMaterialChange, StageLayerChange, TechnicalChangeKind,
    TechnicalChangeRecord, TechnicalScopeKind, TemporalChangeDetail, TemporalQualifier,
    UncertainImpactReason, UncertainImpactRecord,
};
pub use hash::{HashDigest, HashDigestError};
pub use identity::{
    EngineeringEntityKey, EngineeringRole, EntityKey, IdentityScopeError, IdentitySource,
    SourceDocumentScope,
};
pub use index::{
    CompositionArcKind, DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION,
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, DerivedSemanticIndex, EdgeProvenance,
    EngineeringIdentityProvenance, EngineeringRecord, EngineeringTypeRecord, ExtractionDiagnostic,
    OccurrenceEngineeringBinding, PhysicalOccurrenceKey, PhysicalOccurrenceRecord,
    RuntimeOccurrenceRef, SemanticIndexProvenance, StageUnitContext, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord, TimedValueSample, TypeAttributionStatus,
    TypedAuthoredField,
};
pub use measurement::{MeasurementMetadata, QuantitySpecId, UnitId};
pub use semantic::{
    BimClassificationInfo, BimIdentity, BimPropertyDescriptor, BimPropertyScope, SemanticInfo,
};
pub use signature::{BlobId, Bounds3, GeometrySignature, QuantizedPoint3, TransformSignature};
pub use snapshot::{
    EntitySnapshot, SemanticProperty, SemanticSnapshot, SnapshotId, SnapshotSource,
};
pub use value::CanonicalValue;
