#[path = "support/term_window_fixture.rs"]
mod term_window_fixture;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;
use std::time::{Duration, Instant};

use bcsp_application::{
    FixedRefreshPolicyProvider, OpenRuntimeSnapshot, RefreshPolicy, SharedRuntimeContext,
};
use bcsp_catalog::{
    CATALOG_DERIVATION_VERSION, TargetDiscoveryAccumulator, TargetDiscoverySummary,
    project_occurrence_filter_values, project_section_filter_values, project_variant_filter_values,
    to_catalog_discovery_response_v1, to_normalized_catalog_v1,
};
use bcsp_contracts::{
    CampusCode, CatalogFieldKnowledge, CatalogSubjectProvenanceV1, CatalogTimeKnowledgeV1,
    CourseGroupKey, FilterFieldId, OpenFailureClass, SectionKey, TermCampusKey, TermId, TraceId,
};
use bcsp_open::{GeneralOpenInterval, OpenCounterAudience, project_open_status};
use bcsp_operational_storage::{
    CatalogFactKind, CatalogRead, CourseTextSearchTokens, OpenAttemptClassification,
    OpenSectionState, OperationalStorage, PublishOutcome, StorageResult,
};
use bcsp_rutgers_client::CATALOG_MAX_DECODED_BYTES;
use tempfile::TempDir;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use term_window_fixture::*;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const SMALL_NOTES: usize = 64 * 1024;

struct Fixture {
    db: OperationalStorage,
    // Windows must close the SQLite connection before removing its WAL and database files.
    _directory: TempDir,
}

fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    Fixture {
        db: OperationalStorage::open(directory.path().join("operational.sqlite3")).unwrap(),
        _directory: directory,
    }
}

fn assert_ready(db: &OperationalStorage, target: &TermCampusKey, version: u64) {
    let state = db.complete_target_snapshot_state(target).unwrap();
    assert!(state.ready, "{state:?}");
    assert_eq!(state.catalog_content_version, version);
    assert_eq!(state.open_catalog_content_version, version);
    assert!(state.open_lkg_attempt_id.is_some());
}

fn read_target_summary(
    read: &CatalogRead<'_>,
    target: &TermCampusKey,
    descriptor: &TargetFixtureDescriptor,
) -> TestResult<TargetDiscoverySummary> {
    let state = read.state(target)?;
    assert!(state.complete.ready);
    assert_eq!(state.derivation_version, Some(CATALOG_DERIVATION_VERSION));
    read.verify_publication(target, &state)?;
    let publication = state.catalog.unwrap().last_published.unwrap();
    let mut accumulator = TargetDiscoveryAccumulator::new(target.clone());
    read.visit_discovery_variants(target, 1, |key, subject, facts| -> TestResult {
        Ok(accumulator.observe(key, subject, facts)?)
    })?;
    let summary = accumulator.finish().bind(1.try_into()?, &publication)?;

    let labels: BTreeMap<_, _> = summary.subjects.iter().map(|subject| {
        assert_eq!(&subject.target, target);
        assert!(matches!(&subject.provenance, CatalogSubjectProvenanceV1::Catalog { content_version, catalog }
            if content_version.get() == 1 && catalog.observation_id == publication.observation_id));
        (subject.code.as_str(), &subject.label)
    }).collect();
    assert_eq!(summary.subjects.len(), 2);
    assert_eq!(
        labels[SHARED_SUBJECT],
        &CatalogFieldKnowledge::present("Computer Science".into())
    );
    assert_eq!(
        labels[descriptor.beta.subject.as_str()],
        &CatalogFieldKnowledge::present("Catalog Studies".into())
    );
    let codes: BTreeSet<_> = summary
        .core_dictionary
        .options
        .iter()
        .map(|option| option.code.as_str())
        .collect();
    assert_eq!(
        codes,
        BTreeSet::from([SHARED_CORE_CODE, descriptor.core_code.as_str()])
    );
    Ok(summary)
}

