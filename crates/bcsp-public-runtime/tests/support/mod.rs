#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use bcsp_contracts::{
    CourseGroupKey, CourseVariantKey, SectionKey, TermCampusKey, TermId, TraceId,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_operational_storage::{
    BeginOpenPullAttemptCommand, CatalogRefreshCommand, CatalogSnapshot, DiscoveredCampus,
    DiscoveredSubject, DiscoveredTerm, DiscoveryRefreshCommand, DiscoverySnapshot,
    DiscoverySourceKind, DiscoverySourceVersion, EmptySnapshotDecision,
    FinishOpenPullSuccessCommand, OpenCacheStatus, OpenHttpAuditMetadata, OpenRequestLane,
    OperationalStorage, StoredCourseGroup, StoredCourseVariant, StoredOccurrence, StoredSection,
    catalog_content_sha256_v1,
};
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const COURSE: &str = "01:198:111";
pub const INDEX: &str = "10001";
const TITLE: &str = "Seeded Algorithms";
// V1 canonical digests of the title identity, course facts and section facts below.
const FINGERPRINT: &str = "v1:973f83e607df154aac212ce576effe0f398692eca60d84bb4163b34eb42a6f2e";
const VARIANT_HASH: &str = "772585421ea8cbb899713b69c10c3b6ae0e720527140b4888d5bf12bb2b3af5e";
const SECTION_HASH: &str = "5363b8eb970b33db506423e2846cdb1fd8cb860a25e0c9af38f16ab6e55ef1fd";

fn trace(suffix: u64) -> TraceId {
    format!("00000000-0000-4000-8000-{suffix:012x}")
        .parse()
        .unwrap()
}

fn selector(
    terms: &[TermId],
    targets: &[TermCampusKey],
    subject: Option<(&str, &str)>,
    timestamp: &str,
) -> DiscoverySnapshot {
    let source_digest = "a".repeat(64);
    let source_id = format!("selector:{source_digest}");
    let selected = json!({"state": "VALUE", "value": true});
    let missing = json!({"state": "MISSING"});
    DiscoverySnapshot {
        sources: vec![DiscoverySourceVersion {
            source_version_id: source_id.clone(),
            source_kind: DiscoverySourceKind::Selector,
            source_identity: "RUTGERS_SELECTOR".into(),
            content_sha256: source_digest,
            canonical_facts: json!({
                "schema": "discovery-source-v1",
                "reportedSourceVersion": missing,
            }),
            observed_at: timestamp.to_owned(),
        }],
        terms: terms
            .iter()
            .map(|term| DiscoveredTerm {
                term_id: term.clone(),
                year: None,
                term_code: None,
                display_name: None,
                published: Some(true),
                canonical_facts: json!({
                    "schema": "discovery-term-v1", "display": missing, "published": selected,
                }),
                source_version_id: source_id.clone(),
            })
            .collect(),
        campuses: targets
            .iter()
            .map(|target| DiscoveredCampus {
                target: target.clone(),
                display_name: None,
                category: None,
                enabled: Some(true),
                canonical_facts: json!({
                    "schema": "discovery-campus-v1", "campusDisplay": missing,
                    "campusEnabled": selected, "targetEnabled": selected,
                }),
                source_version_id: source_id.clone(),
            })
            .collect(),
        subjects: targets
            .iter()
            .filter_map(|target| {
                let (code, label) = subject?;
                Some(DiscoveredSubject {
                    term_id: target.term().clone(),
                    campus_code: target.campus().clone(),
                    subject_code: code.into(),
                    display_name: Some(label.into()),
                    enabled: Some(true),
                    canonical_facts: json!({
                        "schema": "discovery-subject-v1",
                        "display": {"state": "VALUE", "value": label}, "enabled": selected,
                    }),
                    source_version_id: source_id.clone(),
                })
            })
            .collect(),
    }
}

