#![allow(dead_code)]

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use bcsp_application::{PRODUCT_CAMPUS_CODES, product_target_keys};
use bcsp_catalog::{
    CATALOG_DERIVATION_VERSION, normalize_target, to_catalog_refresh_command,
    to_discovery_refresh_command, to_normalized_catalog_v1,
};
use bcsp_contracts::{
    CampusCode, CatalogSubjectCode, CourseGroupKey, SectionKey, TermCampusKey, TermId, TraceId,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_open::rutgers_day_at;
use bcsp_operational_storage::{
    BeginOpenPullAttemptCommand, DiscoveryPublishOutcome, EmptySnapshotDecision,
    FinishOpenPullFailureCommand, FinishOpenPullSuccessCommand, OpenCommitOutcome,
    OpenHttpAuditMetadata, OpenRequestLane, OperationalStorage, PublishOutcome,
};
use bcsp_rutgers_client::{
    CATALOG_MAX_DECODED_BYTES, DiscoverySnapshot, DiscoverySourceInput, SourceProvenance,
    decode_catalog_payload, decode_discovery_payload, sha256_hex,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub(super) const FIXTURE_NOW_RFC3339: &str = "2026-12-05T17:00:00Z";
pub(super) const CAPACITY_NOTE_BYTES: usize = 22 * 1024 * 1024;
pub(super) const COURSES_PER_TARGET: usize = 3;
pub(super) const SHARED_SUBJECT: &str = "198";
pub(super) const SELECTOR_SUBJECT_LABEL: &str = "Computer Science (Selector)";
pub(super) const SHARED_CORE_CODE: &str = "CCO";
pub(super) const SHARED_KEYWORD: &str = "algorithms";
pub(super) const ALPHA_KEYWORD: &str = "alphaonly";
pub(super) const BETA_KEYWORD: &str = "betaonly";
pub(super) const BM25_TOKENS: [&str; 2] = ["bmalpha", "bmbeta"];
pub(super) const SECONDARY_INSTRUCTOR: &str = "Grace Hopper";
pub(super) const SECONDARY_EXAM: &str = "FINAL";

pub(super) fn fixture_now() -> OffsetDateTime {
    OffsetDateTime::parse(FIXTURE_NOW_RFC3339, &Rfc3339).unwrap()
}

pub(super) fn nine_target_terms() -> Vec<TermId> {
    ["92026", "02027", "12027"]
        .map(|term| term.parse().unwrap())
        .to_vec()
}

pub(super) fn fifteen_target_terms(now: OffsetDateTime) -> Vec<TermId> {
    RutgersTermWindow::at(now, RutgersTermWindowScope::Local)
        .unwrap()
        .visible_terms()
        .iter()
        .map(|entry| entry.term().clone())
        .collect()
}

pub(super) fn product_campuses() -> [CampusCode; 3] {
    PRODUCT_CAMPUS_CODES.map(|code| code.parse().unwrap())
}

pub(super) fn window_targets(terms: &[TermId]) -> Vec<TermCampusKey> {
    terms.iter().flat_map(product_target_keys).collect()
}

pub(super) fn term_keyword(term: &TermId) -> String {
    format!("termkw{term}")
}

pub(super) fn target_keyword(target: &TermCampusKey) -> String {
    format!(
        "targetkw{}{}",
        target.term(),
        target.campus().as_str().to_ascii_lowercase()
    )
}

fn trace_id() -> TraceId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    assert!(seq < 1 << 48);
    format!("00000000-0000-4000-8000-{seq:012x}")
        .parse()
        .unwrap()
}

fn term_parts(term: &TermId) -> (usize, &'static str, u16) {
    let (code, year) = term.as_str().split_at(1);
    let (season, name) = match code {
        "0" => (0, "Winter"),
        "1" => (1, "Spring"),
        "7" => (2, "Summer"),
        "9" => (3, "Fall"),
        _ => panic!("unknown Rutgers term {term}"),
    };
    (season, name, year.parse().unwrap())
}

pub(super) struct FixtureCourse {
    pub(super) group: CourseGroupKey,
    pub(super) section: SectionKey,
    pub(super) subject: CatalogSubjectCode,
    pub(super) number: &'static str,
    pub(super) band: &'static str,
    pub(super) level: &'static str,
}

pub(super) struct TargetFixtureDescriptor {
    pub(super) heavy: FixtureCourse,
    pub(super) alpha: FixtureCourse,
    pub(super) beta: FixtureCourse,
    pub(super) core_code: String,
    pub(super) instructor: String,
    pub(super) location: String,
    pub(super) fallback_location: String,
    pub(super) exam_code: String,
}

pub(super) fn target_descriptor(target: &TermCampusKey) -> TargetFixtureDescriptor {
    let term = target.term().as_str();
    let campus = target.campus().as_str();
    let campus_index = PRODUCT_CAMPUS_CODES
        .iter()
        .position(|code| *code == campus)
        .unwrap();
    let (season, _, year) = term_parts(target.term());
    // 400..999 gives each (year, season, campus) in a 50-year span a distinct three-digit code.
    let subject = (400 + (usize::from(year % 50) * 4 + season) * 3 + campus_index).to_string();
    let course = |subject: &str, number, band, level, index| FixtureCourse {
        group: CourseGroupKey::try_new(term, campus, &format!("01:{subject}:{number}")).unwrap(),
        section: SectionKey::try_new(term, campus, index).unwrap(),
        subject: subject.parse().unwrap(),
        number,
        band,
        level,
    };
    TargetFixtureDescriptor {
        heavy: course(SHARED_SUBJECT, "340", "300", "U", "10003"),
        alpha: course(SHARED_SUBJECT, "111", "100", "U", "10001"),
        beta: course(&subject, "220", "200", "G", "10002"),
        core_code: format!("CC{term}{campus}"),
        instructor: format!("Ada Lovelace {term} {campus}"),
        location: format!("LOC{term}{campus}"),
        fallback_location: format!("HALL{term}{campus}"),
        exam_code: format!("EX{term}{campus}"),
    }
}

pub(super) fn publish_selector_discovery(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    terms: &[TermId],
    enabled: &[TermCampusKey],
) -> DiscoveryPublishOutcome {
    let stamp = now.format(&Rfc3339).unwrap();
    let terms: Vec<_> = terms
        .iter()
        .map(|term| {
            let (_, name, year) = term_parts(term);
            json!({
                "termId": term, "year": year, "termCode": &term.as_str()[..1],
                "display": format!("{name} {year}"), "published": true
            })
        })
        .collect();
    let campuses: Vec<_> = product_campuses()
        .into_iter()
        .zip(["New Brunswick", "Newark", "Camden"])
        .map(|(code, display)| json!({"campusCode": code, "display": display, "enabled": true}))
        .collect();
    let targets: Vec<_> = enabled
        .iter()
        .map(|key| {
            json!({
                "termId": key.term(), "campusCode": key.campus(), "enabled": true
            })
        })
        .collect();
    let subjects: Vec<_> = enabled
        .iter()
        .map(|key| {
            json!({
                "termId": key.term(), "campusCode": key.campus(), "subjectCode": SHARED_SUBJECT,
                "display": SELECTOR_SUBJECT_LABEL, "enabled": true
            })
        })
        .collect();
    let body = serde_json::to_vec(&json!({
        "sourceVersion": "fixture-v1", "terms": terms, "campuses": campuses,
        "targets": targets, "subjects": subjects
    }))
    .unwrap();
    let selector = DiscoverySourceInput::selector(
        decode_discovery_payload(&body).unwrap(),
        SourceProvenance::from_body("SELECTOR_FIXTURE", &stamp, &body),
    );
    let snapshot = DiscoverySnapshot::try_from_bundle(vec![selector]).unwrap();
    let command = to_discovery_refresh_command(&snapshot, trace_id(), &stamp, &stamp).unwrap();
    db.apply_discovery_refresh(command).unwrap()
}

/// Adds one searchable course and section. Reusing their identities allows edits on republication.
pub(super) struct ExtraCourseSpec<'a> {
    pub(super) subject: &'a str,
    pub(super) number: u16,
    pub(super) section_index: u32,
    pub(super) title: &'a str,
    pub(super) level: &'a str,
    pub(super) core_code: &'a str,
}