fn assert_filter_values(
    read: &CatalogRead<'_>,
    target: &TermCampusKey,
    d: &TargetFixtureDescriptor,
) -> TestResult {
    use FilterFieldId::*;

    let mut values = BTreeSet::new();
    for kind in [
        CatalogFactKind::Variant,
        CatalogFactKind::Section,
        CatalogFactKind::Occurrence,
    ] {
        read.visit_filter_facts(target, 1, kind, |facts| -> TestResult {
            values.extend(match kind {
                CatalogFactKind::Variant => project_variant_filter_values(facts)?,
                CatalogFactKind::Section => project_section_filter_values(facts)?,
                CatalogFactKind::Occurrence => project_occurrence_filter_values(facts)?,
            });
            Ok(())
        })?;
    }
    let expected = [
        (CourseSubject, SHARED_SUBJECT),
        (CourseSubject, d.beta.subject.as_str()),
        (CourseNumberBand, d.alpha.band),
        (CourseNumberBand, d.beta.band),
        (CourseNumberBand, d.heavy.band),
        (CourseLevel, d.alpha.level),
        (CourseLevel, d.beta.level),
        (CourseCoreCode, SHARED_CORE_CODE),
        (CourseCoreCode, &d.core_code),
        (SectionInstructor, &d.instructor),
        (SectionInstructor, SECONDARY_INSTRUCTOR),
        (SectionMeetingLocation, &d.location),
        (SectionMeetingLocation, &d.fallback_location),
        (SectionExam, &d.exam_code),
        (SectionExam, SECONDARY_EXAM),
    ]
    .map(|(field, value)| (field, value.to_owned()));
    assert_eq!(values, BTreeSet::from(expected), "{target:?}");
    Ok(())
}

fn assert_keyword_scope(
    read: &CatalogRead<'_>,
    target: &TermCampusKey,
    descriptor: &TargetFixtureDescriptor,
    terms: &[TermId],
    targets: &[TermCampusKey],
) -> TestResult {
    for word in [
        SHARED_KEYWORD,
        ALPHA_KEYWORD,
        BETA_KEYWORD,
        BM25_TOKENS[0],
        BM25_TOKENS[1],
        descriptor.heavy.group.course_string().as_str(),
        descriptor.alpha.group.course_string().as_str(),
        descriptor.beta.group.course_string().as_str(),
    ] {
        assert!(read.keyword_exists(target, 1, word)?, "{target:?} {word}");
    }
    for term in terms {
        assert_eq!(
            read.keyword_exists(target, 1, &term_keyword(term))?,
            target.term() == term
        );
    }
    for owner in targets {
        assert_eq!(
            read.keyword_exists(target, 1, &target_keyword(owner))?,
            target == owner
        );
    }
    Ok(())
}

