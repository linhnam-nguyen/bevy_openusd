//! Deterministic semantic extraction from an OpenUSD stage.
//!
//! The extractor reads the composed [`openusd::usd::Stage`] directly and
//! returns renderer-neutral [`usd_model`] snapshots. It deliberately does not
//! depend on Bevy or on the viewer's projection layer.

mod adoption;
mod config;
mod derived;
mod extractor;
mod geometry;
mod identity;
mod metadata;
mod nvidia;
mod profile;
mod transform;
pub mod units;

pub use adoption::{
    AdoptionApplyError, AdoptionConflict, AdoptionConflictKind, AdoptionDiagnostic,
    AdoptionDiagnosticSeverity, AdoptionPropertySource, AdoptionSelectorInput, BoundaryProposal,
    GenericAdoptionInspectionReport, MatchedAdoptionPrim, PreparedSelectiveAdoption,
    PrimWriteStatus, PropertyDescriptor, ProposalConfidence, SelectiveAdoptionApplyReport,
    SelectiveAdoptionPreview, SelectiveAdoptionSpec, SubtreeSummary, adoption_stability_warnings,
    inspect_generic_adoption_closure, prepare_selective_adoption, preview_selective_adoption,
};
pub use config::{IdentityConfig, SemanticConfig};
pub use derived::{
    DerivedExtractionInput, IncrementalDerivedOutcome, build_empty_derived_index,
    compute_derived_provenance, extract_derived_index, normalize_layer_logical_id,
    normalize_portable_relative_path, try_update_derived_index_for_transforms,
};
pub use extractor::{SemanticExtractor, extract_stage};
pub use geometry::extract_geometry;
pub use identity::resolve_identity;
pub use metadata::{canonical_value, extract_metadata};
pub use nvidia::{
    NvidiaRevitClassificationConfig, NvidiaRevitConfig, NvidiaRevitFallbackAdapter,
    NvidiaRevitIdentityConfig, NvidiaRevitMeasurementMapping, NvidiaRevitPropertyMatcher,
    nvidia_revit_property_descriptor, nvidia_revit_property_descriptor_with_display_name,
};
pub use profile::{
    DerivedTypeRecord, EngineeringProfile, EnrichedPrimRecord, EnrichmentDiagnostic,
    EnrichmentError, EnrichmentOutcome, EnrichmentReport, IMPORT_PROFILES_DIR_ENV,
    NEMETON_CUSTOM_DATA_KEY, NormalizationDiagnostic, NormalizationSkipReason,
    NormalizedParentRecord, PreparedProfileMigration, ProfileMigrationApplyError,
    ProfileMigrationApplyReport, ProfileMigrationPlan, ProfileRegistry, ProfileRegistryError,
    ProfileValidationError, ValidatedEngineeringProfile, enrich_canonical_closure,
    plan_profile_migration,
};
pub use transform::{compute_world_transform_matrix, extract_transform};
pub use units::{UnitConversionError, UnitDefinition, UnitRegistry};