pub fn seed(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    now: OffsetDateTime,
) -> SectionKey {
    let timestamp = now.format(&Rfc3339).unwrap();
    storage
        .apply_discovery_refresh(DiscoveryRefreshCommand {
            observation_id: trace(1),
            started_at: timestamp.clone(),
            completed_at: timestamp.clone(),
            snapshot: selector(
                std::slice::from_ref(target.term()),
                std::slice::from_ref(target),
                None,
                &timestamp,
            ),
        })
        .expect("publish selector");

    let group =
        CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), COURSE).unwrap();
    let variant = CourseVariantKey::try_new(group.clone(), FINGERPRINT).unwrap();
    let section =
        SectionKey::try_new(target.term().as_str(), target.campus().as_str(), INDEX).unwrap();
    let snapshot = CatalogSnapshot {
        course_groups: vec![StoredCourseGroup {
            key: group,
            canonical_facts: json!({
                "schema": "catalog-group-v1",
                "courseString": COURSE,
                "variantFingerprints": [FINGERPRINT],
            }),
        }],
        course_variants: vec![StoredCourseVariant {
            key: variant.clone(),
            subject_code: Some("198".into()),
            course_number: None,
            title: Some(TITLE.into()),
            description: None,
            credits_summary: None,
            supplement: None,
            search_document: TITLE.into(),
            canonical_sha256: VARIANT_HASH.into(),
            raw_multiplicity: 1,
            canonical_facts: json!({"courseString":COURSE,"subject":"198","title":TITLE}),
        }],
        sections: vec![StoredSection {
            key: section.clone(),
            variant_key: variant,
            section_number: Some("01".into()),
            catalog_status: None,
            section_course_type: None,
            delivery_modality: "UNKNOWN".into(),
            synchronicity: "UNKNOWN".into(),
            canonical_facts: json!({"index":INDEX,"number":"01","meetingTimes":[]}),
            canonical_sha256: SECTION_HASH.into(),
        }],
        ..Default::default()
    };
    publish_catalog(
        storage,
        target,
        &timestamp,
        trace(2),
        snapshot,
        VARIANT_HASH,
        64,
    );
    publish_open(
        storage,
        &section,
        now,
        trace(3),
        trace(4),
        OpenHttpAuditMetadata {
            http_status: Some(200),
            cache_status: Some(OpenCacheStatus::Miss),
            decoded_bytes: Some(9),
            decoded_body_sha256: Some("b".repeat(64)),
            content_type: Some("application/json".into()),
            ..Default::default()
        },
    );
    section
}

fn publish_catalog(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    timestamp: &str,
    observation_id: TraceId,
    snapshot: CatalogSnapshot,
    source_sha256: &str,
    source_bytes: u64,
) {
    storage
        .apply_catalog_refresh(
            CatalogRefreshCommand {
                observation_id,
                target: target.clone(),
                started_at: timestamp.into(),
                completed_at: timestamp.into(),
                source_content_sha256: source_sha256.into(),
                source_bytes,
                raw_payload: None,
                semantic_content_sha256: catalog_content_sha256_v1(target, &snapshot).unwrap(),
                snapshot,
            },
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_application::CATALOG_DERIVATION_VERSION,
        )
        .expect("publish catalog");
}

fn publish_open(
    storage: &mut OperationalStorage,
    section: &SectionKey,
    now: OffsetDateTime,
    attempt_id: TraceId,
    run_id: TraceId,
    http: OpenHttpAuditMetadata,
) {
    let timestamp = now.format(&Rfc3339).unwrap();
    let target = section.target();
    let catalog_version = storage
        .target_state(&target)
        .unwrap()
        .expect("published Catalog for this Open pull")
        .current_content_version;
    storage
        .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            attempt_id,
            run_id,
            target,
            captured_catalog_content_version: catalog_version,
            rutgers_day: bcsp_open::rutgers_day_at(now).unwrap(),
            started_at: timestamp.clone(),
            lane: OpenRequestLane::General,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(30),
            schedule_lag_ms: Some(0),
        })
        .unwrap();
    storage
        .finish_open_pull_success(FinishOpenPullSuccessCommand {
            attempt_id,
            completed_at: timestamp,
            open_sections: vec![section.clone()],
            source_value_count: 1,
            watched_sections: vec![],
            gate_hold: false,
            gate_catalog_set_identity: None,
            http,
        })
        .expect("publish Open state");
}

