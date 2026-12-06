use bcsp_contracts::{CourseGroupKey, CourseVariantKey, SectionKey, TermCampusKey};
use rusqlite::{Connection, Row, TransactionBehavior, params};
use serde_json::{Map, Value};

use crate::discovery::read_published_discovery;
use crate::open::load_complete_target_snapshot_state;
use crate::storage::{
    CatalogEntityKeys, catalog_rows_sha256_v1, load_derivation_version, load_target_state,
    load_target_state_at_version, optional_row_text, parse_provenance_kind,
    published_fts_term_exists, require_catalog_counts, require_catalog_hash,
    require_catalog_version, require_published_version, row_text, stored_sha256, target_id,
    u64_to_i64, validate_occurrence_metadata, validate_section_delivery,
};
use crate::{
    CompleteTargetSnapshotState, OperationalStorage, PublishedDiscoverySnapshot, StorageError,
    StorageResult, TargetState,
};

/// Catalog and Open publication state observed together for one target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogReadState {
    pub catalog: Option<TargetState>,
    pub complete: CompleteTargetSnapshotState,
    pub derivation_version: Option<u32>,
}

/// Catalog entity whose canonical filter fields are projected.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum CatalogFactKind {
    Variant,
    Section,
    Occurrence,
}

/// Typed projections from one pinned Catalog transaction.
///
/// ```compile_fail,E0616
/// use bcsp_operational_storage::CatalogRead;
///
/// fn connection<'a>(read: &CatalogRead<'a>) -> &'a rusqlite::Connection {
///     read.connection
/// }
/// ```
pub struct CatalogRead<'a> {
    connection: &'a Connection,
}

impl OperationalStorage {
    /// Pins the main database snapshot before invoking the callback.
    pub fn with_catalog_read<T, E>(
        &mut self,
        f: impl FnOnce(&CatalogRead<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<StorageError>,
    {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(StorageError::from)?;
        transaction
            .query_row(
                "SELECT singleton FROM main.catalog_discovery_state WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(StorageError::from)?;
        let value = f(&CatalogRead {
            connection: &transaction,
        })?;
        transaction.commit().map_err(StorageError::from)?;
        Ok(value)
    }
}

impl CatalogRead<'_> {
    pub fn discovery(&self) -> StorageResult<PublishedDiscoverySnapshot> {
        read_published_discovery(self.connection)
    }

    pub fn state(&self, target: &TermCampusKey) -> StorageResult<CatalogReadState> {
        let catalog = load_target_state(self.connection, target)?;
        let complete = load_complete_target_snapshot_state(self.connection, target)?;
        if catalog.as_ref().map_or(0, |s| s.current_content_version)
            != complete.catalog_content_version
        {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "catalog target",
            });
        }
        let derivation_version = catalog
            .as_ref()
            .map(|_| load_derivation_version(self.connection, target))
            .transpose()?;
        Ok(CatalogReadState {
            catalog,
            complete,
            derivation_version,
        })
    }

