//! Declarative engineering import profiles and owned-layer enrichment.

pub(crate) mod enrichment;
mod registry;
mod schema;

pub use enrichment::{
    DerivedTypeRecord, EnrichedPrimRecord, EnrichmentDiagnostic, EnrichmentError,
    EnrichmentOutcome, EnrichmentReport, NEMETON_CUSTOM_DATA_KEY, NormalizationDiagnostic,
    NormalizationSkipReason, NormalizedParentRecord, enrich_canonical_closure,
};
pub use registry::{IMPORT_PROFILES_DIR_ENV, ProfileRegistry, ProfileRegistryError};
pub use schema::{EngineeringProfile, ProfileValidationError, ValidatedEngineeringProfile};