// Catalog V1 hashes the compact, sorted JSON in add_course after the
// bcsp-catalog/<domain>/v1 NUL prefix. Only title and level enter the fingerprint
// for these courses. The Open body digest covers the JSON array containing the index.
#[derive(Clone, Copy)]
pub struct CourseSpec {
    pub subject: &'static str,
    pub number: &'static str,
    pub label: &'static str,
    pub title: &'static str,
    pub level: &'static str,
    pub core: &'static str,
    pub index: &'static str,
    pub instructor: &'static str,
    pub location: &'static str,
    pub campus_name: &'static str,
    pub exam: &'static str,
    fingerprint: &'static str,
    variant_sha256: &'static str,
    section_sha256: &'static str,
    occurrence_sha256: &'static str,
    open_body_sha256: &'static str,
}

const FOUNDATIONS: CourseSpec = CourseSpec {
    subject: "198",
    number: "101",
    label: "Computer Science",
    title: "Atlas Foundations",
    level: "U",
    core: "CCO",
    index: "10001",
    instructor: "Lovelace",
    location: "BUS",
    campus_name: "Busch",
    exam: "A",
    fingerprint: "v1:ae242b962782cd9c15582fb79183c01b9b9f1f0ad90b00e1a2782efc95bc84ad",
    variant_sha256: "37245508c7a4a42259311125a2e5ccf29724bc732580a475216b41e1888aa63a",
    section_sha256: "824a957d4f6ca5a0cc8fcb9153a78c5422164fb12014839e2a0cd2a7000ad3dc",
    occurrence_sha256: "05a4334df1087a25eb594a674ab063e8148eac1f06c625b0750085a2b28bc71d",
    open_body_sha256: "94125224cee777eed8cfd068203c38a436761f49e6ebbfe0b8dda52f4b923b1d",
};

const TIDES: CourseSpec = CourseSpec {
    subject: "640",
    number: "221",
    label: "Mathematics",
    title: "Atlas Atlas Atlas Estuary Tides",
    level: "U",
    core: "QRM",
    index: "20001",
    instructor: "Noether",
    location: "HILL",
    campus_name: "Hill Center",
    exam: "M",
    fingerprint: "v1:deafab61000fe6a2337c6507cef0f3d372b949b1bdab05fee837599a5c0d5e0f",
    variant_sha256: "7eb0226352a37dcad9ae0f1cde47e08edccb363df03469ff5f082c0d72ea458e",
    section_sha256: "c1041849181d19a8ebfcebd01e98930559dfed8fb3e2b39e2af203cb6a2b169e",
    occurrence_sha256: "356c2c72d71bf0b7a1cca2cb15c687eef247c89e1617774a42d5182409a0563d",
    open_body_sha256: "1c74f5a5141a1b64abaacbbae804f98b8badf1c81064d615b32c357865a15e32",
};

const DELTA: CourseSpec = CourseSpec {
    subject: "450",
    number: "315",
    label: "Geography",
    title: "Atlas Atlas Atlas Estuary Delta",
    level: "U",
    core: "SCL",
    index: "30001",
    instructor: "Carson",
    location: "RIV",
    campus_name: "River Hall",
    exam: "D",
    fingerprint: "v1:2727a5365892de0a8ee616ec6666f278dc42a3a0443b4513afbf81ef1d8603df",
    variant_sha256: "a0203525459c4f230857e9942254e62563e7d556016df885b4007ba8466f1807",
    section_sha256: "7601f7545cc25c24f682c259c50ebc46fa633c3207fc4f9901825c48b8c03be1",
    occurrence_sha256: "02b43434af012377527178bd02eb9271906a614cd6dba8f2cea1ff17632da060",
    open_body_sha256: "98a57cb69d2df83d62e8153a3a6b01f5cf5e52b943b65d9f519ebb149b12ac3a",
};

