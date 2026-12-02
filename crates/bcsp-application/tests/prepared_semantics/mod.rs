mod review;
mod round_two;

use super::*;

use bcsp_application::{
    PreparedServingRegistry, build_prepared_serving_snapshot, rebuild_prepared_open_from_access,
};
use bcsp_contracts::{
    CourseGroupKey, LiveOpenEvidenceV1, MatchReasonCode, NormalizedFilterValuesV1,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_operational_storage::{CatalogRefreshCommand, OpenAttemptClassification};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(5);
const SHORT_WAIT: Duration = Duration::from_millis(15);

fn request(path: &'static str, payload: impl Serialize) -> ExtensionRequest {
    ExtensionRequest::new(
        RequestMethod::Post,
        path,
        None,
        serde_json::to_vec(&HttpRequestEnvelope::new(payload)).unwrap(),
    )
}

fn filters(target: &TermCampusKey, keyword: Option<&str>) -> FilterRequestV1 {
    let mut input = FilterValuesInputV1::for_term(target.term().clone());
    input.campuses = vec![target.campus().clone()];
    input.text = keyword.map(|value| FilterSearchTextV1::try_from(value).unwrap());
    FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap())
}

fn search_request(filters: FilterRequestV1) -> ExtensionRequest {
    request(
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters,
            page: Default::default(),
            sort: Default::default(),
        },
    )
}

fn four_queries(
    target: &TermCampusKey,
    group: &str,
    section: &SectionKey,
) -> [ExtensionRequest; 4] {
    let filters = filters(target, None);
    let group =
        CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), group).unwrap();
    [
        search_request(filters.clone()),
        request(
            PRODUCT_SECTION_SEARCH_PATH,
            SectionQueryRequestV1 {
                filters,
                page: Default::default(),
                sort: Default::default(),
            },
        ),
        request(
            PRODUCT_COURSE_DETAIL_PATH,
            CourseDetailRequestV1::new(group),
        ),
        request(
            PRODUCT_SECTION_DETAIL_PATH,
            SectionDetailRequestV1::new(section.clone()),
        ),
    ]
}

fn success(routes: &Routes, req: &ExtensionRequest) -> Value {
    success_data(&routes.handle(req.clone()), req.path())
}

fn query_evidence(routes: &Routes, queries: &[ExtensionRequest; 4]) -> Vec<LiveOpenEvidenceV1> {
    queries
        .iter()
        .zip([
            "/items/0/variants/0/sections/0/open",
            "/items/0/section/open",
            "/course/variants/0/sections/0/open",
            "/section/open",
        ])
        .map(|(req, pointer)| {
            let data = success(routes, req);
            serde_json::from_value(
                data.pointer(pointer)
                    .unwrap_or_else(|| panic!("{}: {data}", req.path()))
                    .clone(),
            )
            .unwrap()
        })
        .collect()
}

fn assert_blocked(routes: &Routes, req: &ExtensionRequest) {
    assert_api_error(
        &routes.handle(req.clone()),
        503,
        ApiErrorCode::UpstreamUnavailable,
        &[],
        req.path(),
    );
}