#[test]
fn fifteen_targets_publish_discovery_filters_and_searchable_documents() -> TestResult {
    let mut fixture = fixture();
    let db = &mut fixture.db;
    let now = fixture_now();
    assert_eq!(now.format(&Rfc3339)?, FIXTURE_NOW_RFC3339);
    let terms = fifteen_target_terms(now);
    assert_eq!(
        terms.iter().map(TermId::as_str).collect::<Vec<_>>(),
        ["12026", "72026", "92026", "02027", "12027"]
    );
    assert_eq!(nine_target_terms(), terms[2..]);
    assert_eq!(
        product_campuses().each_ref().map(CampusCode::as_str),
        ["NB", "NK", "CM"]
    );
    let targets = seed_full_window(db, now, &terms, SMALL_NOTES);
    let expected_targets: Vec<_> = terms
        .iter()
        .flat_map(|term| {
            ["NB", "NK", "CM"].map(|campus| TermCampusKey::try_new(term.as_str(), campus).unwrap())
        })
        .collect();
    assert_eq!(targets, expected_targets);
    let target_set: BTreeSet<_> = targets.iter().cloned().collect();
    assert_eq!(target_set.len(), 15);
    let mut catalogs = Vec::new();
    let mut distinct_subjects = BTreeSet::new();
    for target in &targets {
        let d = target_descriptor(target);
        assert!(distinct_subjects.insert(d.beta.subject.clone()));
        assert_eq!(d.beta.subject.as_str().len(), 3);
        assert!(
            d.beta
                .subject
                .as_str()
                .bytes()
                .all(|digit| digit.is_ascii_digit())
        );
        assert_ready(db, target, 1);
        let open: BTreeMap<_, _> = db
            .open_section_current(target)?
            .into_iter()
            .map(|row| (row.section, row.state))
            .collect();
        assert_eq!(
            open,
            BTreeMap::from([
                (d.alpha.section.clone(), OpenSectionState::Open),
                (d.beta.section.clone(), OpenSectionState::Closed),
                (d.heavy.section.clone(), OpenSectionState::Closed)
            ])
        );
        let raw = db.published_catalog_snapshot(target)?.unwrap();
        let normalized = to_normalized_catalog_v1(&raw)?;
        assert_eq!(
            target_normalized_catalog_serialized_bytes(db, target),
            serde_json::to_vec(&normalized)?.len() as u64
        );
        for course in [&d.heavy, &d.alpha, &d.beta] {
            let variant = normalized
                .course_variants
                .iter()
                .find(|v| v.key.group() == &course.group)
                .unwrap();
            assert_eq!(variant.section_keys, slice::from_ref(&course.section));
            assert_eq!(
                variant.level,
                CatalogFieldKnowledge::present(course.level.into())
            );
            assert_eq!(
                variant.course_number,
                CatalogFieldKnowledge::present(course.number.into())
            );
            assert_eq!(
                variant.subject_code,
                CatalogFieldKnowledge::present(course.subject.to_string())
            );
            let len = if course.group == d.heavy.group {
                SMALL_NOTES
            } else {
                0
            };
            assert_eq!(
                variant.unit_notes,
                CatalogFieldKnowledge::present("n".repeat(len))
            );
        }
        for (section, location, name) in [
            (
                &d.alpha.section,
                CatalogFieldKnowledge::present(d.location),
                CatalogFieldKnowledge::absent(),
            ),
            (
                &d.beta.section,
                CatalogFieldKnowledge::absent(),
                CatalogFieldKnowledge::present(d.fallback_location),
            ),
        ] {
            let occurrence = normalized
                .occurrences
                .iter()
                .find(|occ| &occ.key.section == section)
                .unwrap();
            assert_eq!(
                occurrence.time,
                CatalogTimeKnowledgeV1::Known {
                    start_minute: 540,
                    end_minute: 620
                }
            );
            assert_eq!(occurrence.campus, location);
            assert_eq!(occurrence.campus_name, name);
        }
        catalogs.push(raw);
    }

    db.with_catalog_read(|read| -> TestResult {
        let selector = read.discovery()?;
        let published_terms: BTreeSet<_> = selector
            .snapshot
            .terms
            .iter()
            .map(|row| &row.term_id)
            .collect();
        assert_eq!(published_terms, terms.iter().collect());
        assert_eq!(selector.snapshot.campuses.len(), 15);
        let campus_names: BTreeSet<_> = selector
            .snapshot
            .campuses
            .iter()
            .map(|row| {
                (
                    row.target.campus().as_str(),
                    row.display_name.as_deref().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            campus_names,
            BTreeSet::from([("NB", "New Brunswick"), ("NK", "Newark"), ("CM", "Camden")])
        );
        assert!(
            selector
                .snapshot
                .campuses
                .iter()
                .all(|row| row.enabled == Some(true))
        );

        let mut narrow = to_catalog_discovery_response_v1(&selector, &[], now)?;
        let enabled: BTreeSet<_> = narrow.targets.iter().map(|row| row.key.clone()).collect();
        assert_eq!(enabled, target_set);
        let subject_owners: BTreeSet<_> =
            narrow.subjects.iter().map(|s| s.target.clone()).collect();
        assert_eq!(subject_owners, target_set);
        assert_eq!(narrow.subjects.len(), 15);
        let mut subjects = BTreeMap::new();
        for subject in narrow.subjects {
            assert_eq!(subject.code.as_str(), SHARED_SUBJECT);
            assert_eq!(
                subject.label,
                CatalogFieldKnowledge::present(SELECTOR_SUBJECT_LABEL.into())
            );
            assert!(matches!(
                subject.provenance,
                CatalogSubjectProvenanceV1::Discovery { .. }
            ));
            subjects.insert((subject.target.clone(), subject.code.clone()), subject);
        }
        for target in &targets {
            let d = target_descriptor(target);
            let summary = read_target_summary(read, target, &d)?;
            for subject in summary.subjects {
                subjects
                    .entry((target.clone(), subject.code.clone()))
                    .or_insert(subject);
            }
            narrow.core_code_dictionaries.push(summary.core_dictionary);
            assert_filter_values(read, target, &d)?;
            assert_keyword_scope(read, target, &d, &terms, &targets)?;
        }
        narrow.subjects = subjects.into_values().collect();
        narrow
            .core_code_dictionaries
            .sort_by(|a, b| a.target.cmp(&b.target));
        assert_eq!(narrow.subjects.len(), 30);
        assert_eq!(narrow.core_code_dictionaries.len(), 15);
        assert_eq!(
            narrow,
            to_catalog_discovery_response_v1(&selector, &catalogs, now)?
        );
        Ok(())
    })?;

    let mut exported = 0;
    let signatures = db.visit_course_fts_with_signatures(None, |_| {
        exported += 1;
        Ok(())
    })?;
    assert_eq!(exported, 15 * COURSES_PER_TARGET);
    assert_eq!(signatures.corpus.row_count, exported as u64);
    assert_eq!(signatures.by_target.len(), 15);
    for target in &targets {
        assert_eq!(
            signatures.by_target[target].row_count,
            COURSES_PER_TARGET as u64
        );
        let docs = db.published_course_fts_documents(target, 1)?;
        assert_eq!(docs.len(), COURSES_PER_TARGET);
        let d = target_descriptor(target);
        for (course, counts) in [(d.heavy, [0, 0]), (d.alpha, [2, 1]), (d.beta, [1, 2])] {
            let row = docs
                .iter()
                .find(|doc| doc.key.group() == &course.group)
                .unwrap();
            assert_eq!(row.content_version, 1);
            assert_eq!(
                BM25_TOKENS.map(|token| row
                    .document
                    .split_whitespace()
                    .filter(|word| *word == token)
                    .count()),
                counts
            );
        }
    }
    Ok(())
}

fn verified_observation(db: &mut OperationalStorage, target: &TermCampusKey) -> TraceId {
    db.with_catalog_read(|read| -> StorageResult<_> {
        let state = read.state(target)?;
        read.verify_publication(target, &state)?;
        Ok(state
            .catalog
            .unwrap()
            .last_published
            .unwrap()
            .observation_id)
    })
    .unwrap()
}

fn ranked_pair(db: &mut OperationalStorage, target: &TermCampusKey) -> Vec<CourseGroupKey> {
    let tokens = CourseTextSearchTokens::try_new(BM25_TOKENS).unwrap();
    db.search_course_variants(target, 1, &tokens)
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.key.group().clone())
        .collect()
}

#[test]
fn nine_targets_support_republication_open_failure_and_selector_deselection() -> TestResult {
    let mut fixture = fixture();
    let db = &mut fixture.db;
    let now = fixture_now();
    assert!(seed_full_window(db, now, &[], 0).is_empty());
    let empty = db.published_discovery_snapshot()?;
    assert!(empty.state.last_published.is_some());
    assert!(
        empty.snapshot.terms.is_empty()
            && empty.snapshot.campuses.is_empty()
            && empty.snapshot.subjects.is_empty()
    );

    let terms = nine_target_terms();
    let targets = seed_full_window(db, now, &terms, SMALL_NOTES);
    assert_eq!(targets.len(), 9);
    assert_eq!(targets, window_targets(&terms));
    for target in &targets {
        assert_ready(db, target, 1);
    }
    let t1 = TermCampusKey::try_new("92026", "NB")?;
    let t2 = TermCampusKey::try_new("02027", "NB")?;
    let d1 = target_descriptor(&t1);
    let d2 = target_descriptor(&t2);
    assert_eq!(
        ranked_pair(db, &t1),
        [d1.alpha.group.clone(), d1.beta.group.clone()]
    );
    let first_id = verified_observation(db, &t2);
    let unchanged = publish_target_catalog(db, now, &t2, SMALL_NOTES, &[]);
    assert!(matches!(
        unchanged,
        PublishOutcome::AppliedUnchanged {
            content_version: 1,
            ..
        }
    ));
    let reissued_id = verified_observation(db, &t2);
    assert_ne!(reissued_id, first_id);
    assert_ready(db, &t2, 1);

    let extras: Vec<_> = (500..516)
        .map(|number| ExtraCourseSpec {
            subject: "845",
            number,
            section_index: 20_000 + u32::from(number),
            title: "bmalpha rankshift",
            level: "G",
            core_code: "EXTRA",
        })
        .collect();
    let rows_before = db.course_fts_corpus_signature()?.row_count;
    let changed = publish_target_catalog(db, now, &t2, SMALL_NOTES, &extras);
    assert!(matches!(
        changed,
        PublishOutcome::AppliedChanged {
            content_version: 2,
            ..
        }
    ));
    let pending = db.complete_target_snapshot_state(&t2)?;
    assert!(!pending.ready);
    assert_eq!(
        (
            pending.catalog_content_version,
            pending.open_catalog_content_version
        ),
        (2, 1)
    );
    assert!(pending.open_lkg_attempt_id.is_some());
    assert_eq!(
        db.course_fts_corpus_signature()?.row_count,
        rows_before + extras.len() as u64
    );
    assert_eq!(
        db.published_course_fts_documents(&t2, 2)?.len(),
        COURSES_PER_TARGET + extras.len()
    );
    assert_eq!(ranked_pair(db, &t1), [d1.beta.group, d1.alpha.group]);
    db.with_catalog_read(|read| -> TestResult {
        assert!(read.keyword_exists(&t2, 2, "rankshift")?);
        assert!(!read.keyword_exists(&t1, 1, "rankshift")?);
        let mut facts = BTreeSet::new();
        read.visit_filter_facts(&t2, 2, CatalogFactKind::Variant, |row| -> TestResult {
            facts.extend(project_variant_filter_values(row)?);
            Ok(())
        })?;
        for (field, value) in [
            (FilterFieldId::CourseSubject, "845"),
            (FilterFieldId::CourseNumberBand, "500"),
            (FilterFieldId::CourseCoreCode, "EXTRA"),
        ] {
            assert!(facts.contains(&(field, value.to_owned())));
        }
        Ok(())
    })?;

    let later = now + time::Duration::hours(8);
    let extra_section = SectionKey::try_new(t2.term().as_str(), t2.campus().as_str(), "20500")?;
    let open_v2 = [d2.beta.section.clone(), extra_section.clone()];
    let fresh = publish_target_open_lkg(db, later, &t2, Some(&open_v2));
    assert_eq!(
        fresh.classification,
        OpenAttemptClassification::ValidApplied
    );
    assert_ready(db, &t2, 2);
    assert_ne!(verified_observation(db, &t2), reissued_id);
    let attempt = db.open_attempt(&fresh.attempt_id)?.unwrap();
    assert_eq!(attempt.captured_catalog_content_version, 2);
    assert_eq!(attempt.rutgers_day, "2026-12-05"); // 01:00 UTC on December 6.
    assert_eq!(
        db.serving_lkg_open_index_set(&t2)?.unwrap(),
        BTreeSet::from(
            open_v2
                .each_ref()
                .map(|section| section.index().to_string())
        )
    );
    let failed_at = later + time::Duration::seconds(1);
    let context = SharedRuntimeContext::new(
        OpenCounterAudience::Local {
            run_id: attempt.run_id,
        },
        || failed_at,
        FixedRefreshPolicyProvider::new(RefreshPolicy::try_new(
            Duration::from_secs(600),
            GeneralOpenInterval::local_default(),
        )?),
    );
    let runtime = context.projection_runtime(&OpenRuntimeSnapshot::default())?;
    let last_valid = project_open_status(db, &t2, &runtime)?
        .refresh
        .last_valid_observation
        .unwrap();
    assert_eq!(
        Some(last_valid.observation_id),
        fresh.refresh_observation_id
    );
    assert_eq!(last_valid.catalog_content_version.get(), 2);

    let before = db.open_batch_state(&t2)?.unwrap();
    let failed = record_target_open_failure(db, failed_at, &t2);
    let after = db.open_batch_state(&t2)?.unwrap();
    assert_eq!(failed.classification, OpenAttemptClassification::Failed);
    assert_eq!(
        after.last_attempt_sequence,
        before.last_attempt_sequence + 1
    );
    assert_eq!(
        after.last_observation_sequence,
        before.last_observation_sequence
    );
    assert_eq!(after.lkg_attempt_id, Some(fresh.attempt_id));
    assert_eq!(after.last_attempt_id, Some(failed.attempt_id));
    assert_eq!(
        after.last_failure_error_code.as_deref(),
        Some("OPEN_TRANSIENT_HTTP")
    );
    assert_eq!(after.last_failure_http_status, Some(503));
    assert_ready(db, &t2, 2);

    let projected = project_open_status(db, &t2, &runtime)?.refresh;
    let failure = projected.latest_failure.unwrap();
    assert_eq!(failure.attempt_sequence.get(), failed.attempt_sequence);
    assert_eq!(failure.failure_class, OpenFailureClass::Http5xx);
    assert_eq!(
        projected.latest_attempt.unwrap().failure_class,
        Some(OpenFailureClass::Http5xx)
    );
    assert_eq!(projected.last_valid_observation, Some(last_valid));

    let v3_at = failed_at + time::Duration::seconds(1);
    let v3 = publish_target_catalog(db, v3_at, &t2, SMALL_NOTES, &[]);
    assert!(matches!(
        v3,
        PublishOutcome::AppliedChanged {
            content_version: 3,
            ..
        }
    ));
    let pending = db.complete_target_snapshot_state(&t2)?;
    assert!(!pending.ready);
    assert_eq!(pending.open_lkg_attempt_id, Some(fresh.attempt_id));
    assert_eq!(pending.open_catalog_content_version, 2);
    let catalog = db.serving_open_catalog_snapshot(&t2)?.unwrap();
    assert_eq!(catalog.content_version, 3);
    assert!(!catalog.sections.contains(&extra_section));
    assert_eq!(db.course_fts_corpus_signature()?.row_count, rows_before);

    // A mixed set contains both a valid section and a removed one. Reject it before beginning a pull.
    let before_rejection = db.open_batch_state(&t2)?;
    assert!(
        catch_unwind(AssertUnwindSafe(|| publish_target_open_lkg(
            db,
            v3_at,
            &t2,
            Some(&open_v2)
        )))
        .is_err()
    );
    assert_eq!(db.open_batch_state(&t2)?, before_rejection);
    let restored = publish_target_open_lkg(db, v3_at, &t2, Some(slice::from_ref(&d2.beta.section)));
    assert_eq!(restored.catalog_content_version, 3);
    assert_ready(db, &t2, 3);
    assert_eq!(
        db.serving_lkg_open_index_set(&t2)?.unwrap(),
        BTreeSet::from([d2.beta.section.index().to_string()])
    );

    let kept_terms = &terms[..2];
    let enabled: Vec<_> = targets
        .iter()
        .filter(|t| kept_terms.contains(t.term()) && *t != &t2)
        .cloned()
        .collect();
    publish_selector_discovery(db, v3_at, kept_terms, &enabled);
    let selector = db.published_discovery_snapshot()?;
    let selected = to_catalog_discovery_response_v1(&selector, &[], v3_at)?;
    assert_eq!(
        selected
            .targets
            .into_iter()
            .map(|t| t.key)
            .collect::<BTreeSet<_>>(),
        enabled.into_iter().collect()
    );
    assert!(selected.subjects.iter().all(|s| s.target != t2));
    assert_ready(db, &t2, 3);

    let outside = OffsetDateTime::parse("2050-01-02T02:00:00Z", &Rfc3339)?;
    let failure = record_target_open_failure(db, outside, &t2);
    assert_eq!(
        db.open_attempt(&failure.attempt_id)?.unwrap().rutgers_day,
        "2050-01-01"
    );
    Ok(())
}

fn transport_bytes(db: &OperationalStorage, target: &TermCampusKey) -> u64 {
    db.target_state(target)
        .unwrap()
        .unwrap()
        .last_published
        .unwrap()
        .source_bytes
        .unwrap()
}

#[test]
fn deferred_catalog_rows_match_full_projection_and_reject_damage() -> TestResult {
    let mut db = OperationalStorage::open_in_memory()?;
    let key = TermCampusKey::try_new("92026", "NB")?;
    publish_target_catalog(&mut db, fixture_now(), &key, SMALL_NOTES, &[]);
    let full = db.published_catalog_snapshot(&key)?.unwrap();
    let mut deferred = db.published_catalog_for_projection(&key)?.unwrap();
    assert_eq!(deferred.publication, full.publication);
    assert_eq!(
        to_normalized_catalog_v1(&deferred)?,
        to_normalized_catalog_v1(&full)?
    );

    let section = &mut deferred.snapshot.sections[0];
    let original = std::mem::replace(&mut section.canonical_facts, "{".to_owned());
    assert!(to_normalized_catalog_v1(&deferred).is_err());
    deferred.snapshot.sections[0].canonical_facts = original;
    deferred.snapshot.occurrences[0].canonical_facts = "{}".to_owned();
    assert!(to_normalized_catalog_v1(&deferred).is_err());
    Ok(())
}

#[test]
fn catalog_body_matches_serde_bytes_and_sizes_an_in_memory_publication() -> TestResult {
    let target = TermCampusKey::try_new("92026", "NB")?;
    let extras = [ExtraCourseSpec {
        subject: "845",
        number: 500,
        section_index: 20_500,
        title: r#"A "unitNotes":"" example at the café"#,
        level: "G",
        core_code: "EXTRA",
    }];
    let empty = catalog_body(&target, 0, &extras);
    let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&empty)?;
    let descriptor = target_descriptor(&target);
    let heavy = rows
        .iter_mut()
        .find(|row| {
            row["courseString"].as_str() == Some(descriptor.heavy.group.course_string().as_str())
        })
        .unwrap();
    assert_eq!(heavy["unitNotes"], "");
    heavy["unitNotes"] = serde_json::Value::String("n".repeat(SMALL_NOTES));
    let reference = serde_json::to_vec(&rows)?;
    let body = catalog_body(&target, SMALL_NOTES, &extras);
    assert_eq!(body.len(), empty.len() + SMALL_NOTES);
    assert!(
        body == reference,
        "Catalog transport differs from serde_json::to_vec"
    );

    let mut db = OperationalStorage::open_in_memory()?;
    publish_target_catalog(&mut db, fixture_now(), &target, SMALL_NOTES, &extras);
    let published = db.published_catalog_snapshot(&target)?.unwrap();
    assert_eq!(
        published.publication.source_content_sha256,
        Some(bcsp_rutgers_client::sha256_hex(&reference))
    );
    let normalized = to_normalized_catalog_v1(&published)?;
    assert_eq!(
        target_normalized_catalog_serialized_bytes(&mut db, &target),
        serde_json::to_vec(&normalized)?.len() as u64
    );
    Ok(())
}