fn catalog_rows(target: &TermCampusKey, extras: &[ExtraCourseSpec<'_>]) -> Vec<Value> {
    let d = target_descriptor(target);
    let campus = target.campus();
    let course = |c: &FixtureCourse, label: &str, title: &str, core: &str, section: Value| {
        json!({
            "campusCode": campus, "subject": c.subject, "subjectDescription": label,
            "courseNumber": c.number, "courseString": c.group.course_string(), "level": c.level,
            "title": title, "unitNotes": "",
            "coreCodes": [{"coreCode": core, "coreCodeDescription": core}],
            "sections": [section]
        })
    };
    let section = |c: &FixtureCourse| {
        json!({
            "campusCode": campus, "index": c.section.index(), "number": "01",
            "sectionCourseType": "T", "meetingTimes": []
        })
    };
    let heavy = course(
        &d.heavy,
        "Computer Science",
        "Catalog notes",
        SHARED_CORE_CODE,
        section(&d.heavy),
    );

    let meeting = json!({
        "meetingDay": "M", "meetingModeCode": "02",
        "startTimeMilitary": "0900", "endTimeMilitary": "1020"
    });
    let mut alpha_section = section(&d.alpha);
    let mut alpha_meeting = meeting.clone();
    alpha_meeting["campusLocation"] = json!(d.location);
    alpha_section["meetingTimes"] = json!([alpha_meeting]);
    alpha_section["examCode"] = json!(d.exam_code);
    alpha_section["instructors"] = json!([{"name": d.instructor}]);
    let mut beta_section = section(&d.beta);
    let mut beta_meeting = meeting;
    beta_meeting["campusName"] = json!(d.fallback_location);
    beta_section["meetingTimes"] = json!([beta_meeting]);
    beta_section["examCodeText"] = json!(SECONDARY_EXAM);
    beta_section["instructors"] = json!([{"name": SECONDARY_INSTRUCTOR}]);

    // Both rows match the literal AND query. Equal document lengths and opposite
    // term frequencies let extra documents on another term reverse their BM25 order.
    let common = format!(
        "{SHARED_KEYWORD} {} {}",
        term_keyword(target.term()),
        target_keyword(target)
    );
    let [a, b] = BM25_TOKENS;
    let alpha = course(
        &d.alpha,
        "Computer Science",
        &format!("{common} {ALPHA_KEYWORD} {a} {a} {b}"),
        SHARED_CORE_CODE,
        alpha_section,
    );
    let beta = course(
        &d.beta,
        "Catalog Studies",
        &format!("{common} {BETA_KEYWORD} {a} {b} {b}"),
        &d.core_code,
        beta_section,
    );
    let mut rows = vec![heavy, alpha, beta];
    rows.extend(extras.iter().map(|spec| {
        let number = format!("{:03}", spec.number);
        let label = if spec.subject == SHARED_SUBJECT {
            "Computer Science"
        } else {
            "Catalog Studies"
        };
        json!({
            "campusCode": campus, "subject": spec.subject, "subjectDescription": label,
            "courseNumber": number, "courseString": format!("01:{}:{number}", spec.subject),
            "title": spec.title, "unitNotes": "", "level": spec.level,
            "coreCodes": [{"coreCode": spec.core_code, "coreCodeDescription": spec.core_code}],
            "sections": [{
                "campusCode": campus, "index": format!("{:05}", spec.section_index),
                "number": "01", "meetingTimes": []
            }]
        })
    }));
    rows
}

pub(super) fn catalog_body(
    target: &TermCampusKey,
    note_bytes: usize,
    extras: &[ExtraCourseSpec<'_>],
) -> Vec<u8> {
    let envelope = serde_json::to_vec(&catalog_rows(target, extras)).unwrap();
    let body_len = envelope
        .len()
        .checked_add(note_bytes)
        .filter(|len| *len <= CATALOG_MAX_DECODED_BYTES)
        .expect("Catalog fixture exceeds the decoded body limit");
    if note_bytes == 0 {
        return envelope;
    }

    // The heavy course is the first row. Insert ASCII directly between the quotes
    // of its serialized empty unitNotes, leaving every other byte in serde's order.
    const EMPTY_NOTES: &[u8] = br#""unitNotes":"""#;
    let field = envelope
        .windows(EMPTY_NOTES.len())
        .position(|window| window == EMPTY_NOTES)
        .expect("heavy course has an empty unitNotes field");
    let (prefix, suffix) = envelope.split_at(field + EMPTY_NOTES.len() - 1);
    let mut body = Vec::with_capacity(body_len);
    body.extend_from_slice(prefix);
    body.resize(prefix.len() + note_bytes, b'n');
    body.extend_from_slice(suffix);
    body
}

pub(super) fn publish_target_catalog(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    target: &TermCampusKey,
    note_bytes: usize,
    extras: &[ExtraCourseSpec<'_>],
) -> PublishOutcome {
    let stamp = now.format(&Rfc3339).unwrap();
    let body = catalog_body(target, note_bytes, extras);
    assert!(body.len() <= CATALOG_MAX_DECODED_BYTES);
    let courses = decode_catalog_payload(&body).unwrap();
    let source = SourceProvenance::from_body("CATALOG_FIXTURE", &stamp, &body);
    drop(body);
    let normalized = normalize_target(target.clone(), courses, source).unwrap();
    let command = to_catalog_refresh_command(&normalized, trace_id(), &stamp, &stamp).unwrap();
    drop(normalized);
    db.apply_catalog_refresh(
        command,
        EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
        CATALOG_DERIVATION_VERSION,
    )
    .unwrap()
}

fn begin_open(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    target: &TermCampusKey,
    version: u64,
) -> TraceId {
    let attempt_id = trace_id();
    db.begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
        attempt_id,
        run_id: trace_id(),
        target: target.clone(),
        captured_catalog_content_version: version,
        rutgers_day: rutgers_day_at(now).unwrap(),
        started_at: now.format(&Rfc3339).unwrap(),
        lane: OpenRequestLane::General,
        requested_interval_seconds: Some(30),
        effective_interval_seconds: Some(30),
        schedule_lag_ms: None,
    })
    .unwrap();
    attempt_id
}

/// Opens the supplied published sections, or just the alpha section by default.
pub(super) fn publish_target_open_lkg(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    target: &TermCampusKey,
    open_sections: Option<&[SectionKey]>,
) -> OpenCommitOutcome {
    let mut sections = open_sections.map_or_else(
        || vec![target_descriptor(target).alpha.section],
        <[_]>::to_vec,
    );
    let catalog = db
        .serving_open_catalog_snapshot(target)
        .unwrap()
        .expect("published Catalog");
    for section in &sections {
        assert!(
            catalog.sections.contains(section),
            "section {section} is absent from {target:?} Catalog v{}",
            catalog.content_version
        );
    }
    let body =
        serde_json::to_vec(&sections.iter().map(SectionKey::index).collect::<Vec<_>>()).unwrap();
    let source_value_count = sections.len() as u64;
    sections.sort_unstable();
    sections.dedup();
    let attempt_id = begin_open(db, now, target, catalog.content_version);
    let outcome = db
        .finish_open_pull_success(FinishOpenPullSuccessCommand {
            attempt_id,
            completed_at: now.format(&Rfc3339).unwrap(),
            open_sections: sections,
            source_value_count,
            watched_sections: vec![],
            http: OpenHttpAuditMetadata {
                http_status: Some(200),
                decoded_bytes: Some(body.len() as u64),
                decoded_body_sha256: Some(sha256_hex(&body)),
                content_type: Some("application/json".into()),
                ..Default::default()
            },
            gate_hold: false,
            gate_catalog_set_identity: None,
        })
        .unwrap();
    assert_eq!(outcome.orphan_count, 0);
    assert!(
        outcome.observation_commit.is_some(),
        "{target:?}: {outcome:?}"
    );
    outcome
}

pub(super) fn record_target_open_failure(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    target: &TermCampusKey,
) -> OpenCommitOutcome {
    let version = db
        .complete_target_snapshot_state(target)
        .unwrap()
        .catalog_content_version;
    let attempt_id = begin_open(db, now, target, version);
    db.finish_open_pull_failure(&FinishOpenPullFailureCommand {
        attempt_id,
        completed_at: now.format(&Rfc3339).unwrap(),
        http: OpenHttpAuditMetadata {
            http_status: Some(503),
            ..Default::default()
        },
        error_code: "OPEN_TRANSIENT_HTTP".into(),
        diagnostic_token: None,
    })
    .unwrap()
}

pub(super) fn seed_full_window(
    db: &mut OperationalStorage,
    now: OffsetDateTime,
    terms: &[TermId],
    note_bytes: usize,
) -> Vec<TermCampusKey> {
    let targets = window_targets(terms);
    publish_selector_discovery(db, now, terms, &targets);
    for target in &targets {
        let catalog = publish_target_catalog(db, now, target, note_bytes, &[]);
        let version = match catalog {
            PublishOutcome::AppliedChanged {
                content_version, ..
            }
            | PublishOutcome::AppliedUnchanged {
                content_version, ..
            } => content_version,
            other => panic!("unexpected Catalog outcome for {target:?}: {other:?}"),
        };
        let open = publish_target_open_lkg(db, now, target, None);
        assert_eq!(open.catalog_content_version, version);
    }
    targets
}

struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts serialized bytes of the published projection without buffering its JSON.
pub(super) fn target_normalized_catalog_serialized_bytes(
    db: &mut OperationalStorage,
    target: &TermCampusKey,
) -> u64 {
    let normalized = {
        let published = db.published_catalog_snapshot(target).unwrap().unwrap();
        to_normalized_catalog_v1(&published).unwrap()
    };
    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, &normalized).unwrap();
    count.0
}