fn await_rebuild(registry: &PreparedServingRegistry) {
    registry
        .snapshot_within(WAIT)
        .expect("worker clears the committed ticket");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_open_blocks_all_four_queries_until_the_closed_section_is_published() {
    let fixture = fixture();
    let queries = four_queries(&fixture.target, "01:198:111", &fixture.section);
    let routes = fixture.routes.with_prepared_admission_wait(SHORT_WAIT);
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let registry = routes.prepared_serving_registry();
    assert!(
        query_evidence(&routes, &queries)
            .iter()
            .all(|e| e.state == LiveOpenStateV1::Open)
    );
    let barrier = worker
        .demand()
        .begin_open_publication(fixture.target.clone())
        .unwrap();
    publish_open_state_with_suffix(
        &mut fixture.storage.lock().unwrap(),
        &fixture.target,
        &fixture.section,
        fixture.content_version,
        30,
        31,
        false,
    );
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit();
    for req in &queries {
        assert_blocked(&routes, req);
    }
    assert_eq!(registry.snapshot_wait_timeouts(), 4);
    held.release();
    await_rebuild(&registry);
    assert!(
        query_evidence(&routes, &queries)
            .iter()
            .all(|e| e.state == LiveOpenStateV1::Closed)
    );
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn precommit_marks_lkg_evidence_uncertain_and_rollback_restores_open_match() {
    let fixture = fixture();
    let queries = four_queries(&fixture.target, "01:198:111", &fixture.section);
    // Zero admission wait makes every successful response an immediate binding.
    let routes = fixture.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let original = query_evidence(&routes, &queries);
    assert!(
        original
            .iter()
            .all(|e| e.state == LiveOpenStateV1::Open && e.uncertainty.is_none())
    );
    let barrier = worker
        .demand()
        .begin_open_publication(fixture.target.clone())
        .unwrap();
    assert!(
        registry
            .snapshot()
            .unwrap()
            .forced_open_unavailable()
            .contains(&fixture.target)
    );
    let masked = query_evidence(&routes, &queries);
    let mut input = FilterValuesInputV1::for_term(fixture.target.term().clone());
    input.campuses = vec![fixture.target.campus().clone()];
    input.open_statuses = vec![LiveOpenStateV1::Open];
    let open_only = search_request(FilterRequestV1::new(
        NormalizedFilterValuesV1::try_new(input).unwrap(),
    ));
    let explanation = || {
        let result: CourseQueryResponseV1 =
            success_data(&routes.handle(open_only.clone()), open_only.path());
        assert_eq!(result.items.len(), 1);
        result.items.into_iter().next().unwrap().explanation
    };
    let during = explanation();
    assert_eq!(during.outcome(), bcsp_contracts::MatchOutcome::Uncertain);
    assert_eq!(
        during
            .reasons()
            .iter()
            .map(|r| r.code())
            .collect::<Vec<_>>(),
        [MatchReasonCode::SourceUnavailable]
    );
    drop(barrier);
    assert_eq!(explanation().outcome(), bcsp_contracts::MatchOutcome::Match);
    assert_eq!(query_evidence(&routes, &queries), original);
    assert!(
        registry
            .snapshot()
            .unwrap()
            .forced_open_unavailable()
            .is_empty()
    );
    worker.shutdown().await;
    for (evidence, original) in masked.iter().zip(original) {
        assert_eq!(
            (evidence.state, evidence.uncertainty),
            (
                LiveOpenStateV1::Open,
                Some(MatchReasonCode::SourceUnavailable)
            )
        );
        assert_eq!(
            (evidence.observed_at, evidence.fresh_until),
            (original.observed_at, original.fresh_until)
        );
    }
}

fn replacement(target: &TermCampusKey, suffix: u8) -> CatalogRefreshCommand {
    let bytes = serde_json::to_vec(&json!([{
        "campusCode": target.campus(), "courseString": "01:640:221",
        "subject": "640", "subjectDescription": "Statistics", "courseNumber": "221",
        "title": "Topaz Statistics",
        "coreCodes": [{"coreCode": "QQR", "coreCodeDescription": "Quantitative Reasoning"}],
        "sections": [{"campusCode": target.campus(), "index": "10002", "number": "02", "meetingTimes": []}]
    }])).unwrap();
    let catalog = normalize_target(
        target.clone(),
        decode_catalog_payload(&bytes).unwrap(),
        SourceProvenance::from_body("TEST_CATALOG", STARTED, &bytes),
    )
    .unwrap();
    to_catalog_refresh_command(&catalog, trace(suffix), STARTED, COMPLETED).unwrap()
}

fn new_section(target: &TermCampusKey) -> SectionKey {
    SectionKey::try_new(target.term().as_str(), target.campus().as_str(), "10002").unwrap()
}

fn replace_ready_catalog(storage: &mut OperationalStorage, target: &TermCampusKey) {
    let published = storage
        .apply_catalog_refresh(
            replacement(target, 40),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    assert!(matches!(
        published,
        PublishOutcome::AppliedChanged {
            content_version: 2,
            ..
        }
    ));
    publish_open_with_suffix(storage, target, &new_section(target), 2, 41, 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_candidate_commits_only_open_and_serves_the_same_lkg_as_the_status_routes() {
    let fixture = fixture();
    let routes = fixture.routes.with_prepared_admission_wait(SHORT_WAIT);
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let old_status: OpenSectionStatusV1 = post(
        &routes,
        PRODUCT_OPEN_SECTION_STATUS_PATH,
        OpenSectionStatusRequestV1::new(fixture.section.clone()),
    );
    let barrier = worker.demand().begin_publication().unwrap();
    {
        let mut storage = fixture.storage.lock().unwrap();
        storage
            .stage_catalog_refresh(replacement(&fixture.target, 40))
            .unwrap();
        let decision = EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty;
        let candidate = storage
            .candidate_open_catalog_snapshot(&trace(40), decision)
            .unwrap()
            .unwrap();
        storage
            .begin_candidate_open_pull_attempt(
                &candidate,
                &BeginOpenPullAttemptCommand {
                    attempt_id: trace(41),
                    run_id: trace(42),
                    target: fixture.target.clone(),
                    captured_catalog_content_version: candidate.catalog.content_version,
                    rutgers_day: "2026-07-17".into(),
                    started_at: STARTED.into(),
                    lane: OpenRequestLane::FirstLoad,
                    requested_interval_seconds: Some(30),
                    effective_interval_seconds: Some(30),
                    schedule_lag_ms: Some(0),
                },
            )
            .unwrap();
        let committed = storage
            .finish_candidate_open_pull_success(
                trace(40),
                decision,
                FinishOpenPullSuccessCommand {
                    gate_hold: true,
                    gate_catalog_set_identity: None,
                    attempt_id: trace(41),
                    completed_at: COMPLETED.into(),
                    open_sections: vec![new_section(&fixture.target)],
                    source_value_count: 1,
                    watched_sections: vec![],
                    http: OpenHttpAuditMetadata {
                        http_status: Some(200),
                        cache_status: Some(OpenCacheStatus::Miss),
                        decoded_bytes: Some(9),
                        decoded_body_sha256: Some(BODY_SHA256.into()),
                        content_type: Some("application/json".into()),
                        ..Default::default()
                    },
                },
                bcsp_catalog::CATALOG_DERIVATION_VERSION,
            )
            .unwrap();
        assert!(committed.catalog.is_none());
        assert_eq!(
            committed.open.classification,
            OpenAttemptClassification::SuspectPartialSnapshot
        );
        assert!(committed.open.observation_commit.is_none());
    }
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit_as_open(fixture.target.clone());
    let requests = four_queries(&fixture.target, "01:198:111", &fixture.section);
    for req in &requests {
        assert_blocked(&routes, req);
    }
    held.release();
    await_rebuild(&routes.prepared_serving_registry());
    let status: OpenSectionStatusV1 = post(
        &routes,
        PRODUCT_OPEN_SECTION_STATUS_PATH,
        OpenSectionStatusRequestV1::new(fixture.section.clone()),
    );
    assert_eq!(status.state, OpenState::Open);
    assert_eq!(
        status.catalog_content_version,
        old_status.catalog_content_version
    );
    assert_eq!(status.last_observation_id, old_status.last_observation_id);
    let unavailable = status
        .freshness
        .uncertainty
        .map(|_| MatchReasonCode::SourceUnavailable);
    for e in query_evidence(&routes, &requests) {
        assert_eq!(e.state, LiveOpenStateV1::Open);
        assert_eq!(e.observed_at, status.freshness.observed_at);
        assert_eq!(e.fresh_until, status.freshness.fresh_until);
        assert_eq!(e.uncertainty, unavailable);
    }
    let candidate_detail = request(
        PRODUCT_SECTION_DETAIL_PATH,
        SectionDetailRequestV1::new(new_section(&fixture.target)),
    );
    assert_eq!(routes.handle(candidate_detail).status(), 404);
    worker.shutdown().await;
}

fn options_request(target: &TermCampusKey, field: FilterOptionsFieldV2) -> ExtensionRequest {
    request(
        PRODUCT_FILTER_OPTIONS_PATH,
        FilterOptionsRequestV2 {
            contract_version: QUERY_CONTRACT_VERSION,
            term: target.term().clone(),
            campuses: vec![target.campus().clone()],
            field,
            query: None,
            limit: Some(50),
        },
    )
}

fn validation_request(target: &TermCampusKey) -> ExtensionRequest {
    let mut input = FilterValuesInputV1::for_term(target.term().clone());
    input.campuses = vec![target.campus().clone()];
    input.text = Some(FilterSearchTextV1::try_from("topaz computer").unwrap());
    input.core.codes = ["CCO", "QQR"]
        .into_iter()
        .map(|code| code.try_into().unwrap())
        .collect();
    request(
        PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
        DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
            NormalizedFilterValuesV1::try_new(input).unwrap(),
        )),
    )
}

fn three_targets() -> (Fixture, [TermCampusKey; 3]) {
    let fixture = fixture();
    let targets = [
        fixture.target.clone(),
        target_key("72026", "NK"),
        target_key("92026", "NB"),
    ];
    publish_discovery_targets(
        &mut fixture.storage.lock().unwrap(),
        &[("72026", true), ("92026", true)],
        &[
            ("72026", "NB", true),
            ("72026", "NK", true),
            ("92026", "NB", true),
        ],
        20,
    );
    publish_ready_target(&fixture.storage, &targets[1], 21);
    publish_ready_target(&fixture.storage, &targets[2], 24);
    fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    (fixture, targets)
}

fn fixed_runtime() -> SharedRuntimeContext<FixedClock, FixedRefreshPolicyProvider> {
    SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(window_now()),
        fixed_public_policy(),
    )
}

fn cold_routes(fixture: &Fixture) -> Routes {
    let open = fixture.routes.open_runtime();
    let oracle = SharedProductRoutes::new_with_service_status(
        fixture.storage.clone(),
        fixed_runtime(),
        open.clone(),
        fixture.status.clone(),
    );
    let registry = oracle.prepared_serving_registry();
    let initial = registry.snapshot().unwrap();
    let cold = build_prepared_serving_snapshot(
        &mut fixture.storage.lock().unwrap(),
        &fixed_runtime(),
        &open,
        ServiceRuntimeV1::Public,
    )
    .unwrap();
    registry
        .publish_if_unchanged(Some(initial.generation()), cold)
        .unwrap();
    oracle
}

fn assert_cold_parity(fixture: &Fixture, targets: &[TermCampusKey; 3], replaced: bool) {
    let oracle = cold_routes(fixture);
    let mut requests = vec![
        request(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            CatalogDiscoveryRequestV1::new(),
        ),
        ExtensionRequest::new(RequestMethod::Get, PRODUCT_FILTER_SCHEMA_PATH, None, vec![]),
        ExtensionRequest::new(
            RequestMethod::Get,
            PRODUCT_SERVICE_STATUS_PATH,
            None,
            vec![],
        ),
    ];
    for target in targets {
        let (group, section, word) = if replaced && target == &targets[1] {
            ("01:640:221", new_section(target), "topaz")
        } else {
            ("01:198:111", section_10001(target), "computer")
        };
        requests.extend(four_queries(target, group, &section));
        requests.extend([
            search_request(filters(target, Some(word))),
            options_request(target, FilterOptionsFieldV2::Keyword),
            validation_request(target),
            request(
                PRODUCT_OPEN_STATUS_PATH,
                OpenStatusRequestV1::new(target.clone().into()),
            ),
            request(
                PRODUCT_OPEN_BATCH_STATUS_PATH,
                OpenBatchStatusRequestV1::new(target.clone().into(), vec![section.clone()]),
            ),
            request(
                PRODUCT_OPEN_SECTION_STATUS_PATH,
                OpenSectionStatusRequestV1::new(section),
            ),
        ]);
    }
    // An implicit cross-campus query also exercises merged FTS ranks and ordering.
    requests.push(search_request(FilterRequestV1::new(
        NormalizedFilterValuesV1::for_term(targets[0].term().clone()),
    )));
    for req in requests {
        let path = req.path().to_owned();
        let actual = fixture.routes.handle(req.clone());
        let expected = oracle.handle(req);
        assert_eq!(
            expected.status(),
            200,
            "{path}: {}",
            String::from_utf8_lossy(expected.body())
        );
        assert_eq!(actual.status(), expected.status(), "{path}");
        assert_eq!(actual.body(), expected.body(), "{path}");
    }
}

#[test]
fn three_ready_targets_match_cold_routes_after_each_catalog_and_open_change() {
    let (fixture, targets) = three_targets();
    assert_cold_parity(&fixture, &targets, false);
    let changed = &targets[1];
    replace_ready_catalog(&mut fixture.storage.lock().unwrap(), changed);
    fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    assert_cold_parity(&fixture, &targets, true);

    let discovery: CatalogDiscoveryResponseV1 = post(
        &fixture.routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    let subjects: Vec<_> = discovery
        .subjects
        .iter()
        .filter(|s| &s.target == changed)
        .map(|s| s.code.as_str())
        .collect();
    assert_eq!(subjects, ["640"]);
    let core = discovery
        .core_code_dictionaries
        .iter()
        .find(|d| &d.target == changed)
        .unwrap();
    assert_eq!(core.content_version.get(), 2);
    assert_eq!(
        core.options
            .iter()
            .map(|o| o.code.as_str())
            .collect::<Vec<_>>(),
        ["QQR"]
    );
    let options: FilterOptionsResponseV2 = success_data(
        &fixture
            .routes
            .handle(options_request(changed, FilterOptionsFieldV2::Keyword)),
        "new vocabulary",
    );
    assert_eq!(options.target_versions[0].content_version.get(), 2);
    assert!(options.options.iter().any(|o| o.value == "topaz"));
    assert!(!options.options.iter().any(|o| o.value == "computer"));
    let invalid: DynamicFilterValidationResponseV3 = success_data(
        &fixture.routes.handle(validation_request(changed)),
        "removed values",
    );
    assert_eq!(invalid.target_versions[0].content_version.get(), 2);
    assert_eq!(
        invalid
            .invalid_values
            .iter()
            .map(|i| i.value.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["CCO", "computer"])
    );
    let search = success(
        &fixture.routes,
        &search_request(filters(changed, Some("topaz"))),
    );
    assert_eq!(search["page"]["total"], 1);
    assert_eq!(
        search["items"][0]["group"]["key"]["courseString"],
        "01:640:221"
    );
    assert_eq!(
        fixture
            .routes
            .handle(request(
                PRODUCT_SECTION_DETAIL_PATH,
                SectionDetailRequestV1::new(section_10001(changed))
            ))
            .status(),
        404
    );

    let section = new_section(changed);
    publish_open_state_with_suffix(
        &mut fixture.storage.lock().unwrap(),
        changed,
        &section,
        2,
        43,
        44,
        false,
    );
    rebuild_prepared_open_from_access(
        &fixture.storage,
        &fixed_runtime(),
        &fixture.routes.open_runtime(),
        std::slice::from_ref(changed),
        &fixture.routes.prepared_serving_registry(),
    )
    .unwrap();
    let values = query_evidence(
        &fixture.routes,
        &four_queries(changed, "01:640:221", &section),
    );
    assert!(values.iter().all(|e| e.state == LiveOpenStateV1::Closed));
    assert_cold_parity(&fixture, &targets, true);
}

#[test]
fn same_content_catalog_republication_preserves_the_new_observation_in_discovery() {
    let (fixture, targets) = three_targets();
    let target = &targets[1];
    let version = publish_catalog_subject(
        &mut fixture.storage.lock().unwrap(),
        target,
        "198",
        "Computer Science",
        52,
        "2026-07-17T12:00:03Z",
        "2026-07-17T12:00:04Z",
    );
    assert_eq!(version, 1);
    let phases = performance_trace(|| {
        fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    });
    assert!(
        phases.catalog_loads.is_empty(),
        "same content only updates publication provenance"
    );
    let next = fixture
        .routes
        .prepared_serving_registry()
        .snapshot()
        .unwrap();
    let subject = next
        .discovery()
        .subjects
        .iter()
        .find(|s| &s.target == target)
        .unwrap();
    let CatalogSubjectProvenanceV1::Catalog { catalog, .. } = &subject.provenance else {
        panic!("expected a catalog-derived subject");
    };
    assert_eq!(catalog.observation_id, trace(52));
    let core = next
        .discovery()
        .core_code_dictionaries
        .iter()
        .find(|d| &d.target == target)
        .unwrap();
    assert_eq!(core.provenance.observation_id, trace(52));
    assert_eq!(
        next.catalogs(std::slice::from_ref(target)).unwrap()[0]
            .provenance
            .observation_id,
        trace(52)
    );
    assert_cold_parity(&fixture, &targets, false);
}

#[test]
fn changed_selector_removes_deselected_dictionaries_and_preserves_ready_target_queries() {
    let (fixture, targets) = three_targets();
    publish_discovery_targets(
        &mut fixture.storage.lock().unwrap(),
        &[("72026", true), ("92026", true)],
        &[
            ("72026", "NB", true),
            ("72026", "NK", false),
            ("92026", "NB", true),
        ],
        53,
    );
    let next = fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    assert!(!next.is_discovered(&targets[1]));
    assert!(next.is_ready(&targets[1]));
    assert!(
        next.discovery()
            .subjects
            .iter()
            .all(|s| s.target != targets[1])
    );
    assert!(
        next.discovery()
            .core_code_dictionaries
            .iter()
            .all(|d| d.target != targets[1])
    );
    assert_cold_parity(&fixture, &targets, false);
}

#[test]
fn selector_subject_replacement_and_removal_preserve_cold_catalog_provenance() {
    let fixture = fixture();
    let discovery = request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    for (id, selector_subject) in [(54, true), (55, false)] {
        let subjects = if selector_subject {
            vec![
                json!({"termId":"72026", "campusCode":"NB", "subjectCode":"198", "display":"Selector label", "enabled":true}),
            ]
        } else {
            vec![]
        };
        let bytes = serde_json::to_vec(&json!({
            "terms":[{"termId":"72026", "year":2026, "termCode":"7", "published":true}],
            "campuses":[{"campusCode":"NB", "enabled":true}],
            "targets":[{"termId":"72026", "campusCode":"NB", "enabled":true}],
            "subjects":subjects
        }))
        .unwrap();
        let selector = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::selector(
            decode_discovery_payload(&bytes).unwrap(),
            SourceProvenance::from_body("TEST_SELECTOR", STARTED, &bytes),
        )])
        .unwrap();
        fixture
            .storage
            .lock()
            .unwrap()
            .apply_discovery_refresh(
                to_discovery_refresh_command(&selector, trace(id), STARTED, COMPLETED).unwrap(),
            )
            .unwrap();
        let reads = performance_phases(|| {
            fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
        });
        assert_eq!(
            reads
                .get("sqlite_discovery_catalog_load")
                .copied()
                .unwrap_or(0),
            usize::from(!selector_subject)
        );
        let projected = fixture.routes.handle(discovery.clone());
        assert_eq!(projected.status(), 200);
        assert_eq!(
            projected.body(),
            cold_routes(&fixture).handle(discovery.clone()).body()
        );
        let data: CatalogDiscoveryResponseV1 = success_data(&projected, "replaced subjects");
        assert_eq!(data.subjects.len(), 1);
        assert_eq!(
            matches!(
                data.subjects[0].provenance,
                CatalogSubjectProvenanceV1::Discovery { .. }
            ),
            selector_subject
        );
        let label = if selector_subject {
            "Selector label"
        } else {
            "Computer Science"
        };
        assert_eq!(
            data.subjects[0].label,
            CatalogFieldKnowledge::present(label.to_owned())
        );
    }
}

// The worker uses the production clock for its authoritative comparison. Bind
// the initial snapshot to that window so a calendar mismatch cannot cause a retry.
async fn check_failed_full_rebuild(changed: bool) {
    let directory = tempfile::tempdir().unwrap();
    let storage = Arc::new(Mutex::new(
        OperationalStorage::open(directory.path().join("failure.sqlite")).unwrap(),
    ));
    let now = OffsetDateTime::now_utc();
    let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Public).unwrap();
    let term = window.next_term().as_str();
    let target = target_key(term, "NB");
    publish_discovery_targets(
        &mut storage.lock().unwrap(),
        &[(term, true)],
        &[(term, "NB", true)],
        1,
    );
    publish_ready_target(&storage, &target, 2);
    let routes = routes_at(
        storage.clone(),
        now,
        fixed_public_policy(),
        ServiceRuntimeV1::Public,
    )
    .with_prepared_admission_wait(SHORT_WAIT);
    let registry = routes.prepared_serving_registry();
    let original = registry.snapshot().unwrap();
    let failing = Arc::new(AtomicBool::new(true));
    let (attempt, attempts) = mpsc::channel();
    let refuse = failing.clone();
    let worker = PreparedServingRebuildRuntime::spawn(
        storage.clone(),
        move || {
            if refuse.load(Ordering::Acquire) {
                attempt.send(()).unwrap();
                Err(RefreshPolicyReadError)
            } else {
                fixed_public_policy().refresh_policy()
            }
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
    );
    let barrier = worker.demand().begin_publication().unwrap();
    if changed {
        replace_ready_catalog(&mut storage.lock().unwrap(), &target);
    }
    barrier.commit();
    attempts.recv_timeout(WAIT).expect("first build attempted");
    if changed {
        attempts
            .recv_timeout(WAIT)
            .expect("a failed changed generation is retried");
        for req in four_queries(&target, "01:198:111", &section_10001(&target)) {
            assert_blocked(&routes, &req);
        }
        assert_blocked(
            &routes,
            &request(
                PRODUCT_CATALOG_DISCOVERY_PATH,
                CatalogDiscoveryRequestV1::new(),
            ),
        );
        failing.store(false, Ordering::Release);
        await_rebuild(&registry);
        assert!(!Arc::ptr_eq(
            original.generation(),
            registry.snapshot().unwrap().generation()
        ));
        assert_eq!(
            success(&routes, &search_request(filters(&target, Some("topaz"))))["page"]["total"],
            1
        );
    } else {
        await_rebuild(&registry);
        assert!(Arc::ptr_eq(
            original.generation(),
            registry.snapshot().unwrap().generation()
        ));
        assert_eq!(
            success(&routes, &search_request(filters(&target, Some("computer"))))["page"]["total"],
            1
        );
    }
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_full_rebuild_releases_unchanged_authoritative_generation() {
    check_failed_full_rebuild(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_full_rebuild_keeps_changed_authoritative_generation_closed_until_recovery() {
    check_failed_full_rebuild(true).await;
}

fn assert_target_reads_succeed(routes: &Routes, target: &TermCampusKey) {
    for req in four_queries(target, "01:198:111", &section_10001(target)) {
        success(routes, &req);
    }
    success(
        routes,
        &options_request(target, FilterOptionsFieldV2::Keyword),
    );
    success(routes, &validation_request(target));
}

fn implicit_search(target: &TermCampusKey) -> ExtensionRequest {
    search_request(FilterRequestV1::new(NormalizedFilterValuesV1::for_term(
        target.term().clone(),
    )))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_open_allows_catalog_reads_and_disjoint_queries_with_zero_wait() {
    let (fixture, [summer_nb, summer_nk, fall_nb]) = three_targets();
    let routes = fixture.routes.with_prepared_admission_wait(Duration::ZERO);
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let registry = routes.prepared_serving_registry();
    let barrier = worker
        .demand()
        .begin_open_publication(summer_nb.clone())
        .unwrap();
    publish_open_state_with_suffix(
        &mut fixture.storage.lock().unwrap(),
        &summer_nb,
        &section_10001(&summer_nb),
        1,
        60,
        61,
        false,
    );
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit();
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotRebuilding)
    ));
    assert_target_reads_succeed(&routes, &summer_nk);
    assert_target_reads_succeed(&routes, &fall_nb);
    success(&routes, &implicit_search(&fall_nb));
    success(
        &routes,
        &request(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            CatalogDiscoveryRequestV1::new(),
        ),
    );
    success(
        &routes,
        &options_request(&summer_nb, FilterOptionsFieldV2::Keyword),
    );
    success(&routes, &validation_request(&summer_nb));

    let routes = routes.with_prepared_admission_wait(SHORT_WAIT);
    assert_blocked(&routes, &search_request(filters(&summer_nb, None)));
    assert_blocked(&routes, &implicit_search(&summer_nb));
    assert_eq!(registry.snapshot_wait_timeouts(), 2);
    held.release();
    await_rebuild(&registry);
    assert!(
        query_evidence(
            &routes,
            &four_queries(&summer_nb, "01:198:111", &section_10001(&summer_nb))
        )
        .iter()
        .all(|e| e.state == LiveOpenStateV1::Closed)
    );
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_catalog_gates_its_queries_and_global_discovery_but_admits_disjoint_targets() {
    let (fixture, [summer_nb, summer_nk, fall_nb]) = three_targets();
    let routes = fixture.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let demand = worker.demand();
    let discovery = request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    let first = demand.begin_target_publication(summer_nk.clone()).unwrap();
    assert_blocked(&routes, &discovery);
    assert_blocked(&routes, &validation_request(&summer_nk));
    assert_target_reads_succeed(&routes, &summer_nb);
    drop(first);
    success(&routes, &discovery);
    assert_target_reads_succeed(&routes, &summer_nk);

    let barrier = demand.begin_target_publication(summer_nk.clone()).unwrap();
    replace_ready_catalog(&mut fixture.storage.lock().unwrap(), &summer_nk);
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit();
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotRebuilding)
    ));
    assert_target_reads_succeed(&routes, &fall_nb);
    assert_target_reads_succeed(&routes, &summer_nb);
    success(&routes, &implicit_search(&fall_nb));
    let routes = routes.with_prepared_admission_wait(SHORT_WAIT);
    for req in four_queries(&summer_nk, "01:198:111", &section_10001(&summer_nk)) {
        assert_blocked(&routes, &req);
    }
    assert_blocked(
        &routes,
        &options_request(&summer_nk, FilterOptionsFieldV2::Keyword),
    );
    assert_blocked(&routes, &validation_request(&summer_nk));
    assert_blocked(&routes, &implicit_search(&summer_nb));
    assert_blocked(&routes, &discovery);
    assert_eq!(registry.snapshot_wait_timeouts(), 8);
    held.release();
    await_rebuild(&registry);
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn narrowing_a_target_catalog_ticket_to_open_releases_its_dictionary_waiters() {
    let (fixture, [summer_nb, summer_nk, fall_nb]) = three_targets();
    let routes = Arc::new(fixture.routes.with_prepared_admission_wait(WAIT));
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let barrier = worker
        .demand()
        .begin_target_publication(summer_nb.clone())
        .unwrap();
    let query = options_request(&summer_nb, FilterOptionsFieldV2::Keyword);
    let waiting_routes = routes.clone();
    let waiting = tokio::task::spawn_blocking(move || waiting_routes.handle(query));
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit_as_open(summer_nb.clone());
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status(), 200);
    assert!(registry.snapshot().is_err());
    success(
        &routes,
        &request(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            CatalogDiscoveryRequestV1::new(),
        ),
    );
    assert_target_reads_succeed(&routes, &summer_nk);
    assert_target_reads_succeed(&routes, &fall_nb);
    held.release();
    await_rebuild(&registry);
    worker.shutdown().await;
}

