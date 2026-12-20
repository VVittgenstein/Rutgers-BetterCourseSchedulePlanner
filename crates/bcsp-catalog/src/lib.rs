//! Target-neutral Rutgers Catalog normalization.
//!
//! This crate turns typed upstream DTOs into deterministic course groups,
//! offering variants, exact section identities, occurrences, and provenance.
//! Storage transactions, refresh scheduling, query predicates, and live Open
//! state are intentionally owned elsewhere.

#![forbid(unsafe_code)]
#![deny(warnings)]

mod canonical;
mod delivery;
mod mapping;
mod model;
mod normalize;
mod projection;
mod rederive;

pub use delivery::{normalize_time, parse_weekdays};
pub use mapping::{
    SnapshotMappingError, to_catalog_refresh_command, to_discovery_refresh_command,
    to_operational_discovery_snapshot, to_operational_snapshot,
};
pub use model::{
    CatalogMetrics, CatalogOpenSectionsSnapshot, CollectionPresence, CourseVariantFields,
    DayKnowledge, DeliveryModality, DuplicateAudit, DuplicateDisposition, InstructorReliability,
    NormalizedCatalogTarget, NormalizedCourseGroup, NormalizedCourseVariant, NormalizedInstructor,
    NormalizedOccurrence, NormalizedSection, OccurrenceEvidence, OccurrenceKind,
    OccurrenceModality, Requiredness, Sha256Hex, Sha256HexError, Synchronicity, TimeKnowledge,
    Weekday, WeekdaySet,
};
pub use normalize::{NormalizationError, normalize_target, variant_fingerprint_v1};
pub use projection::{
    CatalogRowFacts, ProjectionError, TargetDiscoveryAccumulator, TargetDiscoveryContent,
    TargetDiscoverySummary, project_occurrence_filter_values, project_section_filter_values,
    project_variant_filter_values, to_catalog_discovery_from_snapshots_v1,
    to_catalog_discovery_response_v1, to_catalog_refresh_checkpoint_v1,
    to_catalog_refresh_observation_v1, to_catalog_refresh_status_v1, to_normalized_catalog_v1,
    validate_stored_catalog_projection,
};
pub use rederive::{
    CATALOG_DERIVATION_VERSION, LEGACY_CATALOG_DERIVATION_VERSION, RederivationError,
    RederivationReport, TargetRederivationReport, rederive_stored_delivery,
    rederive_stored_delivery_now,
};