const PULSAR: CourseSpec = CourseSpec {
    subject: "750",
    number: "412",
    label: "Physics",
    title: "Atlas Atlas Atlas Nebula Pulsar",
    level: "G",
    core: "NS",
    index: "40001",
    instructor: "Bell",
    location: "OBS",
    campus_name: "Observatory",
    exam: "P",
    fingerprint: "v1:c6d07b6c0e841fdfa13078552453201eeb0837d3adf3ba6fe75358072a3d0610",
    variant_sha256: "ee0692781762a653572a158695cd1ac6bc85b8e13607c5942865a2a3a7b27693",
    section_sha256: "f2e3ba6f1bb916c65c51f7d8345c19f075975d28ae22378c8ffd7c865d716dd4",
    occurrence_sha256: "b2d83eefa9edf37b3da1973f6aeaaa9968435ab618534e69197cbd852f6e0964",
    open_body_sha256: "4f1e04b72cb08366e7fa04ffb406ec86832416dce17a1ca1de6a40c53066c32a",
};

const QUARTZ: CourseSpec = CourseSpec {
    subject: "460",
    number: "525",
    label: "Geology",
    title: "Atlas Atlas Atlas Nebula Quartz",
    level: "G",
    core: "QR",
    index: "50001",
    instructor: "Hutton",
    location: "GEO",
    campus_name: "Geology Hall",
    exam: "Q",
    fingerprint: "v1:71b51507cb8c6df3f86b6642c802f2b7407baedcfa1881a6f865a64e0eaa5e80",
    variant_sha256: "aaf907235eb4c5733fac43e7804e7945380fdc1a3a097527da449fd34a413829",
    section_sha256: "613d8f0d42acfc6bde4e017ee2523aa0ca667ec6d5e61e5d48f05e7ddba7098d",
    occurrence_sha256: "5aeadb8b8779306027b2ed76ad775c2ed8851bc14f5c22898dfb27ec64731c6d",
    open_body_sha256: "b0f18ce7646a6da87be94d3986df5d73704341f10d555b3fede21361378752c1",
};

const GRADUATE_FOUNDATIONS: CourseSpec = CourseSpec {
    level: "G",
    fingerprint: "v1:05cd8dec8fad92d3f9a54b9b265acbd5a7c19c735a1596d2f691c12189c5e379",
    variant_sha256: "471a23b0c2a57977fff8cabdedad34425d98cf3291ae4481fa0f9394dcfad3dd",
    ..FOUNDATIONS
};

pub const SELECTOR_SUBJECT_LABEL: &str = "Computer Science (Selector)";

pub struct SeededCourse {
    pub spec: &'static CourseSpec,
    pub group: CourseGroupKey,
    pub section: SectionKey,
}

pub struct SeededTarget {
    pub key: TermCampusKey,
    pub keyword: &'static str,
    pub common: SeededCourse,
    pub specialty: SeededCourse,
    pub open: SectionKey,
}

impl SeededTarget {
    pub fn courses(&self) -> [&SeededCourse; 2] {
        [&self.common, &self.specialty]
    }
}

pub struct SeededTerm {
    pub term: TermId,
    pub keyword: &'static str,
    pub targets: [SeededTarget; 2],
}

