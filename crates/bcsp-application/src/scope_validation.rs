use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use bcsp_catalog::{
    project_occurrence_filter_values, project_section_filter_values, project_variant_filter_values,
    to_catalog_discovery_response_v1, to_catalog_refresh_observation_v1,
};
use bcsp_contracts::{
    FilterFieldId, InvalidDynamicFilterValueV3, NormalizedFilterValuesV1, TermCampusKey,
};
use bcsp_domain::RutgersTermWindow;
use bcsp_operational_storage::{CatalogFactKind, CatalogRead, CatalogReadState, StorageError};
use time::OffsetDateTime;

use crate::prepared_serving::{normalize_dynamic_value, visit_dynamic_filter_values};
use crate::{ActiveReadStamp, PreparedServingError, is_product_campus};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilterScopeCheck {
    TermUnavailable,
    CampusUnavailable,
    Values(Vec<InvalidDynamicFilterValueV3>),
}

type FieldMatches = BTreeMap<FilterFieldId, BTreeMap<String, bool>>;

/// Checks each filter in input order, sharing publication verification and field scans by target.
pub fn check_filter_scopes(
    read: &CatalogRead<'_>,
    stamp: &ActiveReadStamp,
    now: OffsetDateTime,
    filters: &[&NormalizedFilterValuesV1],
) -> Result<Vec<FilterScopeCheck>, PreparedServingError> {
    let mut results = vec![FilterScopeCheck::TermUnavailable; filters.len()];
    if filters.is_empty() {
        return Ok(results);
    }
    let Ok(window) = RutgersTermWindow::at(now, stamp.window_scope()) else {
        return Ok(results);
    };
    let visible: BTreeSet<_> = window
        .visible_terms()
        .iter()
        .map(|term| term.term())
        .collect();
    if !filters.iter().any(|filter| visible.contains(filter.term())) {
        return Ok(results);
    }
    let discovery = read.discovery()?;
    if &discovery.state != stamp.discovery_state() {
        return Err(PreparedServingError::PublicationChanged);
    }
    let discovered: BTreeSet<_> = to_catalog_discovery_response_v1(&discovery, &[], now)?
        .targets
        .into_iter()
        .map(|target| target.key)
        .filter(|key| {
            visible.contains(key.term())
                && is_product_campus(key.campus().as_str())
                && stamp
                    .target(key)
                    .is_none_or(|target| !target.unavailable && !target.fts_failed)
        })
        .collect();

    let mut states = BTreeMap::new();
    let mut requests = BTreeMap::<TermCampusKey, FieldMatches>::new();
    let mut scoped = Vec::new();
    for (index, filter) in filters.iter().enumerate() {
        if !visible.contains(filter.term()) {
            continue;
        }
        let targets = if filter.campuses().is_empty() {
            discovered
                .iter()
                .filter(|key| key.term() == filter.term())
                .cloned()
                .collect::<Vec<_>>()
        } else {
            filter
                .campuses()
                .iter()
                .cloned()
                .map(|campus| TermCampusKey::new(filter.term().clone(), campus))
                .collect()
        };
        if targets.is_empty()
            || !targets.iter().all(|key| discovered.contains(key))
            || !targets_ready(read, stamp, &targets, &mut states)?
        {
            results[index] = FilterScopeCheck::CampusUnavailable;
            continue;
        }
        if filter.keywords().is_some() && !stamp.fts_healthy() {
            return Err(PreparedServingError::PreparedFtsUnavailable);
        }
        visit_dynamic_filter_values(filter, |field, value| {
            let normalized = normalize_dynamic_value(field, value);
            for key in &targets {
                requests
                    .entry(key.clone())
                    .or_default()
                    .entry(field)
                    .or_default()
                    .insert(normalized.clone(), false);
            }
        });
        scoped.push((index, targets));
    }
    for (key, fields) in &mut requests {
        check_target_values(read, key, &states[key], fields)?;
    }
    for (index, targets) in scoped {
        let mut invalid = Vec::new();
        visit_dynamic_filter_values(filters[index], |field, value| {
            let normalized = normalize_dynamic_value(field, value);
            if !targets.iter().any(|key| requests[key][&field][&normalized]) {
                invalid.push(InvalidDynamicFilterValueV3 {
                    field,
                    value: value.to_owned(),
                });
            }
        });
        invalid.sort();
        invalid.dedup();
        results[index] = FilterScopeCheck::Values(invalid);
    }
    Ok(results)
}

