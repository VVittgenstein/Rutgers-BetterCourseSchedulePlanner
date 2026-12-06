use std::collections::BTreeMap;

use bcsp_contracts::{
    CatalogContentVersion, CatalogCoreCodeDictionaryV1, CatalogCoreCodeOptionV1,
    CatalogFieldKnowledge, CatalogFieldPresence, CatalogProvenanceV1, CatalogSourceKind,
    CatalogSubjectCode, CatalogSubjectProvenanceV1, CatalogSubjectV1, CatalogUnknownReason,
    CourseVariantKey, FilterFieldId, TermCampusKey, course_number_band,
};
use bcsp_rutgers_client::{Presence, RawInstructor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ProjectionError, RefreshObservation, core_codes_knowledge, decode_facts, instructors_knowledge,
    invalid, project_core_code_entries, required_digest, semantic_string_knowledge,
    string_knowledge, to_catalog_refresh_observation_v1, validate_malformed_digest,
    validate_publication_identity,
};

/// Catalog-derived subjects and Core options for one target and publication.
/// Both collections are ordered by code. The dictionary also represents a
/// published target with zero Core options.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetDiscoverySummary {
    pub subjects: Vec<CatalogSubjectV1>,
    pub core_dictionary: CatalogCoreCodeDictionaryV1,
}

/// Collects subject labels and Core descriptions across one target's variants.
/// Selector precedence is applied when the resulting subjects are merged into discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetDiscoveryAccumulator {
    target: TermCampusKey,
    subjects: BTreeMap<CatalogSubjectCode, DescriptionEvidence>,
    core_codes: BTreeMap<String, DescriptionEvidence>,
}

/// Resolved Catalog labels for one target, including subjects also supplied by
/// the selector. Construct the content with [`TargetDiscoveryAccumulator::finish`]
/// and bind it to successive publications of an unchanged version.
///
/// ```compile_fail,E0277
/// use bcsp_catalog::TargetDiscoveryContent;
///
/// fn read_content(json: &str) -> serde_json::Result<TargetDiscoveryContent> {
///     serde_json::from_str(json)
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetDiscoveryContent {
    target: TermCampusKey,
    subjects: BTreeMap<CatalogSubjectCode, CatalogFieldKnowledge<String>>,
    core_codes: BTreeMap<String, CatalogFieldKnowledge<String>>,
}

// Two distinct present descriptions establish a permanent conflict. Each
// subject or Core code needs at most one description string while scanning.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum DescriptionEvidence {
    #[default]
    Absent,
    ExplicitNull,
    Malformed,
    Present(String),
    Conflicting,
}

impl DescriptionEvidence {
    fn observe(&mut self, description: CatalogFieldKnowledge<String>) {
        use CatalogFieldKnowledge::{Known, Unknown};
        use CatalogFieldPresence::{ExplicitNull, Present};

        *self = match (&*self, description) {
            (Self::Conflicting, _) => return,
            (
                Self::Present(previous),
                Known {
                    presence: Present { value },
                },
            ) if previous != &value => Self::Conflicting,
            (
                _,
                Known {
                    presence: Present { value },
                },
            ) => Self::Present(value),
            (Self::Absent | Self::ExplicitNull, Unknown { .. }) => Self::Malformed,
            (
                Self::Absent,
                Known {
                    presence: ExplicitNull,
                },
            ) => Self::ExplicitNull,
            _ => return,
        };
    }