    fn publication_state<'s>(
        &self,
        target: &TermCampusKey,
        state: &'s CatalogReadState,
    ) -> StorageResult<&'s TargetState> {
        if state.complete.target != *target {
            return Err(StorageError::InvalidCommand {
                field: "complete.target",
                reason: "must match the requested target",
            });
        }
        let catalog = state
            .catalog
            .as_ref()
            .filter(|s| s.current_content_version > 0)
            .ok_or(StorageError::CatalogTargetNotPublished)?;
        let version = catalog.current_content_version;
        if catalog.target != *target {
            return Err(StorageError::InvalidCommand {
                field: "catalog.target",
                reason: "must match the requested target",
            });
        }
        if state.complete.catalog_content_version != version {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "catalog target",
            });
        }
        let publication =
            catalog
                .last_published
                .as_ref()
                .ok_or(StorageError::MissingPublishedObservation {
                    scope: "catalog publication",
                })?;
        if publication.resulting_content_version != Some(version) {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "publication observation",
            });
        }

        // Catalog attempts, Open publication and derivation can change within one content version.
        let live_catalog = load_target_state_at_version(self.connection, target, Some(version))?
            .ok_or(StorageError::CatalogTargetNotPublished)?;
        let live_complete = load_complete_target_snapshot_state(self.connection, target)?;
        let live_derivation_version = load_derivation_version(self.connection, target)?;
        if live_catalog != *catalog
            || live_complete != state.complete
            || state.derivation_version != Some(live_derivation_version)
        {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_targets",
                field: "publication metadata",
                reason: "differs from the pinned publication",
            });
        }
        if catalog.accepted_semantic_sha256.is_none() {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_targets",
                field: "accepted_semantic_hash",
                reason: "is required for a publication",
            });
        }
        if publication.source_content_sha256.is_none() {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_refresh_observations",
                field: "source_content_sha256",
                reason: "is required for a publication",
            });
        }
        if publication.counts != catalog.counts {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_refresh_observations",
                field: "entity counts",
                reason: "do not match the published target",
            });
        }
        if publication.error_stage.is_some() || publication.error_code.is_some() {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_refresh_observations",
                field: "failure metadata",
                reason: "must be absent for a publication",
            });
        }
        Ok(catalog)
    }

    /// Checks publication evidence, row ownership, counts and the canonical target digest.
    pub fn verify_publication(
        &self,
        target: &TermCampusKey,
        state: &CatalogReadState,
    ) -> StorageResult<()> {
        let catalog = self.publication_state(target, state)?;
        let id = target_id(target);
        let version = catalog.current_content_version;
        let mut owners = CatalogEntityKeys::default();
        let mut groups = Vec::new();
        let mut variants = Vec::new();
        let mut sections = Vec::new();

        self.visit_rows::<StorageError>(
            &id,
            "SELECT course_string, content_version FROM catalog_course_groups
             WHERE target_id = ?1 ORDER BY course_string",
            |row| {
                require_published_version("course group", row.get(1)?, version)?;
                let group = group_key(target, row_text(row, 0)?)?;
                owners.add_group(&group);
                groups.push(group);
                Ok(())
            },
        )?;
        self.visit_rows::<StorageError>(
            &id,
            "SELECT course_string, fingerprint, canonical_sha256, raw_multiplicity, content_version
             FROM catalog_course_variants WHERE target_id = ?1 ORDER BY course_string, fingerprint",
            |row| {
                require_published_version("course variant", row.get(4)?, version)?;
                let hash = row_text(row, 2)?;
                stored_sha256("catalog_course_variants", "canonical_sha256", hash)?;
                u32::try_from(row.get::<_, i64>(3)?)
                    .map_err(|_| StorageError::StoredIntegerOutOfRange)?;
                let key = variant_key(target, row, 0)?;
                owners.add_variant(&key)?;
                variants.push((key, hash.to_owned()));
                Ok(())
            },
        )?;
        self.visit_rows::<StorageError>(
            &id,
            "SELECT section_index, course_string, fingerprint, delivery_modality, synchronicity,
                    canonical_sha256, content_version
             FROM catalog_sections WHERE target_id = ?1 ORDER BY section_index",
            |row| {
                require_published_version("section", row.get(6)?, version)?;
                let hash = row_text(row, 5)?;
                stored_sha256("catalog_sections", "canonical_sha256", hash)?;
                validate_section_delivery(row_text(row, 3)?, row_text(row, 4)?)?;
                let section = section_key(target, row_text(row, 0)?)?;
                let variant = variant_key(target, row, 1)?;
                owners.add_section(&section, &variant)?;
                sections.push((variant, section, hash.to_owned()));
                Ok(())
            },
        )?;
        self.visit_rows(
            &id,
            "SELECT section_index, occurrence_key, ordinal, weekday, start_minute, end_minute,
                    time_knowledge, requiredness, occurrence_kind, modality, synchronicity,
                    evidence, normalization_reason, raw_sha256, content_version
             FROM catalog_occurrences WHERE target_id = ?1 ORDER BY section_index, occurrence_key",
            |row| {
                validate_occurrence_metadata(row, version)?;
                let section = section_key(target, row_text(row, 0)?)?;
                owners.add_occurrence(&section, row_text(row, 1)?)
            },
        )?;
        self.visit_rows(
            &id,
            "SELECT entity_kind, entity_key, field_name, source_sha256, source_ordinal, content_version
             FROM catalog_provenance WHERE target_id = ?1
             ORDER BY entity_kind, entity_key, field_name, source_ordinal",
            |row| {
                require_published_version("provenance", row.get(5)?, version)?;
                stored_sha256("catalog_provenance", "source_sha256", row_text(row, 3)?)?;
                let kind = parse_provenance_kind(row_text(row, 0)?)?;
                u32::try_from(row.get::<_, i64>(4)?)
                    .map_err(|_| StorageError::StoredIntegerOutOfRange)?;
                row_text(row, 2)?;
                owners.require_provenance_owner(kind, row_text(row, 1)?)
            },
        )?;
        require_catalog_counts(catalog.counts, owners.counts())?;
        drop(owners);
        let hash = catalog_rows_sha256_v1(
            target,
            groups.iter(),
            variants.iter().map(|(key, hash)| (key, hash.as_str())),
            sections
                .iter()
                .map(|(variant, section, hash)| (variant, section, hash.as_str())),
        )?;
        require_catalog_hash(catalog.accepted_semantic_sha256.as_deref(), &hash)
    }

    /// Visits variants in key order with their stored subject code and discovery fields.
    pub fn visit_discovery_variants<E>(
        &self,
        target: &TermCampusKey,
        version: u64,
        mut visit: impl FnMut(&CourseVariantKey, Option<&str>, &Value) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<StorageError>,
    {
        let id = target_id(target);
        require_catalog_version(self.connection, &id, version)?;
        self.visit_rows(&id, DISCOVERY_VARIANTS.sql, |row| {
            let facts = DISCOVERY_VARIANTS.facts(row, 3, version)?;
            let key = variant_key(target, row, 0)?;
            let subject = optional_row_text(row, 2).map_err(StorageError::from)?;
            visit(&key, subject, &facts)
        })
    }

    /// Visits one object per serving row, preserving absent fields and explicit JSON nulls.
    pub fn visit_filter_facts<E>(
        &self,
        target: &TermCampusKey,
        version: u64,
        kind: CatalogFactKind,
        mut visit: impl FnMut(&Value) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<StorageError>,
    {
        let id = target_id(target);
        require_catalog_version(self.connection, &id, version)?;
        let query = match kind {
            CatalogFactKind::Variant => VARIANT_FACTS,
            CatalogFactKind::Section => SECTION_FACTS,
            CatalogFactKind::Occurrence => OCCURRENCE_FACTS,
        };
        self.visit_rows(&id, query.sql, |row| visit(&query.facts(row, 0, version)?))
    }

    /// Matches an exact FTS term or course identifier in the requested target and version.
    pub fn keyword_exists(
        &self,
        target: &TermCampusKey,
        version: u64,
        token: &str,
    ) -> StorageResult<bool> {
        let id = target_id(target);
        let fts_exists = published_fts_term_exists(self.connection, &id, version, token)?;
        let group_exists: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS (
                 SELECT 1 FROM catalog_course_groups
                 WHERE target_id = ?1 AND content_version = ?2 AND course_string = ?3 COLLATE NOCASE
             )",
            )?
            .query_row(params![id, u64_to_i64(version)?, token], |row| row.get(0))?;
        Ok(fts_exists || group_exists)
    }

    fn visit_rows<E>(
        &self,
        id: &str,
        sql: &str,
        mut visit: impl FnMut(&Row<'_>) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<StorageError>,
    {
        let mut statement = self
            .connection
            .prepare_cached(sql)
            .map_err(StorageError::from)?;
        let mut rows = statement.query([id]).map_err(StorageError::from)?;
        while let Some(row) = rows.next().map_err(StorageError::from)? {
            visit(row)?;
        }
        Ok(())
    }
}

fn group_key(target: &TermCampusKey, course: &str) -> StorageResult<CourseGroupKey> {
    Ok(CourseGroupKey::try_new(
        target.term().as_str(),
        target.campus().as_str(),
        course,
    )?)
}

fn variant_key(
    target: &TermCampusKey,
    row: &Row<'_>,
    course_column: usize,
) -> StorageResult<CourseVariantKey> {
    Ok(CourseVariantKey::try_new(
        group_key(target, row_text(row, course_column)?)?,
        row_text(row, course_column + 1)?,
    )?)
}

fn section_key(target: &TermCampusKey, index: &str) -> StorageResult<SectionKey> {
    Ok(SectionKey::try_new(
        target.term().as_str(),
        target.campus().as_str(),
        index,
    )?)
}

struct FactQuery {
    table: &'static str,
    entity: &'static str,
    fields: &'static [&'static str],
    sql: &'static str,
}

impl FactQuery {
    fn facts(&self, row: &Row<'_>, version_column: usize, version: u64) -> StorageResult<Value> {
        require_published_version(self.entity, row.get(version_column)?, version)?;
        if optional_row_text(row, version_column + 1)? != Some("object") {
            return Err(StorageError::InvalidStoredProjection {
                table: self.table,
                field: "canonical_facts_json",
                reason: "must be a JSON object",
            });
        }
        let mut facts = Map::new();
        for (i, &field) in self.fields.iter().enumerate() {
            if let Some(raw) = optional_row_text(row, version_column + 2 + i)? {
                facts.insert(field.to_owned(), serde_json::from_str(raw)?);
            }
        }
        Ok(Value::Object(facts))
    }
}

const DISCOVERY_VARIANTS: FactQuery = FactQuery {
    table: "catalog_course_variants",
    entity: "course variant",
    fields: &["subject", "subjectDescription", "coreCodes"],
    sql: "SELECT course_string, fingerprint, subject_code, content_version,
                 CASE WHEN json_valid(canonical_facts_json, 1) THEN json_type(canonical_facts_json) END,
                 canonical_facts_json -> '$.subject', canonical_facts_json -> '$.subjectDescription',
                 canonical_facts_json -> '$.coreCodes'
          FROM catalog_course_variants WHERE target_id = ?1 ORDER BY course_string, fingerprint",
};
const VARIANT_FACTS: FactQuery = FactQuery {
    table: "catalog_course_variants",
    entity: "course variant",
    fields: &["subject", "subjectDescription", "courseNumber", "level", "coreCodes"],
    sql: "SELECT content_version,
                 CASE WHEN json_valid(canonical_facts_json, 1) THEN json_type(canonical_facts_json) END,
                 canonical_facts_json -> '$.subject', canonical_facts_json -> '$.subjectDescription',
                 canonical_facts_json -> '$.courseNumber', canonical_facts_json -> '$.level',
                 canonical_facts_json -> '$.coreCodes'
          FROM catalog_course_variants WHERE target_id = ?1 ORDER BY course_string, fingerprint",
};
const SECTION_FACTS: FactQuery = FactQuery {
    table: "catalog_sections",
    entity: "section",
    fields: &["instructors", "examCode", "examCodeText"],
    sql: "SELECT content_version,
                 CASE WHEN json_valid(canonical_facts_json, 1) THEN json_type(canonical_facts_json) END,
                 canonical_facts_json -> '$.instructors',
                 canonical_facts_json -> '$.examCode', canonical_facts_json -> '$.examCodeText'
          FROM catalog_sections WHERE target_id = ?1 ORDER BY section_index",
};
const OCCURRENCE_FACTS: FactQuery = FactQuery {
    table: "catalog_occurrences",
    entity: "occurrence",
    fields: &["campusLocation", "campusName"],
    sql: "SELECT content_version,
                 CASE WHEN json_valid(canonical_facts_json, 1) THEN json_type(canonical_facts_json) END,
                 canonical_facts_json -> '$.campusLocation', canonical_facts_json -> '$.campusName'
          FROM catalog_occurrences WHERE target_id = ?1 ORDER BY section_index, occurrence_key",
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BeginOpenPullAttemptCommand, BeginRefreshAttemptCommand, CatalogDeliveryRewrite,
        CatalogRefreshCommand, CatalogSnapshot, DiscoveredCampus, DiscoveredTerm,
        DiscoveryRefreshCommand, DiscoverySnapshot, DiscoverySourceKind, DiscoverySourceVersion,
        EmptySnapshotDecision, FinishOpenPullSuccessCommand, InitialEmptyProof, OpenCacheStatus,
        OpenHttpAuditMetadata, OpenRequestLane, ProvenanceEntityKind, RefreshStatus,
        SectionDeliveryRewrite, StorageTransactionState, StoredCourseGroup, StoredCourseVariant,
        StoredOccurrence, StoredProvenance, StoredSection, catalog_content_sha256_v1,
    };
    use bcsp_contracts::{SystemTraceIdSource, TraceId, TraceIdSource};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    const START: &str = "2026-07-14T12:00:00Z";
    const END: &str = "2026-07-14T12:00:01Z";
    const COURSE: &str = "CS:198:111";
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn scope() -> TermCampusKey {
        TermCampusKey::try_new("92026", "NB").unwrap()
    }

    fn snapshot(target: &TermCampusKey, course: &str, word: &str) -> CatalogSnapshot {
        let hash = crate::migration::sha256_hex(word.as_bytes());
        let group = group_key(target, course).unwrap();
        let variant = CourseVariantKey::try_new(group.clone(), &format!("v1:{hash}")).unwrap();
        let section = section_key(target, "12345").unwrap();
        let group_entity = format!("{}/{}/{}", target.term(), target.campus(), course);
        let provenance = [
            (ProvenanceEntityKind::CourseGroup, group_entity.clone()),
            (
                ProvenanceEntityKind::CourseVariant,
                format!("{group_entity}/v1:{hash}"),
            ),
            (ProvenanceEntityKind::Section, section.to_string()),
            (
                ProvenanceEntityKind::Occurrence,
                format!("{section}/meeting.0"),
            ),
        ]
        .into_iter()
        .map(|(entity_kind, entity_key)| StoredProvenance {
            entity_kind,
            entity_key,
            field_name: "canonicalFacts".into(),
            source_sha256: DIGEST.into(),
            source_ordinal: 0,
            detail: json!({"source": "catalog"}),
        })
        .collect();
        CatalogSnapshot {
            course_groups: vec![StoredCourseGroup {
                key: group,
                canonical_facts: json!({}),
            }],
            course_variants: vec![StoredCourseVariant {
                key: variant.clone(),
                subject_code: Some("198".into()),
                course_number: Some("111".into()),
                title: Some(word.into()),
                description: None,
                credits_summary: None,
                supplement: None,
                search_document: format!("{course} {word} café"),
                canonical_sha256: hash,
                raw_multiplicity: 1,
                canonical_facts: json!({
                    "subject": "198", "subjectDescription": word, "courseNumber": "111", "level": "U",
                    "coreCodes": [{"code": "QQ"}], "unitNotes": "other facts"
                }),
            }],
            sections: vec![StoredSection {
                key: section.clone(),
                variant_key: variant,
                section_number: None,
                catalog_status: None,
                section_course_type: None,
                delivery_modality: "UNKNOWN".into(),
                synchronicity: "SYNC".into(),
                canonical_sha256: DIGEST.into(),
                canonical_facts: json!({
                    "examCode": null, "examCodeText": "A", "instructors": [{"name":"Lee"}], "number": "01"
                }),
            }],
            occurrences: vec![StoredOccurrence {
                section_key: section,
                occurrence_key: "meeting.0".into(),
                ordinal: 0,
                weekday: Some("M".into()),
                start_minute: Some(540),
                end_minute: Some(600),
                time_knowledge: "KNOWN".into(),
                requiredness: "REQUIRED".into(),
                occurrence_kind: "SCHEDULED".into(),
                modality: "UNKNOWN".into(),
                synchronicity: "SYNC".into(),
                evidence: "NONE".into(),
                normalization_reason: "SCHEDULED".into(),
                location: None,
                building: None,
                room: None,
                raw_sha256: DIGEST.into(),
                canonical_facts: json!({"campusName":"Busch", "room":"101"}),
            }],
            provenance,
        }
    }

    fn refresh_command(target: &TermCampusKey, snapshot: CatalogSnapshot) -> CatalogRefreshCommand {
        CatalogRefreshCommand {
            observation_id: SystemTraceIdSource.next_trace_id(),
            target: target.clone(),
            started_at: START.into(),
            completed_at: END.into(),
            source_content_sha256: DIGEST.into(),
            semantic_content_sha256: catalog_content_sha256_v1(target, &snapshot).unwrap(),
            source_bytes: 100,
            raw_payload: None,
            snapshot,
        }
    }

    fn publish(
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        snapshot: CatalogSnapshot,
    ) {
        let decision = if snapshot.is_empty() {
            EmptySnapshotDecision::AcceptInitialSelectorConfirmedEmpty(
                InitialEmptyProof::CurrentSelectorMembership,
            )
        } else {
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty
        };
        let command = refresh_command(target, snapshot);
        storage.apply_catalog_refresh(command, decision, 3).unwrap();
    }

    fn publish_discovery(storage: &mut OperationalStorage, target: &TermCampusKey) {
        let source_id = format!("selector:{DIGEST}");
        storage
            .apply_discovery_refresh(DiscoveryRefreshCommand {
                observation_id: SystemTraceIdSource.next_trace_id(),
                started_at: START.into(),
                completed_at: END.into(),
                snapshot: DiscoverySnapshot {
                    sources: vec![DiscoverySourceVersion {
                        source_version_id: source_id.clone(),
                        source_kind: DiscoverySourceKind::Selector,
                        source_identity: "RUTGERS_SELECTOR".into(),
                        content_sha256: DIGEST.into(),
                        canonical_facts: json!({}),
                        observed_at: START.into(),
                    }],
                    terms: vec![DiscoveredTerm {
                        term_id: target.term().clone(),
                        year: Some(2026),
                        term_code: Some("9".into()),
                        display_name: Some("Fall".into()),
                        published: Some(true),
                        canonical_facts: json!({}),
                        source_version_id: source_id.clone(),
                    }],
                    campuses: vec![DiscoveredCampus {
                        target: target.clone(),
                        display_name: Some("New Brunswick".into()),
                        category: None,
                        enabled: Some(true),
                        canonical_facts: json!({}),
                        source_version_id: source_id,
                    }],
                    subjects: vec![],
                },
            })
            .unwrap();
    }

    fn publish_open(storage: &mut OperationalStorage, target: &TermCampusKey) -> TraceId {
        let attempt_id = SystemTraceIdSource.next_trace_id();
        storage
            .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
                attempt_id,
                run_id: SystemTraceIdSource.next_trace_id(),
                target: target.clone(),
                captured_catalog_content_version: 1,
                rutgers_day: "2026-07-14".into(),
                started_at: START.into(),
                lane: OpenRequestLane::General,
                requested_interval_seconds: Some(30),
                effective_interval_seconds: Some(30),
                schedule_lag_ms: None,
            })
            .unwrap();
        storage
            .finish_open_pull_success(FinishOpenPullSuccessCommand {
                attempt_id,
                completed_at: END.into(),
                open_sections: vec![section_key(target, "12345").unwrap()],
                source_value_count: 1,
                watched_sections: vec![],
                gate_hold: false,
                gate_catalog_set_identity: None,
                http: OpenHttpAuditMetadata {
                    http_status: Some(200),
                    cache_status: Some(OpenCacheStatus::Miss),
                    decoded_bytes: Some(9),
                    decoded_body_sha256: Some(DIGEST.into()),
                    content_type: Some("application/json".into()),
                    ..Default::default()
                },
            })
            .unwrap();
        attempt_id
    }

    fn seeded() -> (OperationalStorage, TermCampusKey) {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        publish(&mut storage, &target, snapshot(&target, COURSE, "Alpha"));
        (storage, target)
    }

    fn verify(storage: &mut OperationalStorage, target: &TermCampusKey) -> StorageResult<()> {
        storage.with_catalog_read(|read| read.verify_publication(target, &read.state(target)?))
    }

    fn corrupt(storage: &OperationalStorage, sql: &str) {
        storage
            .connection
            .execute_batch("PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON")
            .unwrap();
        storage
            .connection
            .execute_batch(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert!(storage.connection.changes() > 0, "{sql}");
        storage
            .connection
            .execute_batch("PRAGMA ignore_check_constraints = OFF; PRAGMA foreign_keys = ON")
            .unwrap();
    }

    #[test]
    fn wal_snapshot_is_pinned_before_the_first_callback_read() {
        let dir = TempDir::new().unwrap();
        let mut writer = OperationalStorage::open(dir.path().join("catalog.sqlite")).unwrap();
        let mut reader = writer.open_prepared_snapshot_reader().unwrap().unwrap();
        let target = scope();
        publish(&mut writer, &target, snapshot(&target, COURSE, "Alpha"));
        let before = writer.published_discovery_snapshot().unwrap();
        reader
            .with_catalog_read(|read| -> StorageResult<()> {
                publish(&mut writer, &target, snapshot(&target, COURSE, "Beta"));
                publish_discovery(&mut writer, &target);
                assert_eq!(read.discovery()?, before);
                let state = read.state(&target)?;
                assert_eq!(state.complete.catalog_content_version, 1);
                read.verify_publication(&target, &state)?;
                assert!(read.keyword_exists(&target, 1, "alpha")?);
                assert!(!read.keyword_exists(&target, 1, "beta")?);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            reader.transaction_state().unwrap(),
            StorageTransactionState::None
        );
        let after = writer.published_discovery_snapshot().unwrap();
        assert_ne!(before, after);
        let result = reader.with_catalog_read(|read| -> StorageResult<()> {
            assert_eq!(read.discovery()?, after);
            assert_eq!(read.state(&target)?.complete.catalog_content_version, 2);
            assert!(read.keyword_exists(&target, 2, "beta")?);
            Err(StorageError::InjectedFault("callback"))
        });
        assert!(matches!(
            result,
            Err(StorageError::InjectedFault("callback"))
        ));
        assert_eq!(
            reader.transaction_state().unwrap(),
            StorageTransactionState::None
        );
        assert!(
            reader
                .with_catalog_read(|read| read.keyword_exists(&target, 2, COURSE))
                .unwrap()
        );
    }

    #[test]
    fn verification_checks_supplied_state_against_the_pinned_publication() {
        let (mut storage, target) = seeded();
        let known = storage
            .with_catalog_read(|read| read.state(&target))
            .unwrap();
        let other = TermCampusKey::try_new("92026", "CM").unwrap();
        storage
            .with_catalog_read(|read| -> StorageResult<()> {
                let mut state = known.clone();
                state.complete.target = other.clone();
                assert!(matches!(
                    read.verify_publication(&target, &state),
                    Err(StorageError::InvalidCommand { .. })
                ));
                let mut state = known.clone();
                state.catalog.as_mut().unwrap().target = other;
                assert!(matches!(
                    read.verify_publication(&target, &state),
                    Err(StorageError::InvalidCommand { .. })
                ));
                let mut state = known.clone();
                state.complete.catalog_content_version += 1;
                assert!(matches!(
                    read.verify_publication(&target, &state),
                    Err(StorageError::InconsistentPublishedVersion {
                        entity_kind: "catalog target"
                    })
                ));
                let mut state = known.clone();
                state.catalog.as_mut().unwrap().last_published = None;
                assert!(matches!(
                    read.verify_publication(&target, &state),
                    Err(StorageError::MissingPublishedObservation {
                        scope: "catalog publication"
                    })
                ));
                let mut state = known.clone();
                state
                    .catalog
                    .as_mut()
                    .unwrap()
                    .last_published
                    .as_mut()
                    .unwrap()
                    .resulting_content_version = None;
                assert!(matches!(
                    read.verify_publication(&target, &state),
                    Err(StorageError::InconsistentPublishedVersion {
                        entity_kind: "publication observation"
                    })
                ));

                let changes: &[fn(&mut TargetState)] = &[
                    |s| s.accepted_semantic_sha256 = Some("b".repeat(64)),
                    |s| s.counts.sections += 1,
                    |s| s.last_published_observation_id = Some(SystemTraceIdSource.next_trace_id()),
                    |s| {
                        s.last_published.as_mut().unwrap().observation_id =
                            SystemTraceIdSource.next_trace_id()
                    },
                    |s| {
                        s.last_published.as_mut().unwrap().source_content_sha256 =
                            Some("b".repeat(64))
                    },
                    |s| s.last_published.as_mut().unwrap().semantic_sha256 = Some("c".repeat(64)),
                    |s| s.last_published.as_mut().unwrap().status = RefreshStatus::Failed,
                    |s| s.last_published.as_mut().unwrap().completed_at = None,
                ];
                for change in changes {
                    let mut state = known.clone();
                    change(state.catalog.as_mut().unwrap());
                    assert!(matches!(
                        read.verify_publication(&target, &state),
                        Err(StorageError::InvalidStoredProjection { .. })
                    ));
                }
                Ok(())
            })
            .unwrap();
        publish(&mut storage, &target, snapshot(&target, COURSE, "Alpha"));
        assert!(matches!(
            storage.with_catalog_read(|read| read.verify_publication(&target, &known)),
            Err(StorageError::InvalidStoredProjection { .. })
        ));
        publish(&mut storage, &target, snapshot(&target, COURSE, "Beta"));
        assert!(matches!(
            storage.with_catalog_read(|read| read.verify_publication(&target, &known)),
            Err(StorageError::CatalogContentVersionMismatch {
                requested: 1,
                current: 2
            })
        ));
        corrupt(
            &storage,
            "UPDATE catalog_targets SET current_content_version = 0",
        );
        assert!(matches!(
            storage.with_catalog_read(|read| read.verify_publication(&target, &known)),
            Err(StorageError::CatalogTargetNotPublished)
        ));
        corrupt(&storage, "DELETE FROM catalog_targets");
        assert!(matches!(
            storage.with_catalog_read(|read| read.verify_publication(&target, &known)),
            Err(StorageError::CatalogTargetNotPublished)
        ));
    }

    fn verify_after_state_change(
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        previous: &CatalogReadState,
    ) -> CatalogReadState {
        storage
            .with_catalog_read(|read| -> StorageResult<_> {
                let current = read.state(target)?;
                assert_eq!(
                    previous.complete.catalog_content_version,
                    current.complete.catalog_content_version
                );
                read.verify_publication(target, &current)?;
                let result = read.verify_publication(target, previous);
                assert!(
                    matches!(
                        result,
                        Err(StorageError::InvalidStoredProjection {
                            table: "catalog_targets",
                            field: "publication metadata",
                            reason: "differs from the pinned publication",
                        })
                    ),
                    "{result:?}"
                );
                Ok(current)
            })
            .unwrap()
    }

    #[test]
    fn delivery_rewrite_invalidates_the_previous_read_state() {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        storage
            .apply_catalog_refresh(
                refresh_command(&target, snapshot(&target, COURSE, "Alpha")),
                EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                2,
            )
            .unwrap();
        let before = storage
            .with_catalog_read(|read| read.state(&target))
            .unwrap();
        assert_eq!(before.derivation_version, Some(2));
        let report = storage
            .rewrite_catalog_delivery(
                &target,
                &CatalogDeliveryRewrite {
                    derivation_version: 3,
                    stamped_at: END.into(),
                    sections: vec![SectionDeliveryRewrite {
                        key: section_key(&target, "12345").unwrap(),
                        delivery_modality: "ONLINE".into(),
                        synchronicity: "SYNC".into(),
                    }],
                    occurrences: vec![],
                },
            )
            .unwrap();
        assert_eq!(report.sections_rewritten, 1);
        let current = verify_after_state_change(&mut storage, &target, &before);
        assert_eq!(current.derivation_version, Some(3));
        assert_eq!(current.catalog, before.catalog);
        assert_eq!(current.complete, before.complete);
    }

    #[test]
    fn starting_a_catalog_attempt_invalidates_the_previous_read_state() {
        let (mut storage, target) = seeded();
        let before = storage
            .with_catalog_read(|read| read.state(&target))
            .unwrap();
        storage
            .begin_refresh_attempt(&BeginRefreshAttemptCommand {
                target: target.clone(),
                observation_id: SystemTraceIdSource.next_trace_id(),
                started_at: END.into(),
                source_content_sha256: None,
                source_bytes: None,
            })
            .unwrap();
        let current = verify_after_state_change(&mut storage, &target, &before);
        assert_eq!(current.derivation_version, before.derivation_version);
        assert_eq!(current.complete, before.complete);
        let previous = before.catalog.unwrap();
        let latest = current.catalog.unwrap();
        assert_eq!(
            latest.last_attempt_sequence,
            previous.last_attempt_sequence + 1
        );
        assert_eq!(latest.last_published, previous.last_published);
    }

    #[test]
    fn publishing_open_invalidates_the_previous_read_state() {
        let (mut storage, target) = seeded();
        let before = storage
            .with_catalog_read(|read| read.state(&target))
            .unwrap();
        assert!(!before.complete.ready);
        let attempt = publish_open(&mut storage, &target);
        let current = verify_after_state_change(&mut storage, &target, &before);
        assert!(current.complete.ready);
        assert_eq!(current.complete.open_lkg_attempt_id, Some(attempt));
        assert_eq!(current.catalog, before.catalog);
        assert_eq!(current.derivation_version, before.derivation_version);
    }

    fn errors_from_both_readers(sql: &str) -> [StorageError; 2] {
        let (mut storage, target) = seeded();
        corrupt(&storage, sql);
        [
            verify(&mut storage, &target).unwrap_err(),
            storage.published_catalog_snapshot(&target).unwrap_err(),
        ]
    }

    #[test]
    fn publication_requires_completed_evidence_counts_and_source_digest() {
        for error in errors_from_both_readers(
            "UPDATE catalog_targets SET last_published_observation_id = NULL",
        ) {
            assert!(matches!(
                error,
                StorageError::MissingPublishedObservation {
                    scope: "catalog publication"
                }
            ));
        }
        for update in [
            "status = 'FAILED'",
            "completed_at = NULL",
            "semantic_sha256 = 'invalid'",
            "source_content_sha256 = 'invalid'",
        ] {
            for error in errors_from_both_readers(&format!(
                "UPDATE catalog_refresh_observations SET {update}"
            )) {
                assert!(
                    matches!(error, StorageError::InvalidStoredProjection { .. }),
                    "{update}: {error:?}"
                );
            }
        }
        for (update, expected_field) in [
            ("source_content_sha256 = NULL", "source_content_sha256"),
            ("section_count = 2", "entity counts"),
            ("error_stage = 'SCHEMA'", "failure metadata"),
            ("error_code = 'SCHEMA_ERROR'", "failure metadata"),
        ] {
            let (mut storage, target) = seeded();
            corrupt(
                &storage,
                &format!("UPDATE catalog_refresh_observations SET {update}"),
            );
            assert!(matches!(verify(&mut storage, &target),
                Err(StorageError::InvalidStoredProjection { table: "catalog_refresh_observations", field, .. }) if field == expected_field));
        }
    }

    #[test]
    fn counts_and_canonical_hash_match_the_full_snapshot_integrity_checks() {
        let count = "UPDATE catalog_targets SET section_count = 2;
                     UPDATE catalog_refresh_observations SET section_count = 2";
        let extra_group = "INSERT INTO catalog_course_groups (target_id, course_string, content_version, canonical_facts_json)
                           SELECT target_id, 'AA:100:100', content_version, '{}' FROM catalog_course_groups;
                           UPDATE catalog_targets SET group_count = 2;
                           UPDATE catalog_refresh_observations SET group_count = 2";
        for (sql, field) in [
            (count, "entity counts"),
            (
                "UPDATE catalog_course_variants SET canonical_sha256 = lower(hex(zeroblob(32)))",
                "accepted_semantic_hash",
            ),
            (
                "UPDATE catalog_sections SET canonical_sha256 = lower(hex(zeroblob(32)))",
                "accepted_semantic_hash",
            ),
            (
                "UPDATE catalog_targets SET accepted_semantic_hash = NULL",
                "accepted_semantic_hash",
            ),
            (
                "UPDATE catalog_targets SET accepted_semantic_hash = 'invalid'",
                "accepted_semantic_hash",
            ),
            (extra_group, "accepted_semantic_hash"),
        ] {
            for error in errors_from_both_readers(sql) {
                assert!(
                    matches!(error, StorageError::InvalidStoredProjection { table: "catalog_targets", field: f, .. } if f == field),
                    "{sql}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn reassigning_a_section_to_another_owned_variant_changes_the_canonical_hash() {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        publish(&mut storage, &target, two_courses(&target));
        verify(&mut storage, &target).unwrap();
        corrupt(&storage,
            "UPDATE catalog_sections SET (course_string, fingerprint) = (
                 SELECT course_string, fingerprint FROM catalog_course_variants WHERE course_string = 'AA:101:100'
             ) WHERE course_string = 'CS:198:111'");
        for error in [
            verify(&mut storage, &target).unwrap_err(),
            storage.published_catalog_snapshot(&target).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                StorageError::InvalidStoredProjection {
                    table: "catalog_targets",
                    field: "accepted_semantic_hash",
                    reason: "does not match published serving rows",
                }
            ));
        }
    }

    #[test]
    fn each_serving_table_requires_the_published_row_version() {
        for (table, entity) in [
            ("catalog_course_groups", "course group"),
            ("catalog_course_variants", "course variant"),
            ("catalog_sections", "section"),
            ("catalog_occurrences", "occurrence"),
            ("catalog_provenance", "provenance"),
        ] {
            for error in
                errors_from_both_readers(&format!("UPDATE {table} SET content_version = 2"))
            {
                assert!(
                    matches!(error, StorageError::InconsistentPublishedVersion { entity_kind } if entity_kind == entity),
                    "{table}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn each_serving_child_and_provenance_kind_requires_its_owner() {
        for (sql, entity) in [
            (
                "UPDATE catalog_course_variants SET course_string = 'XX:198:101'",
                "course variant",
            ),
            (
                "UPDATE catalog_sections SET course_string = 'XX:198:101'",
                "section",
            ),
            (
                "UPDATE catalog_occurrences SET section_index = '54321'",
                "occurrence",
            ),
            (
                "UPDATE catalog_provenance SET entity_key = 'missing' WHERE entity_kind = 'COURSE_GROUP'",
                "provenance",
            ),
            (
                "UPDATE catalog_provenance SET entity_key = 'missing' WHERE entity_kind = 'COURSE_VARIANT'",
                "provenance",
            ),
            (
                "UPDATE catalog_provenance SET entity_key = 'missing' WHERE entity_kind = 'SECTION'",
                "provenance",
            ),
            (
                "UPDATE catalog_provenance SET entity_key = 'missing' WHERE entity_kind = 'OCCURRENCE'",
                "provenance",
            ),
        ] {
            for error in errors_from_both_readers(sql) {
                assert!(
                    matches!(error, StorageError::OrphanedStoredEntity { entity_kind } if entity_kind == entity),
                    "{sql}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_stored_keys_are_rejected_by_the_narrow_and_full_readers() {
        for sql in [
            "UPDATE catalog_course_groups SET course_string = 'bad/id'",
            "UPDATE catalog_course_variants SET fingerprint = 'bad'",
            "UPDATE catalog_sections SET section_index = '1'",
            "UPDATE catalog_occurrences SET section_index = '1'",
        ] {
            for error in errors_from_both_readers(sql) {
                assert!(
                    matches!(error, StorageError::Identity(_)),
                    "{sql}: {error:?}"
                );
            }
        }
        let (mut storage, target) = seeded();
        corrupt(
            &storage,
            "UPDATE catalog_course_variants SET course_string = 'bad/id'",
        );
        let result: StorageResult<()> = storage.with_catalog_read(|read| {
            read.visit_discovery_variants(&target, 1, |_, _, _| {
                panic!("invalid variant reached visitor")
            })
        });
        assert!(matches!(result, Err(StorageError::Identity(_))));
    }

    #[test]
    fn wire_values_digests_and_time_projections_match_the_full_reader() {
        for (table, update, field) in [
            (
                "catalog_course_variants",
                "canonical_sha256 = 'bad'",
                "canonical_sha256",
            ),
            (
                "catalog_sections",
                "delivery_modality = 'other'",
                "delivery_modality",
            ),
            (
                "catalog_sections",
                "synchronicity = 'sync'",
                "synchronicity",
            ),
            (
                "catalog_sections",
                "canonical_sha256 = 'bad'",
                "canonical_sha256",
            ),
            (
                "catalog_occurrences",
                "time_knowledge = 'known'",
                "time_knowledge",
            ),
            (
                "catalog_occurrences",
                "requiredness = 'required'",
                "requiredness",
            ),
            (
                "catalog_occurrences",
                "occurrence_kind = 'scheduled'",
                "occurrence_kind",
            ),
            ("catalog_occurrences", "modality = 'other'", "modality"),
            (
                "catalog_occurrences",
                "synchronicity = 'sync'",
                "synchronicity",
            ),
            ("catalog_occurrences", "evidence = 'none'", "evidence"),
            (
                "catalog_occurrences",
                "normalization_reason = 'a space'",
                "normalization_reason",
            ),
            ("catalog_occurrences", "raw_sha256 = 'bad'", "raw_sha256"),
            ("catalog_occurrences", "end_minute = 65536", "end_minute"),
            ("catalog_occurrences", "start_minute = -1", "start_minute"),
            (
                "catalog_occurrences",
                "end_minute = 1441",
                "time projection",
            ),
            (
                "catalog_occurrences",
                "start_minute = end_minute",
                "time projection",
            ),
            (
                "catalog_occurrences",
                "end_minute = NULL",
                "time projection",
            ),
            (
                "catalog_occurrences",
                "time_knowledge = 'MISSING'",
                "time projection",
            ),
            (
                "catalog_provenance",
                "source_sha256 = 'bad'",
                "source_sha256",
            ),
            (
                "catalog_provenance",
                "entity_kind = 'UNKNOWN' WHERE entity_kind = 'SECTION'",
                "entity_kind",
            ),
        ] {
            for error in errors_from_both_readers(&format!("UPDATE {table} SET {update}")) {
                assert!(
                    matches!(error, StorageError::InvalidStoredProjection { table: t, field: f, .. } if t == table && f == field),
                    "{table}.{field}: {error:?}"
                );
            }
        }
        for sql in [
            "UPDATE catalog_course_variants SET raw_multiplicity = 4294967296",
            "UPDATE catalog_occurrences SET ordinal = 4294967296",
            "UPDATE catalog_provenance SET source_ordinal = 4294967296",
        ] {
            for error in errors_from_both_readers(sql) {
                assert!(
                    matches!(error, StorageError::StoredIntegerOutOfRange),
                    "{sql}: {error:?}"
                );
            }
        }
    }

    fn two_courses(target: &TermCampusKey) -> CatalogSnapshot {
        let mut courses = snapshot(target, COURSE, "Alpha");
        let mut other = snapshot(target, "AA:101:100", "Beta");
        let section = section_key(target, "01234").unwrap();
        other.sections[0].key = section.clone();
        other.occurrences[0].section_key = section;
        other.course_variants[0].subject_code = None;
        other.course_variants[0].canonical_facts["subject"] = Value::Null;
        courses.course_groups.extend(other.course_groups);
        courses.course_variants.extend(other.course_variants);
        courses.sections.extend(other.sections);
        courses.occurrences.extend(other.occurrences);
        courses
    }

    fn present_fields(facts: &Value, keys: &[&str]) -> Value {
        Value::Object(
            keys.iter()
                .filter_map(|&k| facts.get(k).map(|v| (k.into(), v.clone())))
                .collect(),
        )
    }

    #[test]
    fn dictionary_rows_match_cold_projection() {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        publish(&mut storage, &target, two_courses(&target));
        let published = storage
            .published_catalog_snapshot(&target)
            .unwrap()
            .unwrap();
        let expected: Vec<_> = published
            .snapshot
            .course_variants
            .iter()
            .map(|v| {
                (
                    v.key.clone(),
                    v.subject_code.clone(),
                    present_fields(
                        &v.canonical_facts,
                        &["subject", "subjectDescription", "coreCodes"],
                    ),
                )
            })
            .collect();
        assert_eq!(expected.len(), 2);
        storage
            .with_catalog_read(|read| -> StorageResult<()> {
                read.verify_publication(&target, &read.state(&target)?)?;
                let mut actual = Vec::new();
                read.visit_discovery_variants(
                    &target,
                    published.content_version,
                    |key, code, facts| {
                        assert_eq!(code, facts.get("subject").and_then(Value::as_str));
                        actual.push((key.clone(), code.map(str::to_owned), facts.clone()));
                        Ok::<_, StorageError>(())
                    },
                )?;
                assert_eq!(actual, expected);
                Ok(())
            })
            .unwrap();
    }

    const VISITORS: [(Option<CatalogFactKind>, &str, &str); 4] = [
        (None, "catalog_course_variants", "course variant"),
        (
            Some(CatalogFactKind::Variant),
            "catalog_course_variants",
            "course variant",
        ),
        (
            Some(CatalogFactKind::Section),
            "catalog_sections",
            "section",
        ),
        (
            Some(CatalogFactKind::Occurrence),
            "catalog_occurrences",
            "occurrence",
        ),
    ];

    fn visit_facts<E: From<StorageError>>(
        read: &CatalogRead<'_>,
        target: &TermCampusKey,
        version: u64,
        kind: Option<CatalogFactKind>,
        mut visit: impl FnMut(&Value) -> Result<(), E>,
    ) -> Result<(), E> {
        match kind {
            None => read.visit_discovery_variants(target, version, |_, _, facts| visit(facts)),
            Some(kind) => read.visit_filter_facts(target, version, kind, visit),
        }
    }

    #[test]
    fn thin_validation_matches_prepared_values() {
        let (mut storage, target) = seeded();
        let cases = [
            None,
            Some(Value::Null),
            Some(json!("198")),
            Some(json!([{"code": "QQ"}])),
            Some(json!({"name": "Lee"})),
            Some(json!({"$malformed": {"jsonType": "NUMBER", "canonicalSha256": DIGEST}})),
        ];
        let fields = [
            "subject",
            "subjectDescription",
            "courseNumber",
            "level",
            "coreCodes",
            "instructors",
            "examCode",
            "examCodeText",
            "campusLocation",
            "campusName",
        ];
        for round in 0..cases.len() {
            let mut facts = json!({"unused": "other facts"});
            for (i, field) in fields.iter().enumerate() {
                if let Some(value) = &cases[(round + i) % cases.len()] {
                    facts[field] = value.clone();
                }
            }
            for table in [
                "catalog_course_variants",
                "catalog_sections",
                "catalog_occurrences",
            ] {
                storage
                    .connection
                    .execute(
                        &format!("UPDATE {table} SET canonical_facts_json = ?1"),
                        [facts.to_string()],
                    )
                    .unwrap();
            }
            let cold = storage
                .published_catalog_snapshot(&target)
                .unwrap()
                .unwrap()
                .snapshot;
            let expected = [
                present_fields(
                    &cold.course_variants[0].canonical_facts,
                    &["subject", "subjectDescription", "coreCodes"],
                ),
                present_fields(&cold.course_variants[0].canonical_facts, &fields[..5]),
                present_fields(&cold.sections[0].canonical_facts, &fields[5..8]),
                present_fields(&cold.occurrences[0].canonical_facts, &fields[8..]),
            ];
            storage
                .with_catalog_read(|read| -> StorageResult<()> {
                    for ((kind, _, _), expected) in VISITORS.into_iter().zip(expected) {
                        let mut count = 0;
                        visit_facts(read, &target, 1, kind, |value| {
                            assert_eq!(value, &expected, "{kind:?}, round {round}");
                            count += 1;
                            Ok::<_, StorageError>(())
                        })?;
                        assert_eq!(count, 1);
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn facts_require_published_versions_and_object_roots() {
        let absent = TermCampusKey::try_new("92026", "CM").unwrap();
        for (kind, table, entity) in VISITORS {
            let (mut storage, target) = seeded();
            let scan = |storage: &mut OperationalStorage,
                        target: &TermCampusKey,
                        version|
             -> StorageResult<()> {
                storage.with_catalog_read(|read| {
                    visit_facts(read, target, version, kind, |_| panic!("unexpected row"))
                })
            };
            assert!(matches!(
                scan(&mut storage, &target, 0),
                Err(StorageError::InvalidCommand {
                    field: "content_version",
                    ..
                })
            ));
            assert!(matches!(
                scan(&mut storage, &absent, 1),
                Err(StorageError::CatalogTargetNotPublished)
            ));
            assert!(matches!(
                scan(&mut storage, &target, 5),
                Err(StorageError::CatalogContentVersionMismatch {
                    requested: 5,
                    current: 1
                })
            ));
            for non_object in ["[]", "null", "7", "\"text\""] {
                storage
                    .connection
                    .execute(
                        &format!("UPDATE {table} SET canonical_facts_json = ?1"),
                        [non_object],
                    )
                    .unwrap();
                assert!(matches!(scan(&mut storage, &target, 1),
                    Err(StorageError::InvalidStoredProjection { table: actual, field: "canonical_facts_json", reason: "must be a JSON object" }) if actual == table));
            }
            corrupt(
                &storage,
                &format!("UPDATE {table} SET content_version = 3, canonical_facts_json = '{{}}'"),
            );
            assert!(matches!(scan(&mut storage, &target, 1),
                Err(StorageError::InconsistentPublishedVersion { entity_kind }) if entity_kind == entity));
            corrupt(
                &storage,
                "UPDATE catalog_targets SET current_content_version = 0",
            );
            assert!(matches!(
                scan(&mut storage, &target, 1),
                Err(StorageError::CatalogTargetNotPublished)
            ));
        }
    }

    #[test]
    fn fact_visitors_reject_objects_with_a_trailing_comma() {
        for (kind, table, _) in VISITORS {
            let (mut storage, target) = seeded();
            corrupt(
                &storage,
                &format!(r#"UPDATE {table} SET canonical_facts_json = '{{"subject":"198",}}'"#),
            );
            assert!(matches!(
                storage.published_catalog_snapshot(&target),
                Err(StorageError::Json(_))
            ));
            let result: StorageResult<()> = storage.with_catalog_read(|read| {
                visit_facts(read, &target, 1, kind, |_| {
                    panic!("invalid JSON reached {kind:?} visitor")
                })
            });
            assert!(
                matches!(result, Err(StorageError::InvalidStoredProjection {
                table: actual, field: "canonical_facts_json", ..
            }) if actual == table),
                "{result:?}"
            );
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum VisitError {
        #[error(transparent)]
        Storage(#[from] StorageError),
        #[error("visitor stopped")]
        Stopped,
    }

    #[test]
    fn visitor_error_precedes_decoding_the_next_row_and_releases_the_transaction() {
        let target = scope();
        for (kind, table, _) in VISITORS {
            let mut storage = OperationalStorage::open_in_memory().unwrap();
            publish(&mut storage, &target, two_courses(&target));
            let last = if table == "catalog_course_variants" {
                "course_string = 'CS:198:111'"
            } else {
                "section_index = '12345'"
            };
            corrupt(
                &storage,
                &format!("UPDATE {table} SET canonical_facts_json = '{{' WHERE {last}"),
            );
            let mut calls = 0;
            let result = storage.with_catalog_read(|read| {
                visit_facts(read, &target, 1, kind, |_| {
                    calls += 1;
                    Err(VisitError::Stopped)
                })
            });
            assert!(
                matches!(result, Err(VisitError::Stopped)),
                "{kind:?}: {result:?}"
            );
            assert_eq!(calls, 1);
            assert_eq!(
                storage.transaction_state().unwrap(),
                StorageTransactionState::None
            );
            let scan = storage.with_catalog_read(|read| {
                visit_facts(read, &target, 1, kind, |_| Ok::<_, VisitError>(()))
            });
            assert!(matches!(
                scan,
                Err(VisitError::Storage(StorageError::Sqlite(_)))
            ));
            assert_eq!(
                storage.transaction_state().unwrap(),
                StorageTransactionState::None
            );
        }
    }

    #[test]
    fn keyword_probes_match_exact_scoped_tokens_and_group_identifiers() {
        let (mut storage, target) = seeded();
        let other = TermCampusKey::try_new("92026", "CM").unwrap();
        let absent = TermCampusKey::try_new("12027", "NB").unwrap();
        publish(
            &mut storage,
            &other,
            snapshot(&other, "AB:010:100", "Distinct ΑΛΦΑ"),
        );
        assert!(
            !storage
                .published_course_fts_term_exists(&target, 1, COURSE)
                .unwrap()
        );
        storage
            .with_catalog_read(|read| -> StorageResult<()> {
                for word in ["alpha", "ALPHA", "cafe", "cs:198:111", COURSE] {
                    assert!(read.keyword_exists(&target, 1, word)?, "{word}");
                }
                for word in ["alph", "alpha cafe", "Distinct", "AB:010:100"] {
                    assert!(!read.keyword_exists(&target, 1, word)?, "{word}");
                }
                assert!(read.keyword_exists(&other, 1, "distinct")?);
                assert!(read.keyword_exists(&other, 1, "αλφα")?);
                assert!(!read.keyword_exists(&other, 1, "ΑΛΦΑ")?);
                assert!(read.keyword_exists(&other, 1, "ab:010:100")?);
                for (version, word) in [(0, "alpha"), (1, "")] {
                    assert!(matches!(
                        read.keyword_exists(&target, version, word),
                        Err(StorageError::InvalidCommand {
                            field: "dynamic_filter_validation",
                            ..
                        })
                    ));
                }
                assert!(matches!(
                    read.keyword_exists(&absent, 1, "alpha"),
                    Err(StorageError::CatalogTargetNotPublished)
                ));
                Ok(())
            })
            .unwrap();
        publish(
            &mut storage,
            &target,
            snapshot(&target, "XX:020:200", "Replacement"),
        );
        storage.connection.execute(
            "INSERT INTO catalog_course_fts(target_id, content_version, course_string, fingerprint, document)
             VALUES (?1, 1, 'old', 'old', 'alpha')", [target_id(&target)],
        ).unwrap();
        storage.connection.execute(
            "INSERT INTO catalog_course_groups(target_id, content_version, course_string, canonical_facts_json)
             VALUES (?1, 1, ?2, '{}')", params![target_id(&target), COURSE],
        ).unwrap();
        storage
            .with_catalog_read(|read| -> StorageResult<()> {
                assert!(matches!(
                    read.keyword_exists(&target, 1, "alpha"),
                    Err(StorageError::CatalogContentVersionMismatch {
                        requested: 1,
                        current: 2
                    })
                ));
                assert!(!read.keyword_exists(&target, 2, "alpha")?);
                assert!(!read.keyword_exists(&target, 2, COURSE)?);
                assert!(read.keyword_exists(&target, 2, "replacement")?);
                assert!(read.keyword_exists(&target, 2, "xx:020:200")?);
                Ok(())
            })
            .unwrap();
        corrupt(
            &storage,
            "UPDATE catalog_targets SET current_content_version = 0",
        );
        assert!(matches!(
            storage.with_catalog_read(|read| read.keyword_exists(&target, 2, COURSE)),
            Err(StorageError::CatalogTargetNotPublished)
        ));
    }

    #[test]
    fn missing_keyword_seeks_the_fts_vocabulary() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        let mut catalog = snapshot(&target, COURSE, "Alpha");
        catalog.course_variants[0].search_document = (0..10_000)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        publish(&mut storage, &target, catalog);
        assert!(
            storage
                .with_catalog_read(|read| read.keyword_exists(&target, 1, "word5000"))
                .unwrap()
        );

        let steps = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&steps);
        storage
            .connection
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let found = storage
            .with_catalog_read(|read| read.keyword_exists(&target, 1, "word5000x"))
            .unwrap();
        storage
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert!(!found);
        let steps = steps.load(Ordering::Relaxed);
        eprintln!("Missing keyword across 10,000 terms used {steps} SQLite VM steps");
        // A vocabulary scan visits all 10,000 terms even for a miss.
        assert!((1..1_000).contains(&steps), "{steps} SQLite VM steps");
    }

    type ColumnReads = BTreeMap<String, BTreeSet<String>>;

    fn observed_columns(
        storage: &mut OperationalStorage,
        run: impl FnOnce(&mut OperationalStorage),
    ) -> ColumnReads {
        storage.connection.flush_prepared_statement_cache();
        let reads = Arc::new(Mutex::new(ColumnReads::new()));
        let observed = Arc::clone(&reads);
        storage
            .connection
            .authorizer(Some(move |context: AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = context.action
                {
                    observed
                        .lock()
                        .unwrap()
                        .entry(table_name.into())
                        .or_default()
                        .insert(column_name.into());
                }
                Authorization::Allow
            }))
            .unwrap();
        run(storage);
        storage
            .connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        Arc::try_unwrap(reads).unwrap().into_inner().unwrap()
    }

    fn assert_columns(reads: &ColumnReads, table: &str, columns: &[&str]) {
        let expected = columns
            .iter()
            .map(|&c| c.to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(reads.get(table), Some(&expected), "{table}");
    }

    #[test]
    fn sqlite_authorizes_only_variant_projection_columns_for_discovery_rows() {
        let (mut storage, target) = seeded();
        let mut count = 0;
        let reads = observed_columns(&mut storage, |storage| {
            storage
                .with_catalog_read(|read| {
                    read.visit_discovery_variants(&target, 1, |_, _, _| {
                        count += 1;
                        Ok::<_, StorageError>(())
                    })
                })
                .unwrap();
        });
        assert_eq!(count, 1);
        assert_columns(
            &reads,
            "catalog_course_variants",
            &[
                "target_id",
                "course_string",
                "fingerprint",
                "subject_code",
                "content_version",
                "canonical_facts_json",
            ],
        );
        for table in [
            "catalog_course_groups",
            "catalog_sections",
            "catalog_occurrences",
            "catalog_provenance",
        ] {
            assert!(!reads.contains_key(table), "{table}");
        }
    }

    #[test]
    fn sqlite_authorizes_only_serving_metadata_columns_for_publication_verification() {
        let (mut storage, target) = seeded();
        let state = storage
            .with_catalog_read(|read| read.state(&target))
            .unwrap();
        let reads = observed_columns(&mut storage, |storage| {
            storage
                .with_catalog_read(|read| read.verify_publication(&target, &state))
                .unwrap();
        });
        assert_columns(
            &reads,
            "catalog_course_groups",
            &["target_id", "course_string", "content_version"],
        );
        assert_columns(
            &reads,
            "catalog_course_variants",
            &[
                "target_id",
                "course_string",
                "fingerprint",
                "canonical_sha256",
                "raw_multiplicity",
                "content_version",
            ],
        );
        assert_columns(
            &reads,
            "catalog_sections",
            &[
                "target_id",
                "section_index",
                "course_string",
                "fingerprint",
                "delivery_modality",
                "synchronicity",
                "canonical_sha256",
                "content_version",
            ],
        );
        assert_columns(
            &reads,
            "catalog_occurrences",
            &[
                "target_id",
                "section_index",
                "occurrence_key",
                "ordinal",
                "weekday",
                "start_minute",
                "end_minute",
                "time_knowledge",
                "requiredness",
                "occurrence_kind",
                "modality",
                "synchronicity",
                "evidence",
                "normalization_reason",
                "raw_sha256",
                "content_version",
            ],
        );
        assert_columns(
            &reads,
            "catalog_provenance",
            &[
                "target_id",
                "entity_kind",
                "entity_key",
                "field_name",
                "source_sha256",
                "source_ordinal",
                "content_version",
            ],
        );
    }

    fn check_state(
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        derivation: Option<u32>,
        ready: bool,
    ) -> CatalogReadState {
        let state = storage
            .with_catalog_read(|read| read.state(target))
            .unwrap();
        assert_eq!(state.catalog, storage.target_state(target).unwrap());
        assert_eq!(
            state.complete,
            storage.complete_target_snapshot_state(target).unwrap()
        );
        assert_eq!(state.derivation_version, derivation);
        assert_eq!(state.complete.ready, ready);
        state
    }

    #[test]
    fn state_tracks_catalog_derivation_and_matching_open_publication() {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        let target = scope();
        assert!(
            check_state(&mut storage, &target, None, false)
                .catalog
                .is_none()
        );
        assert!(matches!(
            verify(&mut storage, &target),
            Err(StorageError::CatalogTargetNotPublished)
        ));
        storage
            .begin_refresh_attempt(&BeginRefreshAttemptCommand {
                target: target.clone(),
                observation_id: SystemTraceIdSource.next_trace_id(),
                started_at: START.into(),
                source_bytes: None,
                source_content_sha256: None,
            })
            .unwrap();
        assert_eq!(
            check_state(&mut storage, &target, Some(1), false)
                .complete
                .catalog_content_version,
            0
        );
        assert!(matches!(
            verify(&mut storage, &target),
            Err(StorageError::CatalogTargetNotPublished)
        ));
        publish(&mut storage, &target, snapshot(&target, COURSE, "Alpha"));
        check_state(&mut storage, &target, Some(3), false);
        let attempt = publish_open(&mut storage, &target);
        let ready = check_state(&mut storage, &target, Some(3), true);
        assert_eq!(ready.complete.open_lkg_attempt_id, Some(attempt));
        assert_eq!(ready.complete.open_catalog_content_version, 1);
        corrupt(&storage, "DELETE FROM catalog_derivation_state");
        check_state(&mut storage, &target, Some(1), true);
        publish(&mut storage, &target, snapshot(&target, COURSE, "Beta"));
        let newer = check_state(&mut storage, &target, Some(3), false);
        assert_eq!(
            (
                newer.complete.catalog_content_version,
                newer.complete.open_catalog_content_version
            ),
            (2, 1)
        );
    }

    #[test]
    fn invalid_derivation_stamps_fail_closed() {
        let (mut storage, target) = seeded();
        for value in [0_i64, -1, i64::from(u32::MAX) + 1] {
            corrupt(
                &storage,
                &format!("UPDATE catalog_derivation_state SET derivation_version = {value}"),
            );
            assert!(matches!(
                storage.with_catalog_read(|read| read.state(&target)),
                Err(StorageError::InvalidStoredProjection {
                    table: "catalog_derivation_state",
                    field: "derivation_version",
                    ..
                })
            ));
        }
    }

    #[test]
    fn discovery_preserves_published_source_validation() {
        let mut storage = OperationalStorage::open_in_memory().unwrap();
        publish_discovery(&mut storage, &scope());
        let expected = storage.published_discovery_snapshot().unwrap();
        assert_eq!(
            storage.with_catalog_read(|read| read.discovery()).unwrap(),
            expected
        );
        corrupt(&storage, "UPDATE catalog_campuses SET content_version = 2");
        let old = storage.published_discovery_snapshot().unwrap_err();
        let new = storage
            .with_catalog_read(|read| read.discovery())
            .unwrap_err();
        assert!(matches!(
            new,
            StorageError::InconsistentPublishedVersion { .. }
        ));
        assert_eq!(old.to_string(), new.to_string());
    }

    #[test]
    fn verifies_changed_unchanged_and_initial_empty_publications() {
        let (mut storage, target) = seeded();
        let empty = TermCampusKey::try_new("92026", "CM").unwrap();
        publish_discovery(&mut storage, &empty);
        publish(&mut storage, &empty, CatalogSnapshot::default());
        for (scope, status) in [
            (&target, RefreshStatus::AppliedChanged),
            (&empty, RefreshStatus::EmptyValidInitial),
            (&target, RefreshStatus::AppliedUnchanged),
        ] {
            if status == RefreshStatus::AppliedUnchanged {
                publish(&mut storage, scope, snapshot(scope, COURSE, "Alpha"));
            }
            let cold = storage.published_catalog_snapshot(scope).unwrap().unwrap();
            assert_eq!(cold.publication.status, status);
            storage
                .with_catalog_read(|read| -> StorageResult<()> {
                    let state = read.state(scope)?;
                    read.verify_publication(scope, &state)?;
                    let catalog = state.catalog.unwrap();
                    assert_eq!(catalog.current_content_version, cold.content_version);
                    assert_eq!(catalog.counts, cold.snapshot.counts());
                    assert_eq!(catalog.last_published.as_ref(), Some(&cold.publication));
                    Ok(())
                })
                .unwrap();
        }
    }
}