fn targets_ready(
    read: &CatalogRead<'_>,
    stamp: &ActiveReadStamp,
    targets: &[TermCampusKey],
    states: &mut BTreeMap<TermCampusKey, CatalogReadState>,
) -> Result<bool, PreparedServingError> {
    for target in targets {
        let admitted = stamp.target(target);
        if admitted.is_some_and(|target| !target.prepared_ready) {
            return Ok(false);
        }
        let state = match states.entry(target.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(read.state(target)?),
        };
        if let Some(admitted) = admitted {
            if !admitted.matches_ready_read(state) {
                verify_catalog_publication(read, target, state)?;
                return Err(PreparedServingError::PublicationChanged);
            }
        } else if !state.complete.ready {
            return Ok(false);
        }
    }
    Ok(true)
}

fn verify_catalog_publication(
    read: &CatalogRead<'_>,
    key: &TermCampusKey,
    state: &CatalogReadState,
) -> Result<(), PreparedServingError> {
    read.verify_publication(key, state)?;
    let publication = state
        .catalog
        .as_ref()
        .and_then(|catalog| catalog.last_published.as_ref())
        .ok_or(StorageError::MissingPublishedObservation {
            scope: "catalog publication",
        })?;
    to_catalog_refresh_observation_v1(publication)?;
    Ok(())
}

