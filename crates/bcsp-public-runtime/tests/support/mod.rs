use bcsp_contracts::{CourseGroupKey, CourseVariantKey, SectionKey, TermCampusKey, TraceId};
use bcsp_operational_storage::{
    BeginOpenPullAttemptCommand, CatalogRefreshCommand, CatalogSnapshot, DiscoveredCampus,
    DiscoveredTerm, DiscoveryRefreshCommand, DiscoverySnapshot, DiscoverySourceKind,
    DiscoverySourceVersion, EmptySnapshotDecision, FinishOpenPullSuccessCommand, OpenCacheStatus,
    OpenHttpAuditMetadata, OpenRequestLane, OperationalStorage, StoredCourseGroup,
    StoredCourseVariant, StoredSection, catalog_content_sha256_v1,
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

fn trace(suffix: u8) -> TraceId {
    format!("00000000-0000-4000-8000-{suffix:012x}")
        .parse()
        .unwrap()
}

pub fn seed(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    now: OffsetDateTime,
) -> SectionKey {
    let timestamp = now.format(&Rfc3339).unwrap();
    let source_digest = "a".repeat(64);
    let source_id = format!("selector:{source_digest}");
    let selected = json!({"state": "VALUE", "value": true});
    let missing = json!({"state": "MISSING"});
    let discovery = DiscoverySnapshot {
        sources: vec![DiscoverySourceVersion {
            source_version_id: source_id.clone(),
            source_kind: DiscoverySourceKind::Selector,
            source_identity: "RUTGERS_SELECTOR".into(),
            content_sha256: source_digest,
            canonical_facts: json!({
                "schema": "discovery-source-v1",
                "reportedSourceVersion": missing,
            }),
            observed_at: timestamp.clone(),
        }],
        terms: vec![DiscoveredTerm {
            term_id: target.term().clone(),
            year: None,
            term_code: None,
            display_name: None,
            published: Some(true),
            canonical_facts: json!({
                "schema": "discovery-term-v1", "display": missing, "published": selected,
            }),
            source_version_id: source_id.clone(),
        }],
        campuses: vec![DiscoveredCampus {
            target: target.clone(),
            display_name: None,
            category: None,
            enabled: Some(true),
            canonical_facts: json!({
                "schema": "discovery-campus-v1", "campusDisplay": missing,
                "campusEnabled": selected, "targetEnabled": selected,
            }),
            source_version_id: source_id,
        }],
        subjects: vec![],
    };
    storage
        .apply_discovery_refresh(DiscoveryRefreshCommand {
            observation_id: trace(1),
            started_at: timestamp.clone(),
            completed_at: timestamp.clone(),
            snapshot: discovery,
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
    storage
        .apply_catalog_refresh(
            CatalogRefreshCommand {
                observation_id: trace(2),
                target: target.clone(),
                started_at: timestamp.clone(),
                completed_at: timestamp.clone(),
                source_content_sha256: VARIANT_HASH.into(),
                source_bytes: 64,
                raw_payload: None,
                semantic_content_sha256: catalog_content_sha256_v1(target, &snapshot).unwrap(),
                snapshot,
            },
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_application::CATALOG_DERIVATION_VERSION,
        )
        .expect("publish catalog");

    storage
        .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            attempt_id: trace(3),
            run_id: trace(4),
            target: target.clone(),
            captured_catalog_content_version: 1,
            rutgers_day: bcsp_open::rutgers_day_at(now).unwrap(),
            started_at: timestamp.clone(),
            lane: OpenRequestLane::General,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(30),
            schedule_lag_ms: None,
        })
        .unwrap();
    storage
        .finish_open_pull_success(FinishOpenPullSuccessCommand {
            attempt_id: trace(3),
            completed_at: timestamp,
            open_sections: vec![section.clone()],
            source_value_count: 1,
            watched_sections: vec![],
            gate_hold: false,
            gate_catalog_set_identity: None,
            http: OpenHttpAuditMetadata {
                http_status: Some(200),
                cache_status: Some(OpenCacheStatus::Miss),
                decoded_bytes: Some(9),
                decoded_body_sha256: Some("b".repeat(64)),
                content_type: Some("application/json".into()),
                ..Default::default()
            },
        })
        .expect("publish Open state");
    section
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