#[test]
fn full_rebuild_reads_only_changed_catalog_rows_and_matches_a_fresh_cold_build() {
    let (fixture, targets) = three_targets();
    let changed = &targets[1];
    let cold = || {
        build_prepared_serving_snapshot(
            &mut fixture.storage.lock().unwrap(),
            &fixed_runtime(),
            &fixture.routes.open_runtime(),
            ServiceRuntimeV1::Public,
        )
        .unwrap();
    };
    let expected = targets
        .iter()
        .map(|target| (format!("{target:?}"), 1))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(performance_trace(cold).catalog_loads, expected);
    replace_ready_catalog(&mut fixture.storage.lock().unwrap(), changed);
    let rebuild = || {
        fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    };
    assert_eq!(
        performance_trace(rebuild).catalog_loads,
        BTreeMap::from([(format!("{changed:?}"), 1)])
    );
    assert!(performance_trace(rebuild).catalog_loads.is_empty());
    assert_cold_parity(&fixture, &targets, true);
}

#[test]
fn a_same_version_republication_during_reuse_discards_the_mixed_build() {
    let (fixture, targets) = three_targets();
    let changed = targets[1].clone();
    let writer = fixture.storage.clone();
    let calls = AtomicUsize::new(0);
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        || {
            // The first clock read selects the term window. The next timestamps
            // an Open projection after the previous Catalogs have been reused.
            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                assert_eq!(
                    publish_catalog_subject(
                        &mut writer
                            .try_lock()
                            .expect("file-backed build released the writer"),
                        &changed,
                        "198",
                        "Computer Science",
                        80,
                        STARTED,
                        COMPLETED
                    ),
                    1
                );
            }
            window_now()
        },
        fixed_public_policy(),
    );
    let registry = fixture.routes.prepared_serving_registry();
    let pinned = registry.snapshot().unwrap();
    let result = bcsp_application::rebuild_prepared_serving_from_access(
        &fixture.storage,
        &runtime,
        &fixture.routes.open_runtime(),
        ServiceRuntimeV1::Public,
        &registry,
    );
    assert!(matches!(
        result,
        Err(PreparedServingError::PublicationChanged)
    ));
    assert!(Arc::ptr_eq(
        pinned.generation(),
        registry.snapshot().unwrap().generation()
    ));
    let retried = fixture.routes.rebuild_prepared_serving_snapshot().unwrap();
    assert_eq!(
        retried.catalogs(std::slice::from_ref(&changed)).unwrap()[0]
            .provenance
            .observation_id,
        trace(80)
    );
    assert_cold_parity(&fixture, &targets, false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_catalog_failure_keeps_its_scope_closed_while_other_tickets_finish() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("target-retry.sqlite");
    let storage = Arc::new(Mutex::new(OperationalStorage::open(&database).unwrap()));
    let now = OffsetDateTime::now_utc();
    let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Public).unwrap();
    let term = window.next_term().as_str();
    let (changed, other) = (target_key(term, "NK"), target_key(term, "NB"));
    publish_discovery_targets(
        &mut storage.lock().unwrap(),
        &[(term, true)],
        &[(term, "NK", true), (term, "NB", true)],
        1,
    );
    publish_ready_target(&storage, &changed, 2);
    publish_ready_target(&storage, &other, 10);
    let routes = routes_at(
        storage.clone(),
        now,
        fixed_public_policy(),
        ServiceRuntimeV1::Public,
    )
    .with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let (attempt, attempts) = mpsc::channel();
    let worker = PreparedServingRebuildRuntime::spawn(
        storage.clone(),
        move || {
            attempt.send(()).unwrap();
            fixed_public_policy().refresh_policy()
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
    );
    let demand = worker.demand();
    let barrier = demand.begin_target_publication(changed.clone()).unwrap();
    let good_hash = {
        let mut db = storage.lock().unwrap();
        replace_ready_catalog(&mut db, &changed);
        db.target_state(&changed)
            .unwrap()
            .unwrap()
            .accepted_semantic_sha256
            .unwrap()
    };
    forge_catalog_hash(&database, &changed);
    barrier.commit();
    attempts.recv_timeout(WAIT).unwrap();
    attempts
        .recv_timeout(WAIT)
        .expect("failed target Catalog was retried");
    let discovery = request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_blocked(&routes, &discovery);
    assert_blocked(&routes, &search_request(filters(&changed, None)));
    assert_target_reads_succeed(&routes, &other);

    // Even an independently committed ticket on the unchanged target can
    // release after authoritative verification while the broken target retries.
    demand
        .begin_target_publication(other.clone())
        .unwrap()
        .commit();
    let routes = routes.with_prepared_admission_wait(WAIT);
    assert_target_reads_succeed(&routes, &other);
    let open = demand.begin_open_publication(other.clone()).unwrap();
    publish_open_state_with_suffix(
        &mut storage.lock().unwrap(),
        &other,
        &section_10001(&other),
        1,
        60,
        61,
        false,
    );
    open.commit();
    let evidence = query_evidence(
        &routes,
        &four_queries(&other, "01:198:111", &section_10001(&other)),
    );
    assert!(evidence.iter().all(|e| e.state == LiveOpenStateV1::Closed));

    // A stopped worker releases waiters immediately and retains a committed
    // Catalog ticket for its successor. A later worker retries the same epoch.
    worker.shutdown().await;
    let timeouts = registry.snapshot_wait_timeouts();
    assert_blocked(&routes, &discovery);
    assert_eq!(registry.snapshot_wait_timeouts(), timeouts);
    assert_eq!(
        success(&routes, &search_request(filters(&other, None)))["page"]["total"],
        1
    );
    let changed_rows = Connection::open(database).unwrap().execute(
        "UPDATE catalog_targets SET accepted_semantic_hash = ?1 WHERE term_id = ?2 AND campus_code = 'NK'",
        rusqlite::params![good_hash, term],
    ).unwrap();
    assert_eq!(changed_rows, 1);
    let restarted = spawn_prepared_worker(&storage, &routes);
    await_rebuild(&registry);
    assert_eq!(
        success(&routes, &search_request(filters(&changed, Some("topaz"))))["page"]["total"],
        1
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn a_failed_open_in_a_coalesced_batch_releases_the_other_targets_completed_ticket() {
    let (fixture, [a, b, _]) = three_targets();
    let database = fixture_database(&fixture);
    let routes = Arc::new(fixture.routes.with_prepared_admission_wait(WAIT));
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let demand = worker.demand();
    let bad = demand.begin_open_publication(a.clone()).unwrap();
    let good = demand.begin_open_publication(b.clone()).unwrap();
    // The stored LKG pointer cannot be decoded. Both commits reach the
    // single-threaded executor before its first opportunity to run the worker.
    tamper(
        &database,
        "UPDATE open_batch_state SET lkg_attempt_id = 'invalid' WHERE target_id = '72026/NB'",
    );
    publish_open_state_with_suffix(
        &mut fixture.storage.lock().unwrap(),
        &b,
        &section_10001(&b),
        1,
        60,
        61,
        false,
    );
    bad.commit();
    good.commit();
    let reader = routes.clone();
    let evidence = tokio::task::spawn_blocking(move || {
        query_evidence(&reader, &four_queries(&b, "01:198:111", &section_10001(&b)))
    })
    .await
    .unwrap();
    assert!(evidence.iter().all(|e| e.state == LiveOpenStateV1::Closed));
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotRebuilding)
    ));
    tamper(
        &database,
        &format!(
            "UPDATE open_batch_state SET lkg_attempt_id = '{}' WHERE target_id = '72026/NB'",
            trace(3)
        ),
    );
    tokio::task::spawn_blocking(move || await_rebuild(&registry))
        .await
        .unwrap();
    assert!(
        query_evidence(&routes, &four_queries(&a, "01:198:111", &section_10001(&a)))
            .iter()
            .all(|e| e.state == LiveOpenStateV1::Open)
    );
    worker.shutdown().await;
}