    fn project(self) -> CatalogFieldKnowledge<String> {
        match self {
            Self::Absent => CatalogFieldKnowledge::absent(),
            Self::ExplicitNull => CatalogFieldKnowledge::explicit_null(),
            Self::Malformed => CatalogFieldKnowledge::unknown(CatalogUnknownReason::Malformed),
            Self::Present(value) => CatalogFieldKnowledge::present(value),
            Self::Conflicting => {
                CatalogFieldKnowledge::unknown(CatalogUnknownReason::ConflictingEvidence)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryVariantFacts {
    #[serde(default)]
    subject: Presence<String>,
    #[serde(default)]
    subject_description: Presence<String>,
    #[serde(default)]
    core_codes: Presence<Vec<Value>>,
}

impl TargetDiscoveryAccumulator {
    /// Starts with empty subject and Core dictionaries for the given target.
    pub fn new(target: TermCampusKey) -> Self {
        Self {
            target,
            subjects: BTreeMap::new(),
            core_codes: BTreeMap::new(),
        }
    }

    /// Observes one variant from full canonical facts or the object containing
    /// its `subject`, `subjectDescription` and `coreCodes` fields. Omit absent keys
    /// and preserve explicit JSON nulls. The stored subject must match the
    /// canonical public identity. Every complete Core array contributes its
    /// codes, including on variants with no public subject.
    /// SQLite JSON paths expose only selected fields, so callers rely on storage
    /// to verify the publication's target and row SHA-256 digests.
    pub fn observe(
        &mut self,
        key: &CourseVariantKey,
        stored_subject: Option<&str>,
        facts: &serde_json::Value,
    ) -> Result<(), ProjectionError> {
        if key.group().target() != self.target {
            return Err(invalid(
                "discovery.catalogSubjects",
                "Catalog variant target differs from its publication",
            ));
        }
        let raw: DiscoveryVariantFacts =
            decode_facts("discovery.catalogSubjects.canonicalFacts", facts)?;
        if let Some(code) = discovery_subject(&raw.subject, stored_subject)? {
            let label = string_knowledge(&raw.subject_description)?;
            self.subjects.entry(code).or_default().observe(label);
        }
        match raw.core_codes {
            Presence::Value(values) => {
                if let Some(entries) = project_core_code_entries(&values) {
                    for entry in entries {
                        self.core_codes
                            .entry(entry.code)
                            .or_default()
                            .observe(entry.description);
                    }
                }
            }
            Presence::Malformed(value) => {
                validate_malformed_digest(value.canonical_sha256.as_str())?
            }
            Presence::Missing | Presence::Null => {}
        }
        Ok(())
    }

    /// Resolves each label in code order. Distinct present strings conflict.
    /// A single present value takes precedence over malformed, explicit null
    /// and absent evidence, in that order.
    pub fn finish(self) -> TargetDiscoveryContent {
        TargetDiscoveryContent {
            target: self.target,
            subjects: self
                .subjects
                .into_iter()
                .map(|(code, label)| (code, label.project()))
                .collect(),
            core_codes: self
                .core_codes
                .into_iter()
                .map(|(code, label)| (code, label.project()))
                .collect(),
        }
    }
}

fn discovery_subject(
    canonical: &Presence<String>,
    stored_subject: Option<&str>,
) -> Result<Option<CatalogSubjectCode>, ProjectionError> {
    let context = "discovery.catalogSubjects.code";
    match canonical {
        Presence::Value(value) => {
            return match CatalogSubjectCode::try_from(value.as_str()) {
                Ok(code) if stored_subject == Some(code.as_str()) => Ok(Some(code)),
                Ok(_) => Err(invalid(
                    context,
                    "stored subject code differs from canonical Catalog facts",
                )),
                Err(_) if stored_subject.is_some() => Err(invalid(
                    context,
                    "stored subject code is not a valid public subject identity",
                )),
                Err(_) => Ok(None),
            };
        }
        Presence::Malformed(value) => validate_malformed_digest(value.canonical_sha256.as_str())?,
        Presence::Missing | Presence::Null => {}
    }
    if stored_subject.is_some() {
        return Err(invalid(
            context,
            "stored subject code has no canonical Catalog value",
        ));
    }
    Ok(None)
}

impl TargetDiscoveryContent {
    /// Returns the target shared by all subjects and Core options.
    pub const fn target(&self) -> &TermCampusKey {
        &self.target
    }

    /// Attaches a publishing observation for this target and version to every
    /// subject and the Core dictionary. The observation supplies the RFC 3339
    /// completion time and lowercase SHA-256 payload digest.
    pub fn bind(
        &self,
        version: CatalogContentVersion,
        publication: &RefreshObservation,
    ) -> Result<TargetDiscoverySummary, ProjectionError> {
        validate_publication_identity(publication, &self.target, version.get())?;
        let payload_digest = required_digest(
            "catalog.publication.sourceContentSha256",
            publication.source_content_sha256.as_deref(),
        )?;
        let observation = to_catalog_refresh_observation_v1(publication)?;
        let provenance = CatalogProvenanceV1 {
            observation_id: observation.observation_id,
            source: CatalogSourceKind::RutgersCatalog,
            target: observation.target,
            observed_at: observation.finished_at,
            payload_digest,
        };
        let subjects = self
            .subjects
            .iter()
            .map(|(code, label)| CatalogSubjectV1 {
                target: self.target.clone(),
                code: code.clone(),
                label: label.clone(),
                provenance: CatalogSubjectProvenanceV1::Catalog {
                    content_version: version,
                    catalog: provenance.clone(),
                },
            })
            .collect();
        Ok(TargetDiscoverySummary {
            subjects,
            core_dictionary: CatalogCoreCodeDictionaryV1 {
                target: self.target.clone(),
                content_version: version,
                provenance,
                options: self
                    .core_codes
                    .iter()
                    .map(|(code, description)| CatalogCoreCodeOptionV1 {
                        code: code.clone(),
                        description: description.clone(),
                    })
                    .collect(),
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VariantFilterFacts {
    #[serde(default)]
    subject: Presence<String>,
    #[serde(default)]
    course_number: Presence<String>,
    #[serde(default)]
    level: Presence<String>,
    #[serde(default)]
    core_codes: Presence<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SectionFilterFacts {
    #[serde(default)]
    instructors: Presence<Vec<RawInstructor>>,
    #[serde(default)]
    exam_code: Presence<String>,
    #[serde(default)]
    exam_code_text: Presence<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OccurrenceFilterFacts {
    #[serde(default)]
    campus_location: Presence<String>,
    #[serde(default)]
    campus_name: Presence<String>,
}

fn into_present<T>(knowledge: CatalogFieldKnowledge<T>) -> Option<T> {
    match knowledge {
        CatalogFieldKnowledge::Known {
            presence: CatalogFieldPresence::Present { value },
        } => Some(value),
        _ => None,
    }
}

fn uppercase_option(knowledge: CatalogFieldKnowledge<String>) -> Option<String> {
    into_present(knowledge)
        .map(|value| value.trim().to_ascii_uppercase())
        .filter(|value| !value.is_empty())
}

/// Returns sorted, distinct (field, value) pairs from full or narrow variant facts.
/// Subjects keep their exact canonical spelling. ASCII-decimal course numbers
/// use the decimal lower bound from [`course_number_band`]. Levels are trimmed
/// and ASCII uppercased, with empty levels omitted. A malformed Core entry
/// discards the whole array. Complete arrays supply ASCII-uppercase codes.
/// For case-insensitive level membership, callers apply
/// Unicode `to_lowercase()` to the option value.
/// SQLite JSON paths expose only selected fields, so callers rely on storage
/// to verify the publication's target and row SHA-256 digests.
pub fn project_variant_filter_values(
    facts: &serde_json::Value,
) -> Result<Vec<(FilterFieldId, String)>, ProjectionError> {
    let raw: VariantFilterFacts = decode_facts("catalog.courseVariant.canonicalFacts", facts)?;
    let mut values = Vec::new();
    if let Some(subject) = into_present(string_knowledge(&raw.subject)?) {
        values.push((FilterFieldId::CourseSubject, subject));
    }
    if let Some(number) = into_present(string_knowledge(&raw.course_number)?)
        && let Some(band) = course_number_band(&number)
    {
        values.push((FilterFieldId::CourseNumberBand, band.to_string()));
    }
    if let Some(level) = uppercase_option(string_knowledge(&raw.level)?) {
        values.push((FilterFieldId::CourseLevel, level));
    }
    if let Some(codes) = into_present(core_codes_knowledge(&raw.core_codes)?) {
        values.extend(
            codes
                .into_iter()
                .map(|code| (FilterFieldId::CourseCoreCode, code.to_ascii_uppercase())),
        );
    }
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

/// Returns sorted, distinct (field, value) pairs from full or narrow section facts.
/// Instructor names retain case and collapse whitespace to single spaces. Every
/// name must be present and nonblank for the field to contribute values. Exams
/// use the first nonblank known string from `examCode` and `examCodeText`, trimmed
/// and ASCII uppercased. Callers comparing membership apply Unicode
/// `to_lowercase()` to instructor and exam values.
/// SQLite JSON paths expose only selected fields, so callers rely on storage
/// to verify the publication's target and row SHA-256 digests.
pub fn project_section_filter_values(
    facts: &serde_json::Value,
) -> Result<Vec<(FilterFieldId, String)>, ProjectionError> {
    let raw: SectionFilterFacts = decode_facts("catalog.section.canonicalFacts", facts)?;
    let mut values = Vec::new();
    if let Some(names) = into_present(instructors_knowledge(&raw.instructors)?) {
        for name in names {
            let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty() {
                values.push((FilterFieldId::SectionInstructor, normalized));
            }
        }
    }
    let code = uppercase_option(semantic_string_knowledge(&raw.exam_code)?);
    let fallback = uppercase_option(semantic_string_knowledge(&raw.exam_code_text)?);
    if let Some(exam) = code.or(fallback) {
        values.push((FilterFieldId::SectionExam, exam));
    }
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

/// Returns the meeting location from full or narrow occurrence facts as zero or
/// one (field, value) pair. The first nonblank known string from `campusLocation`
/// and `campusName` is trimmed and ASCII uppercased. Callers comparing membership
/// apply Unicode `to_lowercase()` to the resulting option value.
/// SQLite JSON paths expose only selected fields, so callers rely on storage
/// to verify the publication's target and row SHA-256 digests.
pub fn project_occurrence_filter_values(
    facts: &serde_json::Value,
) -> Result<Vec<(FilterFieldId, String)>, ProjectionError> {
    let raw: OccurrenceFilterFacts = decode_facts("catalog.occurrence.canonicalFacts", facts)?;
    let code = uppercase_option(string_knowledge(&raw.campus_location)?);
    let fallback = uppercase_option(string_knowledge(&raw.campus_name)?);
    Ok(code
        .or(fallback)
        .map(|value| (FilterFieldId::SectionMeetingLocation, value))
        .into_iter()
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::slice;

    use bcsp_contracts::{
        CatalogDiscoveryResponseV1, CourseGroupKey, NormalizedCourseVariantV1, NormalizedSectionV1,
        TraceId,
    };
    use bcsp_rutgers_client::{
        DiscoverySnapshot, DiscoverySourceInput, DiscoverySourceKind, SourceProvenance,
        decode_catalog_payload, decode_discovery_payload,
    };
    use serde_json::json;
    use time::OffsetDateTime;

    use super::*;
    use crate::canonical::canonical_course_variant_hash_v1;
    use crate::projection::{PublishedCatalogSnapshot, PublishedDiscoverySnapshot, RefreshStatus};
    use crate::{
        CATALOG_DERIVATION_VERSION, normalize_target, to_catalog_discovery_response_v1,
        to_catalog_refresh_command, to_discovery_refresh_command, to_normalized_catalog_v1,
    };

    const STARTED: &str = "2030-01-01T00:00:00Z";
    const COMPLETED: &str = "2030-01-01T00:00:01Z";
    const DISCOVERY_FIELDS: &[&str] = &["subject", "subjectDescription", "coreCodes"];
    const VARIANT_FIELDS: &[&str] = &["subject", "courseNumber", "level", "coreCodes"];
    const SECTION_FIELDS: &[&str] = &["instructors", "examCode", "examCodeText"];
    const OCCURRENCE_FIELDS: &[&str] = &["campusLocation", "campusName"];

    fn target() -> TermCampusKey {
        TermCampusKey::try_new("92030", "NB").unwrap()
    }

    fn trace(id: u8) -> TraceId {
        format!("00000000-0000-4000-8000-{id:012x}")
            .parse()
            .unwrap()
    }

    fn catalog_body(variants: &[Value]) -> Vec<u8> {
        let mut rows = variants.to_vec();
        for (i, row) in rows.iter_mut().enumerate() {
            row["courseString"] = json!(format!("01:198:{i:03}"));
            row.as_object_mut()
                .unwrap()
                .entry("sections")
                .or_insert_with(|| json!([]));
        }
        serde_json::to_vec(&rows).unwrap()
    }

    fn publish_catalog(
        storage: &mut bcsp_operational_storage::OperationalStorage,
        body: &[u8],
        id: u8,
        completed: &str,
    ) -> PublishedCatalogSnapshot {
        let normalized = normalize_target(
            target(),
            decode_catalog_payload(body).unwrap(),
            SourceProvenance::from_body("catalog", completed, body),
        )
        .unwrap();
        storage
            .apply_catalog_refresh(
                to_catalog_refresh_command(&normalized, trace(id), STARTED, completed).unwrap(),
                bcsp_operational_storage::EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                CATALOG_DERIVATION_VERSION,
            )
            .unwrap();
        storage
            .published_catalog_snapshot(&target())
            .unwrap()
            .unwrap()
    }

    fn catalog(variants: &[Value]) -> PublishedCatalogSnapshot {
        let mut storage = bcsp_operational_storage::OperationalStorage::open_in_memory().unwrap();
        publish_catalog(&mut storage, &catalog_body(variants), 1, COMPLETED)
    }

    fn selector(selected: bool, include_subject: bool) -> PublishedDiscoverySnapshot {
        let subjects = if include_subject {
            vec![
                json!({"termId":"92030","campusCode":"NB","subjectCode":"198","display":"Selector label","enabled":true}),
            ]
        } else {
            vec![]
        };
        let body = serde_json::to_vec(&json!({
            "terms":[{"termId":"92030","published":true}],
            "campuses":[{"campusCode":"NB","enabled":true}],
            "targets":[{"termId":"92030","campusCode":"NB","enabled":selected}],
            "subjects":subjects
        }))
        .unwrap();
        let discovery = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::new(
            DiscoverySourceKind::Selector,
            decode_discovery_payload(&body).unwrap(),
            SourceProvenance::from_body("selector", COMPLETED, &body),
        )])
        .unwrap();
        let mut storage = bcsp_operational_storage::OperationalStorage::open_in_memory().unwrap();
        storage
            .apply_discovery_refresh(
                to_discovery_refresh_command(&discovery, trace(3), STARTED, COMPLETED).unwrap(),
            )
            .unwrap();
        storage.published_discovery_snapshot().unwrap()
    }

    fn discovery(
        selector: &PublishedDiscoverySnapshot,
        catalogs: &[PublishedCatalogSnapshot],
    ) -> Result<CatalogDiscoveryResponseV1, ProjectionError> {
        to_catalog_discovery_response_v1(selector, catalogs, OffsetDateTime::UNIX_EPOCH)
    }

    // SQLite JSON paths return SQL NULL for an absent key and JSON null for
    // an explicit null. Copy only keys that actually exist in the stored row.
    fn narrow(facts: &Value, fields: &[&str]) -> Value {
        Value::Object(
            fields
                .iter()
                .filter_map(|&key| facts.get(key).map(|value| (key.to_owned(), value.clone())))
                .collect(),
        )
    }

    fn discovery_content(catalog: &PublishedCatalogSnapshot) -> TargetDiscoveryContent {
        let mut full = TargetDiscoveryAccumulator::new(catalog.target.clone());
        for row in &catalog.snapshot.course_variants {
            full.observe(&row.key, row.subject_code.as_deref(), &row.canonical_facts)
                .unwrap();
        }
        let mut projected = TargetDiscoveryAccumulator::new(catalog.target.clone());
        for row in catalog.snapshot.course_variants.iter().rev() {
            projected
                .observe(
                    &row.key,
                    row.subject_code.as_deref(),
                    &narrow(&row.canonical_facts, DISCOVERY_FIELDS),
                )
                .unwrap();
        }
        let content = full.finish();
        assert_eq!(projected.finish(), content);
        content
    }

    fn check_discovery_parity(catalog: &PublishedCatalogSnapshot) -> TargetDiscoverySummary {
        let version = CatalogContentVersion::try_from(catalog.content_version).unwrap();
        let summary = discovery_content(catalog)
            .bind(version, &catalog.publication)
            .unwrap();
        let cold = discovery(&selector(true, false), slice::from_ref(catalog)).unwrap();
        assert_eq!(cold.subjects, summary.subjects);
        assert_eq!(
            cold.core_code_dictionaries,
            slice::from_ref(&summary.core_dictionary)
        );
        summary
    }

    #[test]
    fn empty_and_deselected_dictionaries_follow_selector() {
        let selected = selector(true, true);
        let before = discovery(&selected, &[]).unwrap();
        assert!(before.core_code_dictionaries.is_empty());
        assert_eq!(before.subjects.len(), 1);
        assert_eq!(
            before.subjects[0].label,
            CatalogFieldKnowledge::present("Selector label".into())
        );
        assert!(matches!(
            before.subjects[0].provenance,
            CatalogSubjectProvenanceV1::Discovery { .. }
        ));

        let mut storage = bcsp_operational_storage::OperationalStorage::open_in_memory().unwrap();
        let mut body = catalog_body(&[
            json!({"subject":"640","subjectDescription":"Mathematics"}),
            json!({"subject":"198","subjectDescription":"Computer Science","coreCodes":[]}),
        ]);
        let first = publish_catalog(&mut storage, &body, 1, COMPLETED);
        let content = discovery_content(&first);
        let version = CatalogContentVersion::try_from(first.content_version).unwrap();
        let summary = content.bind(version, &first.publication).unwrap();
        assert_eq!(content.target(), &target());
        assert_eq!(summary.subjects.len(), 2);
        assert_eq!(summary.subjects[0].code.as_str(), "198");
        assert_eq!(
            summary.subjects[0].label,
            CatalogFieldKnowledge::present("Computer Science".into())
        );
        assert!(summary.core_dictionary.options.is_empty());
        let ready = discovery(&selected, slice::from_ref(&first)).unwrap();
        assert_eq!(
            ready.subjects,
            [before.subjects[0].clone(), summary.subjects[1].clone()]
        );
        assert_eq!(
            ready.core_code_dictionaries,
            slice::from_ref(&summary.core_dictionary)
        );
        let without_subject = selector(true, false);
        let restored = discovery(&without_subject, slice::from_ref(&first)).unwrap();
        assert_eq!(restored.subjects, summary.subjects);

        body.push(b'\n');
        let later_time = "2030-01-02T01:00:00Z";
        let later = publish_catalog(&mut storage, &body, 2, later_time);
        assert_eq!(later.publication.status, RefreshStatus::AppliedUnchanged);
        assert_eq!(first.content_version, later.content_version);
        let rebound = content.bind(version, &later.publication).unwrap();
        let provenance = &rebound.core_dictionary.provenance;
        assert_eq!(provenance.observation_id, trace(2));
        assert_eq!(
            provenance.observed_at,
            crate::projection::parse_timestamp("test", later_time).unwrap()
        );
        assert_ne!(
            provenance.payload_digest,
            summary.core_dictionary.provenance.payload_digest
        );
        assert_eq!(
            Some(provenance.payload_digest.as_str()),
            later.publication.source_content_sha256.as_deref()
        );
        for (subject, original) in rebound.subjects.iter().zip(&summary.subjects) {
            assert_eq!(subject.label, original.label);
            assert_eq!(
                subject.provenance,
                CatalogSubjectProvenanceV1::Catalog {
                    content_version: version,
                    catalog: provenance.clone()
                }
            );
        }

        let republished = discovery(&without_subject, slice::from_ref(&later)).unwrap();
        assert_eq!(republished.subjects, rebound.subjects);
        assert_eq!(
            republished.core_code_dictionaries,
            [rebound.core_dictionary]
        );
        let deselected = discovery(&selector(false, true), &[later]).unwrap();
        assert!(deselected.targets.is_empty());
        assert!(deselected.subjects.is_empty());
        assert!(deselected.core_code_dictionaries.is_empty());
    }

    fn label_variant(code: &str, label: Option<Value>) -> Value {
        match label {
            Some(label) => json!({
                "subject":code, "subjectDescription":label,
                "coreCodes":[{"coreCode":code,"coreCodeDescription":label}]
            }),
            None => json!({"subject":code,"coreCodes":[code]}),
        }
    }

    #[test]
    fn descriptions_resolve_identically_for_full_and_narrow_rows_in_either_order() {
        let catalog = catalog(&[
            label_variant("500", None),
            label_variant("400", Some(Value::Null)),
            label_variant("400", None),
            label_variant("300", Some(Value::Null)),
            label_variant("300", Some(json!(7))),
            label_variant("300", None),
            label_variant("200", Some(json!("Only"))),
            label_variant("200", Some(json!(7))),
            label_variant("200", None),
            label_variant("200", Some(Value::Null)),
            label_variant("200", Some(json!("Only"))),
            label_variant("100", Some(json!("First"))),
            label_variant("100", Some(json!("Second"))),
            label_variant("100", Some(json!("Third"))),
            label_variant("100", Some(Value::Null)),
        ]);
        let summary = check_discovery_parity(&catalog);
        let expected = [
            (
                "100",
                CatalogFieldKnowledge::unknown(CatalogUnknownReason::ConflictingEvidence),
            ),
            ("200", CatalogFieldKnowledge::present("Only".to_owned())),
            (
                "300",
                CatalogFieldKnowledge::unknown(CatalogUnknownReason::Malformed),
            ),
            ("400", CatalogFieldKnowledge::explicit_null()),
            ("500", CatalogFieldKnowledge::absent()),
        ];
        let subjects: Vec<_> = summary
            .subjects
            .iter()
            .map(|s| (s.code.as_str(), s.label.clone()))
            .collect();
        let options: Vec<_> = summary
            .core_dictionary
            .options
            .iter()
            .map(|o| (o.code.as_str(), o.description.clone()))
            .collect();
        assert_eq!(subjects, expected);
        assert_eq!(options, expected);
    }

    #[test]
    fn complete_core_arrays_contribute_even_on_variants_without_public_subjects() {
        let catalog = catalog(&[
            json!({"coreCodes":[" WC "]}),
            json!({"subject":null,"coreCodes":[{"coreCode":" AHo ","coreCodeDescription":" Arts " }]}),
            json!({"subject":7,"coreCodes":[{"code":"QR","description":" Reasoning "}]}),
            json!({"subject":"","coreCodes":[{"coreCode":null,"code":"SR","coreCodeDescription":null,"description":"Society"}]}),
            json!({"subject":"198","coreCodes":["IGNORED",{"code":7}]}),
            json!({"coreCodes":7}),
            json!({"coreCodes":null}),
            json!({}),
        ]);
        let summary = check_discovery_parity(&catalog);
        assert_eq!(summary.subjects.len(), 1);
        assert_eq!(summary.subjects[0].code.as_str(), "198");
        let options: Vec<_> = summary
            .core_dictionary
            .options
            .iter()
            .map(|o| (o.code.as_str(), o.description.clone()))
            .collect();
        assert_eq!(
            options,
            [
                ("AHo", CatalogFieldKnowledge::present("Arts".to_owned())),
                ("QR", CatalogFieldKnowledge::present("Reasoning".to_owned())),
                ("SR", CatalogFieldKnowledge::present("Society".to_owned())),
                ("WC", CatalogFieldKnowledge::absent()),
            ]
        );
    }

    fn malformed(digest: &str) -> Value {
        json!({"$malformed":{"jsonType":"NUMBER","canonicalSha256":digest}})
    }

    #[test]
    fn discovery_rejects_invalid_variant_ownership_subjects_and_envelopes() {
        let catalog = catalog(&[json!({"subject":"198"})]);
        let selected = selector(true, false);
        let check = |row: &crate::projection::StoredCourseVariant, expected: ProjectionError| {
            let mut accumulator = TargetDiscoveryAccumulator::new(target());
            assert_eq!(
                accumulator.observe(&row.key, row.subject_code.as_deref(), &row.canonical_facts),
                Err(expected.clone())
            );
            let mut damaged = catalog.clone();
            damaged.snapshot.course_variants[0] = row.clone();
            assert_eq!(discovery(&selected, &[damaged]), Err(expected));
        };
        let mut row = catalog.snapshot.course_variants[0].clone();
        row.key = CourseVariantKey::new(
            CourseGroupKey::try_new("92030", "CM", "01:198:000").unwrap(),
            row.key.fingerprint().clone(),
        );
        check(
            &row,
            invalid(
                "discovery.catalogSubjects",
                "Catalog variant target differs from its publication",
            ),
        );

        let mut row = catalog.snapshot.course_variants[0].clone();
        for (facts, stored, reason) in [
            (
                json!({"subject":"198"}),
                Some("640"),
                "stored subject code differs from canonical Catalog facts",
            ),
            (
                json!({"subject":"198"}),
                None,
                "stored subject code differs from canonical Catalog facts",
            ),
            (
                json!({"subject":" padded "}),
                Some("padded"),
                "stored subject code is not a valid public subject identity",
            ),
            (
                json!({}),
                Some("198"),
                "stored subject code has no canonical Catalog value",
            ),
            (
                json!({"subject":null}),
                Some("198"),
                "stored subject code has no canonical Catalog value",
            ),
            (
                json!({"subject":malformed(&"b".repeat(64))}),
                Some("198"),
                "stored subject code has no canonical Catalog value",
            ),
        ] {
            row.canonical_facts = facts;
            row.subject_code = stored.map(str::to_owned);
            check(&row, invalid("discovery.catalogSubjects.code", reason));
        }
        row.canonical_facts = json!([]);
        check(
            &row,
            invalid(
                "discovery.catalogSubjects.canonicalFacts",
                "canonical facts are not an object",
            ),
        );
        row.subject_code = Some("198".into());
        let bad = malformed(&"A".repeat(64));
        for facts in [
            json!({"subject":bad}),
            json!({"subject":"198","subjectDescription":bad}),
            json!({"subject":"198","coreCodes":bad}),
            json!({"subject":"198","coreCodes":[{"description":bad}]}),
            json!({"subject":"198","other":[bad]}),
        ] {
            row.canonical_facts = facts;
            check(
                &row,
                invalid(
                    "canonicalFacts.$malformed.canonicalSha256",
                    "invalid lowercase SHA-256 digest",
                ),
            );
        }
    }

    #[test]
    fn deselected_catalogs_still_validate_publications_and_duplicate_targets() {
        let selector = selector(false, false);
        let catalog = catalog(&[json!({"subject":"198"})]);
        let duplicate = invalid(
            "discovery.catalogSubjects",
            "duplicate Catalog publication target",
        );
        assert_eq!(
            discovery(&selector, &[catalog.clone(), catalog.clone()]),
            Err(duplicate)
        );
        let mut damaged = catalog.clone();
        damaged.publication.counts.course_variants += 1;
        assert_eq!(
            discovery(&selector, &[catalog.clone(), damaged]),
            Err(invalid(
                "catalog.publication.counts",
                "publication counts differ from snapshot rows",
            ))
        );
        let mut damaged = catalog;
        damaged.snapshot.provenance[0].source_sha256 = "invalid".into();
        assert_eq!(
            discovery(&selector, &[damaged]),
            Err(invalid(
                "catalog.provenance.sourceSha256",
                "invalid lowercase SHA-256 digest",
            ))
        );
    }

    #[test]
    fn binding_requires_a_matching_complete_publishing_observation() {
        let mut catalog = catalog(&[json!({"subject":"198"})]);
        let selected = selector(true, false);
        let content = discovery_content(&catalog);
        let version = CatalogContentVersion::try_from(catalog.content_version).unwrap();
        let valid = catalog.publication.clone();
        for status in [
            RefreshStatus::Started,
            RefreshStatus::Staged,
            RefreshStatus::Failed,
            RefreshStatus::EmptySuspectRetained,
            RefreshStatus::Interrupted,
        ] {
            let observation = RefreshObservation {
                status,
                ..valid.clone()
            };
            assert_eq!(
                content.bind(version, &observation),
                Err(invalid(
                    "catalog.publication.status",
                    "snapshot is not backed by a publishing observation",
                ))
            );
        }
        for observation in [
            RefreshObservation {
                target: TermCampusKey::try_new("92030", "CM").unwrap(),
                ..valid.clone()
            },
            RefreshObservation {
                resulting_content_version: Some(version.get() + 1),
                ..valid.clone()
            },
            RefreshObservation {
                resulting_content_version: None,
                ..valid.clone()
            },
            RefreshObservation {
                completed_at: None,
                ..valid.clone()
            },
            RefreshObservation {
                completed_at: Some("2030-01-01".into()),
                ..valid.clone()
            },
            RefreshObservation {
                source_content_sha256: None,
                ..valid.clone()
            },
            RefreshObservation {
                source_content_sha256: Some("invalid".into()),
                ..valid.clone()
            },
            RefreshObservation {
                source_content_sha256: Some("A".repeat(64)),
                ..valid.clone()
            },
            RefreshObservation {
                completed_at: None,
                source_content_sha256: Some("invalid".into()),
                ..valid.clone()
            },
            RefreshObservation {
                started_at: "invalid".into(),
                ..valid.clone()
            },
            RefreshObservation {
                error_code: Some("UNEXPECTED".into()),
                ..valid.clone()
            },
        ] {
            catalog.publication = observation;
            let expected = discovery(&selected, slice::from_ref(&catalog)).unwrap_err();
            assert_eq!(
                content.bind(version, &catalog.publication),
                Err(expected),
                "{:?}",
                catalog.publication
            );
        }
        let initial = RefreshObservation {
            status: RefreshStatus::EmptyValidInitial,
            counts: Default::default(),
            ..valid
        };
        let empty = TargetDiscoveryAccumulator::new(target())
            .finish()
            .bind(version, &initial)
            .unwrap();
        assert!(empty.subjects.is_empty());
        assert_eq!(empty.core_dictionary.target, target());
        assert_eq!(empty.core_dictionary.content_version, version);
        assert!(empty.core_dictionary.options.is_empty());
    }

    // Extract option values from typed normalized rows using the application's
    // dictionary rules. This path is independent of the narrow JSON decoders.
    fn known<T>(field: &CatalogFieldKnowledge<T>) -> Option<&T> {
        match field {
            CatalogFieldKnowledge::Known {
                presence: CatalogFieldPresence::Present { value },
            } => Some(value),
            _ => None,
        }
    }

    fn variant_options(variant: &NormalizedCourseVariantV1) -> Vec<(FilterFieldId, String)> {
        let mut options = BTreeSet::new();
        if let Some(value) = known(&variant.subject_code) {
            options.insert((FilterFieldId::CourseSubject, value.clone()));
        }
        if let Some(band) = known(&variant.course_number).and_then(|s| course_number_band(s)) {
            options.insert((FilterFieldId::CourseNumberBand, band.to_string()));
        }
        if let Some(level) = known(&variant.level)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            options.insert((FilterFieldId::CourseLevel, level.to_ascii_uppercase()));
        }
        if let Some(codes) = known(&variant.core_codes) {
            for code in codes {
                options.insert((FilterFieldId::CourseCoreCode, code.to_ascii_uppercase()));
            }
        }
        options.into_iter().collect()
    }

    fn preferred_option(
        code: &CatalogFieldKnowledge<String>,
        text: &CatalogFieldKnowledge<String>,
    ) -> Option<String> {
        [code, text]
            .into_iter()
            .filter_map(known)
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .map(str::to_ascii_uppercase)
    }

    fn section_options(section: &NormalizedSectionV1) -> Vec<(FilterFieldId, String)> {
        let mut options = BTreeSet::new();
        if let Some(names) = known(&section.instructors) {
            for name in names {
                options.insert((
                    FilterFieldId::SectionInstructor,
                    name.split_whitespace().collect::<Vec<_>>().join(" "),
                ));
            }
        }
        if let Some(exam) = preferred_option(&section.exam_code, &section.exam_code_text) {
            options.insert((FilterFieldId::SectionExam, exam));
        }
        options.into_iter().collect()
    }

    type FilterProjection = fn(&Value) -> Result<Vec<(FilterFieldId, String)>, ProjectionError>;

    fn check_filter_row(
        facts: &Value,
        fields: &[&str],
        project: FilterProjection,
        normalized_options: Vec<(FilterFieldId, String)>,
        expected: &[(FilterFieldId, &str)],
    ) {
        let expected: Vec<_> = expected
            .iter()
            .map(|&(id, value)| (id, value.to_owned()))
            .collect();
        assert_eq!(
            normalized_options, expected,
            "normalized options for {facts}"
        );
        assert_eq!(
            project(facts).unwrap(),
            normalized_options,
            "full row {facts}"
        );
        assert_eq!(
            project(&narrow(facts, fields)).unwrap(),
            normalized_options,
            "narrow row for {facts}"
        );
    }

    #[test]
    fn variant_filters_match_normalized_subject_band_level_and_core_options() {
        use FilterFieldId::{CourseCoreCode, CourseLevel, CourseNumberBand, CourseSubject};

        for (facts, expected) in [
            (
                json!({"subject":"cS","courseNumber":"001","level":" éÄu ","coreCodes":["a","A","AHo",{"code":"aHo"}]}),
                vec![
                    (CourseSubject, "cS"),
                    (CourseNumberBand, "0"),
                    (CourseLevel, "éÄU"),
                    (CourseCoreCode, "A"),
                    (CourseCoreCode, "AHO"),
                ],
            ),
            (
                json!({"subject":"","courseNumber":"344","level":"  ","coreCodes":["OK",{"code":7}]}),
                vec![(CourseSubject, ""), (CourseNumberBand, "300")],
            ),
            (
                json!({"subject":null,"courseNumber":"3 44","coreCodes":null}),
                vec![],
            ),
            (
                json!({"subject":7,"courseNumber":"3A4","level":null,"coreCodes":7}),
                vec![],
            ),
            (
                json!({"courseNumber":"4294967296","level":7,"coreCodes":[]}),
                vec![],
            ),
            (json!({"courseNumber":"4294967295"}), vec![]),
            (json!({}), vec![]),
        ] {
            let catalog = catalog(slice::from_ref(&facts));
            let normalized = to_normalized_catalog_v1(&catalog).unwrap();
            let options = variant_options(&normalized.course_variants[0]);
            assert_eq!(project_variant_filter_values(&facts).unwrap(), options);
            check_filter_row(
                &catalog.snapshot.course_variants[0].canonical_facts,
                VARIANT_FIELDS,
                project_variant_filter_values,
                options,
                &expected,
            );
        }
    }

    #[test]
    fn unicode_membership_keys_match_the_normalized_catalog_dictionary() {
        use FilterFieldId::{
            CourseCoreCode, CourseLevel, CourseNumberBand, CourseSubject, SectionExam,
            SectionInstructor, SectionMeetingLocation,
        };

        let catalog = catalog(&[json!({
            "subject": "Csİ", "courseNumber": "344", "level": " Éu ", "coreCodes": ["éa", "Éa"],
            "sections": [{
                "index": "10001", "instructors": [{"name":"İpek"}, {"name":"i\u{0307}pek"}],
                "examCode": " Üx ", "meetingTimes": [{"campusName":"Öst"}]
            }]
        })]);
        let normalized = to_normalized_catalog_v1(&catalog).unwrap();
        let stored = &catalog.snapshot;
        let occurrence = &normalized.occurrences[0];
        let location = preferred_option(&occurrence.campus, &occurrence.campus_name).unwrap();

        let membership_key = |(field, value): (FilterFieldId, String)| {
            let key = match field {
                CourseSubject | CourseNumberBand => value,
                CourseCoreCode => value.to_ascii_uppercase(),
                CourseLevel | SectionInstructor | SectionMeetingLocation | SectionExam => {
                    value.to_lowercase()
                }
                _ => panic!("unexpected dictionary field {field:?}"),
            };
            (field, key)
        };
        let mut dictionary_keys = BTreeSet::new();
        let mut projected_values = BTreeSet::new();
        for (facts, fields, project, options) in [
            (
                &stored.course_variants[0].canonical_facts,
                VARIANT_FIELDS,
                project_variant_filter_values as FilterProjection,
                variant_options(&normalized.course_variants[0]),
            ),
            (
                &stored.sections[0].canonical_facts,
                SECTION_FIELDS,
                project_section_filter_values,
                section_options(&normalized.sections[0]),
            ),
            (
                &stored.occurrences[0].canonical_facts,
                OCCURRENCE_FIELDS,
                project_occurrence_filter_values,
                vec![(SectionMeetingLocation, location)],
            ),
        ] {
            let values = project(&narrow(facts, fields)).unwrap();
            assert_eq!(project(facts).unwrap(), values);
            projected_values.extend(values);
            dictionary_keys.extend(options.into_iter().map(membership_key));
        }
        assert!(projected_values.contains(&(SectionInstructor, "İpek".to_owned())));
        assert!(projected_values.contains(&(SectionInstructor, "i\u{0307}pek".to_owned())));
        let projected_keys = projected_values
            .into_iter()
            .map(membership_key)
            .collect::<BTreeSet<_>>();
        assert_eq!(projected_keys, dictionary_keys);
        assert_eq!(
            dictionary_keys,
            BTreeSet::from(
                [
                    (CourseSubject, "Csİ"),
                    (CourseNumberBand, "300"),
                    (CourseLevel, "éu"),
                    (CourseCoreCode, "éA"),
                    (CourseCoreCode, "ÉA"),
                    (SectionInstructor, "i\u{0307}pek"),
                    (SectionMeetingLocation, "öst"),
                    (SectionExam, "üx"),
                ]
                .map(|(field, value)| (field, value.to_owned()))
            )
        );
    }

    #[test]
    fn variant_filters_keep_the_exact_canonical_subject_and_reject_padded_numbers() {
        let mut catalog = catalog(&[json!({"subject":"cS","courseNumber":"344","level":"éu"})]);
        let stored = &mut catalog.snapshot.course_variants[0];
        stored.canonical_facts["subject"] = json!(" cS ");
        stored.canonical_facts["courseNumber"] = json!(" 344 ");
        stored.canonical_facts["level"] = json!(" éu ");
        stored.canonical_sha256 = canonical_course_variant_hash_v1(&stored.canonical_facts)
            .unwrap()
            .as_str()
            .to_owned();
        let normalized = to_normalized_catalog_v1(&catalog).unwrap();
        check_filter_row(
            &catalog.snapshot.course_variants[0].canonical_facts,
            VARIANT_FIELDS,
            project_variant_filter_values,
            variant_options(&normalized.course_variants[0]),
            &[
                (FilterFieldId::CourseSubject, " cS "),
                (FilterFieldId::CourseLevel, "éU"),
            ],
        );
    }

    #[test]
    fn instructor_filters_require_every_name_and_collapse_whitespace_before_deduplication() {
        use CatalogUnknownReason::{Malformed, SparseEvidence};
        use FilterFieldId::{SectionExam, SectionInstructor};

        let check = |instructors: Value, unknown, expected: &[(FilterFieldId, &str)]| {
            let catalog = catalog(&[
                json!({"sections":[{"index":"10001","instructors":instructors,"examCode":" a "}]}),
            ]);
            let normalized = to_normalized_catalog_v1(&catalog).unwrap();
            let section = &normalized.sections[0];
            if let Some(reason) = unknown {
                assert_eq!(section.instructors, CatalogFieldKnowledge::unknown(reason));
            }
            check_filter_row(
                &catalog.snapshot.sections[0].canonical_facts,
                SECTION_FIELDS,
                project_section_filter_values,
                section_options(section),
                expected,
            );
        };
        check(
            json!([{"name":" Élodie\t  Li "},{"name":"Élodie\u{00a0}Li"},{"name":"Ada"}]),
            None,
            &[
                (SectionInstructor, "Ada"),
                (SectionInstructor, "Élodie Li"),
                (SectionExam, "A"),
            ],
        );
        check(json!([]), None, &[(SectionExam, "A")]);
        for (entry, reason) in [
            (json!({}), SparseEvidence),
            (json!({"name":null}), SparseEvidence),
            (json!({"name":"  "}), SparseEvidence),
            (json!({"name":7}), Malformed),
        ] {
            check(json!([entry]), Some(reason), &[(SectionExam, "A")]);
            check(
                json!([{"name":"Ada"},entry]),
                Some(reason),
                &[(SectionExam, "A")],
            );
        }
    }

    #[test]
    fn exam_and_meeting_location_use_the_first_nonblank_known_option() {
        use FilterFieldId::{SectionExam, SectionMeetingLocation};

        for (primary, fallback, expected) in [
            (Some(json!(" p ")), Some(json!(" Description ")), Some("P")),
            (Some(json!(" p ")), Some(json!(7)), Some("P")),
            (Some(json!("")), Some(json!(" Fallback ")), Some("FALLBACK")),
            (
                Some(json!("  ")),
                Some(json!(" Étage nord ")),
                Some("ÉTAGE NORD"),
            ),
            (Some(Value::Null), Some(json!(" Name ")), Some("NAME")),
            (None, Some(json!(" Text ")), Some("TEXT")),
            (Some(json!(7)), Some(json!(" nB ")), Some("NB")),
            (None, Some(json!("   ")), None),
            (Some(json!(7)), Some(Value::Null), None),
            (None, None, None),
        ] {
            let mut section = json!({"index":"10001"});
            let mut meeting = json!({"meetingModeCode":"01"});
            if let Some(value) = primary {
                section["examCode"] = value.clone();
                meeting["campusLocation"] = value;
            }
            if let Some(value) = fallback {
                section["examCodeText"] = value.clone();
                meeting["campusName"] = value;
            }
            section["meetingTimes"] = json!([meeting]);
            let catalog = catalog(&[json!({"sections":[section]})]);
            let normalized = to_normalized_catalog_v1(&catalog).unwrap();
            let occurrence = &normalized.occurrences[0];
            let location = preferred_option(&occurrence.campus, &occurrence.campus_name);
            check_filter_row(
                &catalog.snapshot.sections[0].canonical_facts,
                SECTION_FIELDS,
                project_section_filter_values,
                section_options(&normalized.sections[0]),
                &expected
                    .map(|value| (SectionExam, value))
                    .into_iter()
                    .collect::<Vec<_>>(),
            );
            check_filter_row(
                &catalog.snapshot.occurrences[0].canonical_facts,
                OCCURRENCE_FIELDS,
                project_occurrence_filter_values,
                location
                    .map(|s| (SectionMeetingLocation, s))
                    .into_iter()
                    .collect(),
                &expected
                    .map(|value| (SectionMeetingLocation, value))
                    .into_iter()
                    .collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn filter_projections_validate_objects_and_malformed_envelopes_including_unused_fallbacks() {
        let bad = malformed("invalid");
        let mut variant = catalog(&[json!({"subject":"198","sections":[{
            "index":"10001","examCode":"A","meetingTimes":[{"campusLocation":"NB"}]
        }]})]);
        let mut section = variant.clone();
        let mut occurrence = variant.clone();
        variant.snapshot.course_variants[0].canonical_facts["coreCodes"] = json!([bad]);
        section.snapshot.sections[0].canonical_facts["examCodeText"] = bad.clone();
        occurrence.snapshot.occurrences[0].canonical_facts["campusName"] = bad.clone();
        occurrence.snapshot.sections[0].canonical_facts["meetingTimes"][0]["campusName"] =
            bad.clone();
        let expected = invalid(
            "canonicalFacts.$malformed.canonicalSha256",
            "invalid lowercase SHA-256 digest",
        );
        for (project, fields, catalog, facts) in [
            (
                project_variant_filter_values as FilterProjection,
                VARIANT_FIELDS,
                &variant,
                &variant.snapshot.course_variants[0].canonical_facts,
            ),
            (
                project_section_filter_values,
                SECTION_FIELDS,
                &section,
                &section.snapshot.sections[0].canonical_facts,
            ),
            (
                project_occurrence_filter_values,
                OCCURRENCE_FIELDS,
                &occurrence,
                &occurrence.snapshot.occurrences[0].canonical_facts,
            ),
        ] {
            assert!(project(&json!([])).is_err());
            assert_eq!(to_normalized_catalog_v1(catalog).unwrap_err(), expected);
            for input in [facts, &narrow(facts, fields), &json!({"other":[bad]})] {
                assert_eq!(project(input).unwrap_err(), expected);
            }
        }
    }
}
