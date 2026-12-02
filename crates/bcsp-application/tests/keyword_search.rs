use std::sync::Arc;

use bcsp_catalog::{normalize_target, to_catalog_refresh_command, to_normalized_catalog_v1};
use bcsp_contracts::{
    CatalogPrerequisiteState, CourseQueryRequestV1, CourseSortFieldV1, CourseSortV1,
    FilterRequestV1, FilterSearchTextV1, FilterValuesInputV1, LiveOpenEvidenceV1, LiveOpenStateV1,
    MatchOutcome, NormalizedCatalogV1, NormalizedFilterValuesV1, PageRequestV1,
    PrerequisiteFilterV1, SectionQueryRequestV1, SectionSortFieldV1, SectionSortV1,
    SortDirectionV1, TermCampusKey,
};
use bcsp_operational_storage::{EmptySnapshotDecision, OperationalStorage};
use bcsp_query::{
    OpenEvidence, PreparedCatalogCorpus, PreparedOpenOverlay, QueryEngine, TextHit, TextHitPlan,
    TextTargetVersion,
};
use bcsp_rutgers_client::{SourceProvenance, decode_catalog_payload};
use serde_json::json;
use time::{Duration, OffsetDateTime};

fn catalog(campus: &str) -> Arc<NormalizedCatalogV1> {
    let target = TermCampusKey::try_new("92026", campus).unwrap();
    let raw = [
        ("01:198:111", "Algorithms A", vec!["10001", "10002"]),
        ("01:198:111", "Algorithms B", vec!["10003"]),
        ("01:198:111", "Other sibling", vec!["10004"]),
        ("01:198:112", "Algorithms C", vec!["10005"]),
        ("01:198:119", "Other group", vec!["10006"]),
    ]
    .map(|(course, title, indices)| {
        json!({
            "courseString":course, "title":title, "campusCode":campus, "subject":"198",
            "sections":indices.into_iter().map(|index| json!({
                "index":index,"campusCode":campus,"number":"01","meetingTimes":[]
            })).collect::<Vec<_>>()
        })
    });
    let body = serde_json::to_vec(&raw).unwrap();
    let observed = "2026-09-15T12:00:00Z";
    let normalized = normalize_target(
        target.clone(),
        decode_catalog_payload(&body).unwrap(),
        SourceProvenance::from_body("SYNTHETIC_CATALOG", observed, &body),
    )
    .unwrap();
    let command = to_catalog_refresh_command(
        &normalized,
        "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        observed,
        observed,
    )
    .unwrap();
    let mut storage = OperationalStorage::open_in_memory().unwrap();
    storage
        .apply_catalog_refresh(
            command,
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    let published = storage
        .published_catalog_snapshot(&target)
        .unwrap()
        .unwrap();
    let mut catalog = to_normalized_catalog_v1(&published).unwrap();
    for variant in &mut catalog.course_variants {
        variant.prerequisite_state = if variant.section_keys[0].index().as_str() == "10005" {
            CatalogPrerequisiteState::Unknown
        } else {
            CatalogPrerequisiteState::Has
        };
    }
    Arc::new(catalog)
}

#[test]
fn prepared_keyword_search_matches_full_scan_json_on_every_page() {
    let (nb, cm, nk) = (catalog("NB"), catalog("CM"), catalog("NK"));
    let corpus = PreparedCatalogCorpus::try_new([nk, cm.clone(), nb.clone()]).unwrap();
    let active = [&*nb, &*cm];
    let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let evidence = |catalog: &NormalizedCatalogV1| {
        catalog
            .sections
            .iter()
            .map(|section| OpenEvidence {
                section_key: section.key.clone(),
                evidence: LiveOpenEvidenceV1 {
                    state: if section.key.index().as_str() == "10002" {
                        LiveOpenStateV1::Closed
                    } else {
                        LiveOpenStateV1::Open
                    },
                    observed_at: Some(now),
                    fresh_until: Some(now + Duration::minutes(5)),
                    uncertainty: None,
                },
            })
            .collect::<Vec<_>>()
    };
    let reference =
        QueryEngine::try_new_from_refs(&active, now, active.iter().flat_map(|c| evidence(c)))
            .unwrap();
    let overlays =
        active.map(|c| PreparedOpenOverlay::try_new(&corpus, &c.target, evidence(c)).unwrap());
    let prepared = QueryEngine::try_new_prepared(
        &corpus,
        &[nb.target.clone(), cm.target.clone()],
        &[],
        now,
        &[&overlays[0], &overlays[1]],
    )
    .unwrap();
    let query = FilterSearchTextV1::try_from("Algorithms").unwrap();
    let hits = active
        .iter()
        .flat_map(|c| &c.course_variants)
        .filter_map(|v| {
            let rank = match v.section_keys[0].index().as_str() {
                "10001" => 3,
                "10003" => 1,
                "10005" => 2,
                _ => return None,
            };
            Some(TextHit {
                variant_key: v.key.clone(),
                fts_rank: rank,
            })
        })
        .collect::<Vec<_>>();
    for hit_set in [hits.as_slice(), &[]] {
        let plan = TextHitPlan::try_new(
            &query,
            active.map(|c| TextTargetVersion {
                target: c.target.clone(),
                content_version: c.content_version,
            }),
            hit_set.iter().cloned(),
        )
        .unwrap();
        for (open_only, include_uncertain) in [(false, false), (true, false), (true, true)] {
            let mut input = FilterValuesInputV1::for_term(nb.target.term().clone());
            input.text = Some(query.clone());
            input.prerequisite = PrerequisiteFilterV1::Has;
            input.include_incomplete.prerequisite = include_uncertain;
            if open_only {
                input.open_statuses.push(LiveOpenStateV1::Open);
            }
            let filters = FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap());
            let group_total = if hit_set.is_empty() {
                0
            } else {
                2 + 2 * u64::from(include_uncertain)
            };
            let section_total = if hit_set.is_empty() {
                0
            } else {
                4 + 2 * u64::from(!open_only) + 2 * u64::from(include_uncertain)
            };
            for direction in [SortDirectionV1::Ascending, SortDirectionV1::Descending] {
                for field in [
                    CourseSortFieldV1::Relevance,
                    CourseSortFieldV1::Title,
                    CourseSortFieldV1::CourseIdentifier,
                ] {
                    for page in 1..=group_total as u32 + 1 {
                        let request = CourseQueryRequestV1 {
                            filters: filters.clone(),
                            page: PageRequestV1::try_new(page, 1).unwrap(),
                            sort: CourseSortV1 { field, direction },
                        };
                        let expected = reference.course_search(&request, Some(&plan)).unwrap();
                        let actual = prepared.course_search(&request, Some(&plan)).unwrap();
                        assert_eq!(expected.page.total, group_total);
                        assert_eq!(
                            serde_json::to_string(&actual).unwrap(),
                            serde_json::to_string(&expected).unwrap()
                        );
                        for item in actual.items {
                            if item.group.key.course_string().as_str() == "01:198:111" {
                                assert_eq!(item.group.variant_keys.len(), 3);
                                assert_eq!(item.variants.len(), 2);
                            } else {
                                assert_eq!(item.explanation.outcome(), MatchOutcome::Uncertain);
                                assert!(!item.explanation.reasons().is_empty());
                            }
                        }
                    }
                }
                for field in [
                    SectionSortFieldV1::SectionIndex,
                    SectionSortFieldV1::SectionNumber,
                    SectionSortFieldV1::CourseIdentifier,
                    SectionSortFieldV1::OpenStatus,
                ] {
                    for page in 1..=section_total as u32 + 1 {
                        let request = SectionQueryRequestV1 {
                            filters: filters.clone(),
                            page: PageRequestV1::try_new(page, 1).unwrap(),
                            sort: SectionSortV1 { field, direction },
                        };
                        let expected = reference.section_search(&request, Some(&plan)).unwrap();
                        let actual = prepared.section_search(&request, Some(&plan)).unwrap();
                        assert_eq!(expected.page.total, section_total);
                        assert_eq!(
                            serde_json::to_string(&actual).unwrap(),
                            serde_json::to_string(&expected).unwrap()
                        );
                    }
                }
            }
        }
    }
}