#[test]
#[should_panic(expected = "Catalog fixture exceeds the decoded body limit")]
fn catalog_envelope_one_byte_over_the_limit_is_rejected() {
    let target = TermCampusKey::try_new("92026", "NB").unwrap();
    let envelope_bytes = catalog_body(&target, 0, &[]).len();
    catalog_body(&target, CATALOG_MAX_DECODED_BYTES - envelope_bytes + 1, &[]);
}

#[test]
fn capacity_notes_scale_the_catalog_estimate_across_the_local_window() {
    const MIB: u64 = 1024 * 1024;
    let start = Instant::now();
    let mut base_fixture = fixture();
    let mut sample_fixture = fixture();
    let base = &mut base_fixture.db;
    let sample = &mut sample_fixture.db;
    let now = fixture_now();
    assert_eq!(CAPACITY_NOTE_BYTES as u64, 22 * MIB);
    let terms = fifteen_target_terms(now);
    let targets = seed_full_window(base, now, &terms, 0);
    publish_selector_discovery(sample, now, &terms, &targets);
    let heavy_target = TermCampusKey::try_new("92026", "NB").unwrap();
    let mut totals = Vec::new();
    for term in &terms {
        let mut term_wire = 0;
        for target in targets.iter().filter(|target| target.term() == term) {
            let note_bytes = if target == &heavy_target {
                CAPACITY_NOTE_BYTES
            } else {
                37
            };
            publish_target_catalog(sample, now, target, note_bytes, &[]);
            publish_target_open_lkg(sample, now, target, None);
            assert_ready(sample, target, 1);
            let raw = transport_bytes(sample, target);
            let raw_base = transport_bytes(base, target);
            let zero = target_normalized_catalog_serialized_bytes(base, target);
            let measured = target_normalized_catalog_serialized_bytes(sample, target);
            assert_eq!(raw - raw_base, note_bytes as u64, "{target:?}");
            assert_eq!(measured - zero, note_bytes as u64, "{target:?}");
            // A single JSON string gains one unescaped ASCII byte per 'n'.
            // The other changed values (digests, fingerprints, and UUIDs) have fixed widths.
            let full = zero + CAPACITY_NOTE_BYTES as u64;
            assert!(raw_base + CAPACITY_NOTE_BYTES as u64 <= CATALOG_MAX_DECODED_BYTES as u64);
            assert!(full > 22 * MIB && full < 23 * MIB);
            term_wire += full;
            if target == &heavy_target {
                assert_eq!(full, measured);
                eprintln!(
                    "{}/{} transport_zero={raw_base} transport={raw} normalized_zero={zero} normalized_22mib={measured}",
                    target.term(),
                    target.campus(),
                );
            }
        }
        assert!((66 * MIB..67 * MIB).contains(&term_wire));
        assert!(512 * MIB - term_wire > 440 * MIB);
        totals.push(term_wire);
    }
    assert!((132 * MIB..134 * MIB).contains(&(totals[2] + totals[3])));
    assert!((198 * MIB..201 * MIB).contains(&totals[2..].iter().sum::<u64>()));
    assert!((330 * MIB..335 * MIB).contains(&totals.iter().sum::<u64>()));
    eprintln!(
        "Catalog JSON bytes per term {totals:?}, elapsed {:?}",
        start.elapsed()
    );
}