fn check_target_values(
    read: &CatalogRead<'_>,
    key: &TermCampusKey,
    state: &CatalogReadState,
    requested: &mut FieldMatches,
) -> Result<(), PreparedServingError> {
    verify_catalog_publication(read, key, state)?;
    let version = state.complete.catalog_content_version;

    use FilterFieldId::*;
    let tables: &[(CatalogFactKind, &[FilterFieldId])] = &[
        (
            CatalogFactKind::Variant,
            &[CourseSubject, CourseNumberBand, CourseLevel, CourseCoreCode],
        ),
        (CatalogFactKind::Section, &[SectionInstructor, SectionExam]),
        (CatalogFactKind::Occurrence, &[SectionMeetingLocation]),
    ];
    for &(kind, fields) in tables {
        if !fields.iter().any(|field| requested.contains_key(field)) {
            continue;
        }
        read.visit_filter_facts::<PreparedServingError>(key, version, kind, |facts| {
            let values = match kind {
                CatalogFactKind::Variant => project_variant_filter_values(facts)?,
                CatalogFactKind::Section => project_section_filter_values(facts)?,
                CatalogFactKind::Occurrence => project_occurrence_filter_values(facts)?,
            };
            for (field, value) in values {
                if let Some(tokens) = requested.get_mut(&field)
                    && let Some(found) = tokens.get_mut(&normalize_dynamic_value(field, &value))
                {
                    *found = true;
                }
            }
            Ok(())
        })?;
    }
    if let Some(keywords) = requested.get_mut(&CourseText) {
        for (keyword, matched) in keywords {
            *matched = read.keyword_exists(key, version, keyword)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared_serving::tests::{
        catalog_parts_released, controlled_publications, dummy_snapshot, precommit_fts_ticket,
        publish_worker_open, trace, with_target_failures,
    };
    use crate::{
        FixedRefreshPolicyProvider, OpenRuntimeSnapshotRegistry, PreparedQueryService,
        PreparedServingRegistry, PreparedServingSnapshot, RefreshPolicy, SharedRuntimeContext,
        build_prepared_serving_snapshot,
    };
    use bcsp_catalog::{
        normalize_target, to_catalog_refresh_command, to_discovery_refresh_command,
    };
    use bcsp_contracts::TermId;
    use bcsp_contracts::{
        CampusCode, FilterSearchTextV1, FilterTokenV1, FilterValuesInputV1, ServiceRuntimeV1,
    };
    use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
    use bcsp_operational_storage::{EmptySnapshotDecision, OperationalStorage};
    use bcsp_rutgers_client::{
        DiscoverySnapshot, DiscoverySourceInput, SourceProvenance, decode_catalog_payload,
        decode_discovery_payload,
    };
    use rusqlite::Connection;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const ACTIVE: &str = "72026";
    const OTHER: &str = "92026";
    const START: &str = "2026-07-18T00:00:00Z";
    const END: &str = "2026-07-18T00:00:01Z";

    fn now() -> OffsetDateTime {
        time::macros::datetime!(2026-07-18 00:01 UTC)
    }

    fn key(term: &str, campus: &str) -> TermCampusKey {
        TermCampusKey::try_new(term, campus).unwrap()
    }

    #[test]
    fn stamp_releases_generations_and_ignores_other_term_overlay_publications() {
        let registry = PreparedServingRegistry::default();
        let inactive = key(OTHER, "NB");
        let fallback = TermId::try_from(ACTIVE).unwrap();
        let first = registry
            .publish_if_unchanged(None, dummy_snapshot(&inactive, 1, 1, None))
            .unwrap();
        let weak = Arc::downgrade(&first);
        let stamp = registry
            .active_read_within(&fallback, Duration::ZERO)
            .unwrap();
        registry
            .publish_if_unchanged(Some(&first), dummy_snapshot(&inactive, 2, 3, None))
            .unwrap();
        drop(first);
        assert!(weak.upgrade().is_none());
        assert!(registry.active_read_matches(&stamp).unwrap());
    }

    #[test]
    fn only_active_catalog_and_committed_open_tickets_block_and_invalidate() {
        let registry = Arc::new(PreparedServingRegistry::default());
        let (demand, mut finish) = controlled_publications(&registry);
        let active = key(ACTIVE, "NK");
        let inactive = key(OTHER, "NK");
        registry
            .publish_if_unchanged(None, dummy_snapshot(&active, 1, 1, None))
            .unwrap();
        let admit = || registry.active_read_within(active.term(), Duration::ZERO);
        let blocked = |stamp: &ActiveReadStamp| {
            assert!(matches!(
                admit(),
                Err(PreparedServingError::SnapshotRebuilding)
            ));
            assert!(!registry.active_read_matches(stamp).unwrap());
            registry.global_active_read_within(Duration::ZERO).unwrap();
        };
        let stamp = admit().unwrap();
        let catalog = demand.begin_target_publication(inactive.clone()).unwrap();
        assert_eq!(admit().unwrap(), stamp);
        catalog.commit();
        let open = demand.begin_open_publication(inactive.clone()).unwrap();
        assert_eq!(admit().unwrap(), stamp);
        open.commit();
        assert_eq!(admit().unwrap(), stamp);
        assert!(registry.active_read_matches(&stamp).unwrap());

        let catalog = demand.begin_target_publication(active.clone()).unwrap();
        blocked(&stamp);
        catalog.commit();
        blocked(&stamp);
        finish();
        assert!(!registry.active_read_matches(&stamp).unwrap());

        for readiness in [true, false] {
            let stamp = admit().unwrap();
            let open = demand.begin_open_publication(active.clone()).unwrap();
            assert_eq!(admit().unwrap(), stamp);
            assert!(registry.active_read_matches(&stamp).unwrap());
            if readiness {
                open.commit();
            } else {
                open.commit_without_readiness_change();
            }
            blocked(&stamp);
            finish();
            assert!(!registry.active_read_matches(&stamp).unwrap());
        }
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
    }

    #[test]
    fn global_discovery_and_fts_barriers_observe_deadlines_and_shutdown() {
        let registry = Arc::new(PreparedServingRegistry::default());
        let (demand, mut finish) = controlled_publications(&registry);
        let active = key(ACTIVE, "CM");
        let budget = Duration::from_millis(10);
        let admit = |budget| registry.active_read_within(active.term(), budget);
        assert!(matches!(
            admit(budget),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        assert!(matches!(
            registry.global_active_read_within(budget),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        let global = demand.begin_publication().unwrap();
        assert!(matches!(
            admit(budget),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        assert!(matches!(
            registry.global_active_read_within(budget),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        drop(global);
        registry
            .publish_if_unchanged(None, dummy_snapshot(&active, 1, 1, None))
            .unwrap();
        let stamp = admit(Duration::ZERO).unwrap();
        let global = demand.begin_publication().unwrap();
        assert!(matches!(
            admit(Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        global.commit();
        let start = Instant::now();
        assert!(matches!(
            admit(budget),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(start.elapsed() >= budget);
        assert_eq!(registry.snapshot_wait_timeouts(), 1);
        let start = Instant::now();
        assert!(matches!(
            registry.global_active_read_within(budget),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(start.elapsed() >= budget);
        assert_eq!(registry.snapshot_wait_timeouts(), 2);
        finish();
        registry.global_active_read_within(Duration::ZERO).unwrap();
        assert!(!registry.active_read_matches(&stamp).unwrap());
        let stamp = admit(Duration::ZERO).unwrap();

        // Recovery normally creates a committed FTS ticket; both phases have global scope.
        let fts = precommit_fts_ticket(&demand);
        assert!(matches!(
            registry.global_active_read_within(Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(matches!(
            admit(Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(!registry.active_read_matches(&stamp).unwrap());
        fts.commit();
        assert!(matches!(
            registry.global_active_read_within(Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(matches!(
            admit(Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(!registry.active_read_matches(&stamp).unwrap());
        registry.close();
        assert!(matches!(
            admit(Duration::from_secs(30)),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(matches!(
            registry.global_active_read_within(Duration::from_secs(30)),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert_eq!(registry.snapshot_wait_timeouts(), 2);
    }

    fn publish_selector(db: &mut OperationalStorage, suffix: u8) {
        let body = serde_json::to_vec(&json!({
            "sourceVersion":"scope-v1",
            "terms":[{"termId":ACTIVE,"year":2026,"termCode":"7","display":"Summer","published":true},
                     {"termId":OTHER,"year":2026,"termCode":"9","display":"Fall","published":true}],
            "campuses":[{"campusCode":"NB","display":"New Brunswick","enabled":true},
                        {"campusCode":"NK","display":"Newark","enabled":true}],
            "targets":[{"termId":ACTIVE,"campusCode":"NB","enabled":true},
                       {"termId":ACTIVE,"campusCode":"NK","enabled":true},
                       {"termId":OTHER,"campusCode":"NB","enabled":true}],
            "subjects":[]
        })).unwrap();
        let selector = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::selector(
            decode_discovery_payload(&body).unwrap(),
            SourceProvenance::from_body("SCOPE", START, &body),
        )])
        .unwrap();
        db.apply_discovery_refresh(
            to_discovery_refresh_command(&selector, trace(suffix), START, END).unwrap(),
        )
        .unwrap();
    }

    fn publish_catalog(
        db: &mut OperationalStorage,
        target: &TermCampusKey,
        suffix: u8,
        title: &str,
    ) {
        let campus = target.campus().as_str();
        let nb = campus == "NB";
        let body = serde_json::to_vec(&[json!({
            "campusCode":campus, "courseString":"01:198:Ab", "title": title,
            "subject": if nb {"198"} else {"640"}, "courseNumber": if nb {"344"} else {"111"},
            "level":" Éu ", "coreCodes": if nb {json!(["AHo"])} else {json!(["Dropped",{"code":7}])},
            "sections":[{
                "campusCode":campus,"index":"10001","number":"01","sectionCourseType":"O","openStatus":true,
                "instructors": if nb {json!([{"name":"  Éva   Smith  "}])} else {json!([{"name":"Dropped"},{}])},
                "examCode":if nb {" Q "} else {" "}, "examCodeText":if nb {"Ignored"} else {" f "},
                "meetingTimes":[{"meetingModeCode":"92","campusLocation":if nb {" L "} else {" "},
                                  "campusName":if nb {"Ignored"} else {" East "}}]
            }, {"campusCode":campus,"index":"10002","number":"02","sectionCourseType":"O","openStatus":false,
                "instructors":[],"meetingTimes":[]}]
        })]).unwrap();
        let normalized = normalize_target(
            target.clone(),
            decode_catalog_payload(&body).unwrap(),
            SourceProvenance::from_body("SCOPE", START, &body),
        )
        .unwrap();
        db.apply_catalog_refresh(
            to_catalog_refresh_command(&normalized, trace(suffix), START, END).unwrap(),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    }

    fn build_snapshot(
        db: &mut OperationalStorage,
        mode: ServiceRuntimeV1,
    ) -> PreparedServingSnapshot {
        let policy =
            RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
                .unwrap();
        let runtime = SharedRuntimeContext::new(
            OpenCounterAudience::Public,
            now,
            FixedRefreshPolicyProvider::new(policy),
        );
        build_prepared_serving_snapshot(db, &runtime, &OpenRuntimeSnapshotRegistry::default(), mode)
            .unwrap()
    }

    fn publish_snapshot(registry: &PreparedServingRegistry, db: &mut OperationalStorage) {
        let snapshot = build_snapshot(db, ServiceRuntimeV1::Local);
        let previous = registry.snapshot().ok();
        registry
            .publish_if_unchanged(
                previous.as_ref().map(|binding| binding.generation()),
                snapshot,
            )
            .unwrap();
    }

    fn input(term: &str, campuses: &[&str]) -> FilterValuesInputV1 {
        let mut input = FilterValuesInputV1::for_term(TermId::try_from(term).unwrap());
        input.campuses = campuses
            .iter()
            .map(|c| CampusCode::try_from(*c).unwrap())
            .collect();
        input
    }

    fn tokens(values: &[&str]) -> Vec<FilterTokenV1> {
        values
            .iter()
            .map(|value| FilterTokenV1::try_from(*value).unwrap())
            .collect()
    }

    #[test]
    fn active_campus_and_fts_failures_each_exclude_a_ready_target() {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        publish_selector(&mut db, 1);
        let nb = key(ACTIVE, "NB");
        let nk = key(ACTIVE, "NK");
        for (target, suffix) in [(&nb, 10), (&nk, 20)] {
            publish_catalog(&mut db, target, suffix, "Topology");
            publish_worker_open(&mut db, target, suffix + 1, true);
        }
        let prepared = build_snapshot(&mut db, ServiceRuntimeV1::Public);
        assert!(prepared.is_ready(&nb) && prepared.is_ready(&nk));
        let registry = Arc::new(PreparedServingRegistry::default());
        let (_demand, mut finish) = controlled_publications(&registry);
        registry
            .publish_if_unchanged(None, with_target_failures(prepared, Some(&nb), Some(&nk)))
            .unwrap();
        // Retire the receipt to exercise scope validation with the published failure flags.
        finish();
        let stamp = registry
            .active_read_within(nb.term(), Duration::ZERO)
            .unwrap();
        let catalog = stamp.target(&nb).unwrap();
        let fts = stamp.target(&nk).unwrap();
        assert!(catalog.prepared_ready && catalog.unavailable && !catalog.fts_failed);
        assert!(fts.prepared_ready && !fts.unavailable && fts.fts_failed);
        assert!(stamp.fts_healthy());

        let filters = [vec!["NB"], vec!["NK"], vec![]].map(|campuses| {
            let mut request = input(ACTIVE, &campuses);
            request.text = Some(FilterSearchTextV1::try_from("topology").unwrap());
            NormalizedFilterValuesV1::try_new(request).unwrap()
        });
        db.with_catalog_read::<_, PreparedServingError>(|read| {
            for target in [&nb, &nk] {
                assert!(read.state(target)?.complete.ready);
                assert!(read.keyword_exists(target, 1, "topology")?);
            }
            assert_eq!(
                check_filter_scopes(read, &stamp, now(), &filters.each_ref())?,
                vec![FilterScopeCheck::CampusUnavailable; 3]
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn inactive_term_reads_committed_versions_while_its_rebuild_receipts_are_pending() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.sqlite");
        let mut db = OperationalStorage::open(&path).unwrap();
        let registry = Arc::new(PreparedServingRegistry::default());
        let (demand, mut finish) = controlled_publications(&registry);
        publish_selector(&mut db, 1);
        publish_snapshot(&registry, &mut db);
        let active = TermId::try_from(ACTIVE).unwrap();
        let stamp = registry
            .active_read_within(&active, Duration::ZERO)
            .unwrap();
        let other = key(OTHER, "NB");
        assert!(stamp.target(&other).is_none());
        let mut request = input(OTHER, &["NB"]);
        request.subjects = vec!["198".try_into().unwrap()];
        request.text =
            Some(FilterSearchTextV1::try_from_keywords(["topology", "statistics"]).unwrap());
        let filter = NormalizedFilterValuesV1::try_new(request).unwrap();

        let check =
            |read: &CatalogRead<'_>, version, missing: &str| -> Result<(), PreparedServingError> {
                assert!(matches!(
                    registry.active_read_within(other.term(), Duration::ZERO),
                    Err(PreparedServingError::SnapshotRebuilding)
                ));
                assert_eq!(registry.active_read_within(&active, Duration::ZERO)?, stamp);
                assert!(registry.active_read_matches(&stamp)?);
                let state = read.state(&other)?.complete;
                assert!(state.ready);
                assert_eq!(
                    (
                        state.catalog_content_version,
                        state.open_catalog_content_version
                    ),
                    (version, version)
                );
                assert_eq!(
                    check_filter_scopes(read, &stamp, now(), &[&filter])?,
                    [FilterScopeCheck::Values(vec![
                        InvalidDynamicFilterValueV3 {
                            field: FilterFieldId::CourseText,
                            value: missing.to_owned()
                        }
                    ])]
                );
                Ok(())
            };
        let first = demand.begin_target_publication(other.clone()).unwrap();
        publish_catalog(&mut db, &other, 10, "Topology");
        publish_worker_open(&mut db, &other, 11, true);
        first.commit();

        let mut reader = db.open_prepared_snapshot_reader().unwrap().unwrap();
        reader
            .with_catalog_read(|read| {
                check(read, 1, "statistics")?;
                let second = demand.begin_target_publication(other.clone())?;
                publish_catalog(&mut db, &other, 20, "Statistics");
                publish_worker_open(&mut db, &other, 21, true);
                second.commit();
                check(read, 1, "statistics")
            })
            .unwrap();
        reader
            .with_catalog_read(|read| check(read, 2, "topology"))
            .unwrap();
        finish();
    }

    #[test]
    fn batched_values_match_prepared_membership_for_eight_fields_and_the_campus_union() {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        publish_selector(&mut db, 1);
        let targets = [key(ACTIVE, "NB"), key(ACTIVE, "NK")];
        for (target, suffix) in targets.iter().zip([10, 20]) {
            publish_catalog(&mut db, target, suffix, "Topology");
            publish_worker_open(&mut db, target, suffix + 1, true);
        }
        let registry = PreparedServingRegistry::default();
        publish_snapshot(&registry, &mut db);
        let stamp = registry
            .active_read_within(targets[0].term(), Duration::ZERO)
            .unwrap();
        let prepared = build_snapshot(&mut db, ServiceRuntimeV1::Public);
        let service = PreparedQueryService::new(&prepared);
        let mut both = input(ACTIVE, &[]);
        both.subjects = ["198", "640", "999"].map(|v| v.try_into().unwrap()).into();
        both.text = Some(
            FilterSearchTextV1::try_from_keywords(["TOPOLOGY", "01:198:aB", "absent"]).unwrap(),
        );
        both.course_number_bands = vec![100, 300, 900];
        both.levels = tokens(&["éU", "absent"]);
        both.core.codes = tokens(&["aho", "Dropped"]);
        both.instructors = tokens(&["éva smith", "Dropped"]);
        both.meeting_locations.locations = tokens(&["l", "east", "Ignored"]);
        both.exam_codes = tokens(&["q", "f", "Ignored"]);
        let mut single = both.clone();
        single.campuses = vec![targets[1].campus().clone()];
        let union = NormalizedFilterValuesV1::try_new(both).unwrap();
        let single = NormalizedFilterValuesV1::try_new(single).unwrap();
        let neutral = NormalizedFilterValuesV1::try_new(input(ACTIVE, &[])).unwrap();
        let checks = db
            .with_catalog_read(|read| {
                check_filter_scopes(read, &stamp, now(), &[&single, &neutral, &union, &single])
            })
            .unwrap();
        let union_invalid = service
            .dynamic_filter_validation(&targets, &union)
            .unwrap()
            .invalid_values;
        let single_invalid = service
            .dynamic_filter_validation(&targets[1..], &single)
            .unwrap()
            .invalid_values;
        use FilterFieldId::*;
        let mut expected = [
            (CourseSubject, "999"),
            (CourseText, "absent"),
            (CourseNumberBand, "900"),
            (CourseLevel, "ABSENT"),
            (CourseCoreCode, "DROPPED"),
            (SectionInstructor, "Dropped"),
            (SectionMeetingLocation, "IGNORED"),
            (SectionExam, "IGNORED"),
        ]
        .map(|(field, value)| InvalidDynamicFilterValueV3 {
            field,
            value: value.to_owned(),
        });
        expected.sort();
        assert_eq!(union_invalid, expected);
        assert_eq!(single_invalid.len(), 14, "{single_invalid:?}");
        assert_eq!(
            checks,
            [
                FilterScopeCheck::Values(single_invalid.clone()),
                FilterScopeCheck::Values(vec![]),
                FilterScopeCheck::Values(union_invalid),
                FilterScopeCheck::Values(single_invalid)
            ]
        );
    }

    #[test]
    fn first_and_subsequent_open_precommits_use_admitted_readiness_only_on_active_term() {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        let active = key(ACTIVE, "NB");
        let other = key(OTHER, "NB");
        publish_selector(&mut db, 1);
        publish_catalog(&mut db, &active, 10, "Topology");
        publish_catalog(&mut db, &other, 20, "Algebra");
        let registry = Arc::new(PreparedServingRegistry::default());
        let (demand, _finish) = controlled_publications(&registry);
        publish_snapshot(&registry, &mut db);
        let pending = demand.begin_open_publication(active.clone()).unwrap();
        publish_worker_open(&mut db, &active, 11, true);
        publish_worker_open(&mut db, &other, 21, true);
        let stamp = registry
            .active_read_within(active.term(), Duration::ZERO)
            .unwrap();
        let subject = |term| {
            let mut input = input(term, &["NB"]);
            input.subjects = vec!["198".try_into().unwrap()];
            NormalizedFilterValuesV1::try_new(input).unwrap()
        };
        let a = subject(ACTIVE);
        let b = subject(OTHER);
        assert_eq!(
            db.with_catalog_read(|read| check_filter_scopes(read, &stamp, now(), &[&a, &b]))
                .unwrap(),
            [
                FilterScopeCheck::CampusUnavailable,
                FilterScopeCheck::Values(vec![])
            ]
        );
        drop(pending);
        publish_snapshot(&registry, &mut db);
        let stamp = registry
            .active_read_within(active.term(), Duration::ZERO)
            .unwrap();
        let pending = demand.begin_open_publication(active.clone()).unwrap();
        publish_worker_open(&mut db, &active, 15, false);
        assert!(registry.active_read_matches(&stamp).unwrap());
        assert_eq!(
            db.with_catalog_read(|read| check_filter_scopes(read, &stamp, now(), &[&a]))
                .unwrap(),
            [FilterScopeCheck::Values(vec![])]
        );
        drop(pending);

        publish_catalog(&mut db, &active, 30, "New version");
        assert!(matches!(
            db.with_catalog_read(|read| check_filter_scopes(read, &stamp, now(), &[&a])),
            Err(PreparedServingError::PublicationChanged)
        ));
    }

    #[test]
    fn active_read_retains_no_compiled_catalog_or_open_data() {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        let target = key(ACTIVE, "NB");
        publish_selector(&mut db, 1);
        publish_catalog(&mut db, &target, 10, "Topology");
        publish_worker_open(&mut db, &target, 11, true);
        let registry = PreparedServingRegistry::default();
        registry
            .publish_if_unchanged(None, build_snapshot(&mut db, ServiceRuntimeV1::Public))
            .unwrap();
        let original = registry.snapshot().unwrap();
        let released = catalog_parts_released(&original, &target);
        let stamp = registry
            .active_read_within(target.term(), Duration::ZERO)
            .unwrap();
        registry
            .publish_if_unchanged(
                Some(original.generation()),
                dummy_snapshot(&target, 2, 3, None),
            )
            .unwrap();
        drop(original);
        assert!(released());
        assert!(!registry.active_read_matches(&stamp).unwrap());
    }

    #[test]
    fn validation_reads_only_requested_fact_kinds_and_checks_later_rows_after_a_match() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.sqlite");
        let mut db = OperationalStorage::open(&path).unwrap();
        let target = key(ACTIVE, "NB");
        publish_selector(&mut db, 1);
        publish_catalog(&mut db, &target, 10, "Topology");
        publish_worker_open(&mut db, &target, 11, true);
        let registry = PreparedServingRegistry::default();
        publish_snapshot(&registry, &mut db);
        let stamp = registry
            .active_read_within(target.term(), Duration::ZERO)
            .unwrap();
        let raw = Connection::open(&path).unwrap();
        assert_eq!(raw.execute(
            "UPDATE catalog_sections SET canonical_facts_json = ?1 WHERE section_index = '10002'",
            [r#"{"instructors":{"$malformed":{"canonicalSha256":"invalid"}}}"#],
        ).unwrap(), 1);
        let mut filter = input(ACTIVE, &["NB"]);
        filter.subjects = vec!["198".try_into().unwrap()];
        filter.text = Some(FilterSearchTextV1::try_from("TOPOLOGY").unwrap());
        let course = NormalizedFilterValuesV1::try_new(filter.clone()).unwrap();
        filter.instructors = tokens(&["éva smith"]);
        let instructor = NormalizedFilterValuesV1::try_new(filter).unwrap();
        db.with_catalog_read::<_, PreparedServingError>(|read| {
            assert_eq!(
                check_filter_scopes(read, &stamp, now(), &[&course])?,
                [FilterScopeCheck::Values(vec![])]
            );
            assert!(
                check_filter_scopes(read, &stamp, now(), &[&instructor])
                    .unwrap_err()
                    .is_source_integrity_failure()
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn window_selector_readiness_and_integrity_fast_paths_are_independent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.sqlite");
        let mut db = OperationalStorage::open(&path).unwrap();
        let active = key(ACTIVE, "NB");
        publish_selector(&mut db, 1);
        publish_catalog(&mut db, &active, 10, "Topology");
        publish_worker_open(&mut db, &active, 11, true);
        let registry = PreparedServingRegistry::default();
        publish_snapshot(&registry, &mut db);
        let stamp = registry
            .active_read_within(active.term(), Duration::ZERO)
            .unwrap();
        let valid = NormalizedFilterValuesV1::try_new(input(ACTIVE, &["NB"])).unwrap();
        let outside = NormalizedFilterValuesV1::try_new(input("92020", &[])).unwrap();
        let empty_term = RutgersTermWindow::at(now(), stamp.window_scope())
            .unwrap()
            .visible_terms()
            .iter()
            .find(|term| term.term().as_str() != ACTIVE && term.term().as_str() != OTHER)
            .unwrap()
            .term()
            .clone();
        let empty = NormalizedFilterValuesV1::try_new(input(empty_term.as_str(), &[])).unwrap();
        let undiscovered = NormalizedFilterValuesV1::try_new(input(ACTIVE, &["CM"])).unwrap();
        let unready = NormalizedFilterValuesV1::try_new(input(ACTIVE, &["NK"])).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE catalog_course_variants SET content_version = content_version + 1",
                [],
            )
            .unwrap();
        let mut values = input(ACTIVE, &["NB"]);
        values.levels = tokens(&["Éu"]);
        let values = NormalizedFilterValuesV1::try_new(values).unwrap();
        let error = db
            .with_catalog_read(|read| check_filter_scopes(read, &stamp, now(), &[&values]))
            .unwrap_err();
        assert!(matches!(
            error,
            PreparedServingError::Storage(StorageError::InconsistentPublishedVersion { .. })
        ));
        assert!(error.is_source_integrity_failure());
        assert_eq!(
            db.with_catalog_read(|read| check_filter_scopes(
                read,
                &stamp,
                now(),
                &[&outside, &empty, &undiscovered, &unready, &valid]
            ))
            .unwrap(),
            [
                FilterScopeCheck::TermUnavailable,
                FilterScopeCheck::CampusUnavailable,
                FilterScopeCheck::CampusUnavailable,
                FilterScopeCheck::CampusUnavailable,
                FilterScopeCheck::Values(vec![])
            ]
        );
        publish_selector(&mut db, 2);
        assert!(matches!(
            db.with_catalog_read(|read| check_filter_scopes(read, &stamp, now(), &[&valid])),
            Err(PreparedServingError::PublicationChanged)
        ));
        db.with_catalog_read::<_, PreparedServingError>(|read| {
            assert!(check_filter_scopes(read, &stamp, now(), &[])?.is_empty());
            assert_eq!(
                check_filter_scopes(read, &stamp, now(), &[&outside])?,
                [FilterScopeCheck::TermUnavailable]
            );
            assert_eq!(
                check_filter_scopes(
                    read,
                    &stamp,
                    OffsetDateTime::UNIX_EPOCH,
                    &[&valid, &outside]
                )?,
                vec![FilterScopeCheck::TermUnavailable; 2]
            );
            Ok(())
        })
        .unwrap();
    }
}