fn add_course(
    catalog: &mut CatalogSnapshot,
    target: &TermCampusKey,
    spec: &'static CourseSpec,
) -> SeededCourse {
    let term = target.term().as_str();
    let campus = target.campus().as_str();
    let course_string = format!("01:{}:{}", spec.subject, spec.number);
    let group = CourseGroupKey::try_new(term, campus, &course_string).unwrap();
    let variant = CourseVariantKey::try_new(group.clone(), spec.fingerprint).unwrap();
    let section = SectionKey::try_new(term, campus, spec.index).unwrap();
    let meeting = json!({
        "campusLocation": spec.location, "campusName": spec.campus_name, "meetingModeCode": "02",
        "meetingDay": "M", "startTimeMilitary": "0900", "endTimeMilitary": "1020",
    });
    catalog.course_groups.push(StoredCourseGroup {
        key: group.clone(),
        canonical_facts: json!({"schema": "catalog-group-v1", "courseString": course_string,
                                "variantFingerprints": [spec.fingerprint]}),
    });
    catalog.course_variants.push(StoredCourseVariant {
        key: variant.clone(),
        subject_code: Some(spec.subject.into()),
        course_number: Some(spec.number.into()),
        title: Some(spec.title.into()),
        description: None,
        credits_summary: None,
        supplement: None,
        search_document: spec.title.into(),
        canonical_sha256: spec.variant_sha256.into(),
        raw_multiplicity: 1,
        canonical_facts: json!({
            "courseString": course_string, "subject": spec.subject, "subjectDescription": spec.label,
            "courseNumber": spec.number, "title": spec.title, "level": spec.level,
            "coreCodes": [{"coreCode": spec.core, "coreCodeDescription": spec.label}],
        }),
    });
    catalog.sections.push(StoredSection {
        key: section.clone(),
        variant_key: variant,
        section_number: Some("01".into()),
        catalog_status: None,
        section_course_type: Some("T".into()),
        delivery_modality: "ON_CAMPUS_OR_IN_PERSON".into(),
        synchronicity: "SYNC".into(),
        canonical_facts: json!({
            "index": spec.index, "number": "01", "sectionCourseType": "T", "meetingTimes": [meeting],
            "instructors": [{"name": spec.instructor}], "examCode": spec.exam,
            "examCodeText": format!("{} exam", spec.label),
        }),
        canonical_sha256: spec.section_sha256.into(),
    });
    catalog.occurrences.push(StoredOccurrence {
        section_key: section.clone(),
        occurrence_key: format!("0000000000-{}", spec.occurrence_sha256),
        ordinal: 0,
        weekday: Some("M".into()),
        start_minute: Some(540),
        end_minute: Some(620),
        time_knowledge: "KNOWN".into(),
        requiredness: "UNKNOWN_REQUIREDNESS".into(),
        occurrence_kind: "SCHEDULED".into(),
        evidence: "PHYSICAL".into(),
        normalization_reason: "SCHEDULED_DAY_TIME".into(),
        modality: "ON_CAMPUS_OR_IN_PERSON".into(),
        synchronicity: "SYNC".into(),
        location: Some(spec.location.into()),
        building: None,
        room: None,
        raw_sha256: spec.occurrence_sha256.into(),
        canonical_facts: meeting,
    });
    SeededCourse {
        spec,
        group,
        section,
    }
}

fn next_id() -> TraceId {
    static NEXT: AtomicU64 = AtomicU64::new(10);
    trace(NEXT.fetch_add(1, Ordering::Relaxed))
}

pub fn publish_open_section(
    storage: &mut OperationalStorage,
    course: &SeededCourse,
    now: OffsetDateTime,
) {
    let now = now.replace_nanosecond(0).unwrap();
    publish_open(
        storage,
        &course.section,
        now,
        next_id(),
        next_id(),
        OpenHttpAuditMetadata {
            http_status: Some(200),
            cache_status: Some(OpenCacheStatus::Miss),
            decoded_bytes: Some(serde_json::to_vec(&[course.spec.index]).unwrap().len() as u64),
            decoded_body_sha256: Some(course.spec.open_body_sha256.into()),
            content_type: Some("application/json".into()),
            ..Default::default()
        },
    );
}

pub fn seed_public_window(
    storage: &mut OperationalStorage,
    now: OffsetDateTime,
) -> [SeededTerm; 3] {
    let now = now.replace_nanosecond(0).unwrap();
    let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Public).unwrap();
    let terms: [TermId; 3] = std::array::from_fn(|i| window.visible_terms()[i].term().clone());
    let campuses = ["NB", "NK"];
    let targets = terms
        .each_ref()
        .map(|term| campuses.map(|campus| TermCampusKey::try_new(term.as_str(), campus).unwrap()));
    let timestamp = now.format(&Rfc3339).unwrap();
    storage
        .apply_discovery_refresh(DiscoveryRefreshCommand {
            observation_id: next_id(),
            started_at: timestamp.clone(),
            completed_at: timestamp.clone(),
            snapshot: selector(
                &terms,
                targets.as_flattened(),
                Some((FOUNDATIONS.subject, SELECTOR_SUBJECT_LABEL)),
                &timestamp,
            ),
        })
        .expect("publish joint Public selector");

    // Source digests and byte counts cover each compact upstream two-course JSON array.
    let catalogs = [
        [
            (
                "tides",
                &TIDES,
                "b300d81d03da63acb0d1dae8b1fd6ed3d78a0e82d51a7a4207e5fd84dfcb58a8",
                1076,
            ),
            (
                "delta",
                &DELTA,
                "ed77832c2c3b7f2752f5d0e61d95c6e66cce3722186ad7901d4cdcc20f4a7117",
                1067,
            ),
        ],
        [
            (
                "pulsar",
                &PULSAR,
                "3bc8d8a437121e7fb61984db658b549025816e14e757b8b5a7f05481b6e4132a",
                1059,
            ),
            (
                "quartz",
                &QUARTZ,
                "9b0c4da70a686e3d521add67b10d828e1736832302471212232219d5d5aac189",
                1062,
            ),
        ],
    ];
    std::array::from_fn(|i| {
        // Reuse the undergraduate catalog at offset 2 to test identical courses in distinct terms.
        let catalog_index = i % catalogs.len();
        let common = [&FOUNDATIONS, &GRADUATE_FOUNDATIONS][catalog_index];
        SeededTerm {
            term: terms[i].clone(),
            keyword: ["estuary", "nebula"][catalog_index],
            targets: std::array::from_fn(|j| {
                let key = targets[i][j].clone();
                let (keyword, spec, digest, bytes) = catalogs[catalog_index][j];
                let mut catalog = CatalogSnapshot::default();
                let common = add_course(&mut catalog, &key, common);
                if key.term() == window.next_term() && key.campus().as_str() == "NK" {
                    // Version 1 of this fixture contains only graduate Foundations.
                    publish_catalog(
                        storage,
                        &key,
                        &timestamp,
                        next_id(),
                        catalog.clone(),
                        "d0f8ee448f598344321def34c4612e2f62d310b15d22ba87307984eb5c4d039e",
                        536,
                    );
                }
                let specialty = add_course(&mut catalog, &key, spec);
                publish_catalog(storage, &key, &timestamp, next_id(), catalog, digest, bytes);
                let open = specialty.section.clone();
                publish_open_section(storage, &specialty, now);
                SeededTarget {
                    key,
                    keyword,
                    common,
                    specialty,
                    open,
                }
            }),
        }
    })
}

pub fn document_bootstrap(html: &str) -> serde_json::Value {
    let bootstrap = html
        .split_once(r#"id="bcsp-bootstrap""#)
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    serde_json::from_str(bootstrap).unwrap()
}

pub fn module_asset(html: &str) -> &str {
    let module = html
        .split_once(r#"type="module""#)
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .0;
    module
        .split_once(r#"src=""#)
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}
