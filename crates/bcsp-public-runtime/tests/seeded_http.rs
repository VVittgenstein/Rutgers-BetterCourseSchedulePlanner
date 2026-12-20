mod support;

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use bcsp_application::{
    ApplicationClock, ExtensionRequest, ExtensionResponse, ExtensionRoute,
    FixedRefreshPolicyProvider, OpenRuntimeSnapshotRegistry, PRODUCT_CATALOG_DISCOVERY_PATH,
    PRODUCT_COURSE_DETAIL_PATH, PRODUCT_COURSE_SEARCH_PATH, PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
    PRODUCT_FILTER_OPTIONS_PATH, PRODUCT_OPEN_BATCH_STATUS_PATH, PRODUCT_OPEN_SECTION_STATUS_PATH,
    PRODUCT_OPEN_STATUS_PATH, PRODUCT_SECTION_DETAIL_PATH, PRODUCT_SECTION_SEARCH_PATH,
    PRODUCT_SERVICE_STATUS_PATH, PreparedQueryService, PreparedServingSnapshot,
    ProductStorageAccess, ProductStorageLockError, RequestMethod, RouteExtension,
    ServiceStatusRegistry, SharedProductRoutes, SharedRuntimeContext,
    build_prepared_serving_snapshot, rebuild_prepared_open_from_access,
};
use bcsp_contracts::{
    CatalogDiscoveryRequestV1, CatalogDiscoveryResponseV1, CatalogFieldKnowledge,
    CatalogSubjectProvenanceV1, CourseDetailRequestV1, CourseQueryRequestV1, CourseQueryResponseV1,
    DynamicFilterValidationRequestV3, FilterFieldId, FilterOptionTargetVersionV2,
    FilterOptionsFieldV2, FilterOptionsRequestV2, FilterRequestV1, FilterSearchTextV1,
    FilterValuesInputV1, HttpRequestEnvelope, HttpSuccessEnvelope, LiveOpenStateV1,
    NormalizedFilterValuesV1, OpenBatchStatusRequestV1, OpenBatchStatusV1, OpenRefreshStatusV1,
    OpenSectionStatusRequestV1, OpenSectionStatusV1, OpenState, OpenStatusRequestV1,
    QUERY_CONTRACT_VERSION, SectionDetailRequestV1, SectionQueryRequestV1, SectionQueryResponseV1,
    ServiceRuntimeV1, ServiceStatusV2, TermCampusKey,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_open::{OpenCounterAudience, ProjectedOpenStatusV1, project_open_status};
use bcsp_operational_storage::{
    CourseTextSearchTokens, OperationalStorage, OperationalStorageInterruptHandle,
};
use bcsp_public_runtime::{
    PublicHostConfig, PublicProductRoutes, PublicRuntime, create_public_product_routes,
    fixed_public_refresh_policy,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use support::{CourseSpec, SeededTarget, SeededTerm};
use time::{Duration, OffsetDateTime};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

const AUTHORITY: &str = "planner.example.test";
const ORIGIN: &str = "https://planner.example.test";
const NO_STORE: &str = "no-store";

struct PublishCount(Arc<AtomicUsize>);

impl Visit for PublishCount {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "phase" && value == "prepared_snapshot_publish" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl<S: tracing::Subscriber> Layer<S> for PublishCount {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "bcsp_prepared_serving" {
            event.record(&mut PublishCount(self.0.clone()));
        }
    }
}

async fn response(request: RequestBuilder, expected: StatusCode, cache: &str) -> Response {
    let response = request.header("host", AUTHORITY).send().await.unwrap();
    checked_response(response, expected, cache)
}

fn checked_response(response: Response, expected: StatusCode, cache: &str) -> Response {
    assert_eq!(response.status(), expected, "{}", response.url());
    assert_eq!(
        response.headers()["cache-control"],
        cache,
        "{}",
        response.url()
    );
    response
}

#[tokio::test]
async fn seeded_public_routes_publish_once_and_serve_documents_assets_and_data() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = OperationalStorage::open(directory.path().join("serving.sqlite")).unwrap();
    let now = OffsetDateTime::now_utc();
    let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Public).unwrap();
    let target = TermCampusKey::try_new(window.next_term().as_str(), "NB").unwrap();
    let section = support::seed(&mut storage, &target, now);
    let storage = Arc::new(Mutex::new(storage));
    let open = Arc::new(OpenRuntimeSnapshotRegistry::default());
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(PublishCount(count.clone()));
    let routes = tracing::subscriber::with_default(subscriber, || {
        create_public_product_routes(storage.clone(), open.clone()).unwrap()
    });
    assert_eq!(
        count.load(Ordering::Relaxed),
        1,
        "prepared publishes during public startup"
    );
    assert_eq!(
        routes.service_status_registry().runtime(),
        ServiceRuntimeV1::Public
    );
    assert!(
        routes
            .prepared_serving_registry()
            .snapshot()
            .unwrap()
            .generation()
            .is_ready(&target)
    );
    let config =
        PublicHostConfig::try_new("127.0.0.1:0".parse().unwrap(), ORIGIN, "seeded").unwrap();
    let runtime = PublicRuntime::spawn_with_open_runtime(config, storage, Arc::new(routes), open)
        .await
        .unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let url = |path: &str| format!("http://{}{path}", runtime.address());

    let doc = response(client.get(url("/")), StatusCode::OK, NO_STORE)
        .await
        .text()
        .await
        .unwrap();
    let bootstrap = support::document_bootstrap(&doc);
    let data = &bootstrap["data"];
    assert_eq!(data["release"], "seeded");
    assert_eq!(
        data["currentFilters"]["values"]["term"],
        target.term().as_str()
    );
    let nonce = data["sessionNonce"].as_str().unwrap();
    let asset = support::module_asset(&doc);
    assert!(asset.starts_with("/assets/"));
    let cache = if asset
        .strip_prefix("/assets/public-")
        .and_then(|name| name.strip_suffix(".js"))
        .is_some_and(|hash| {
            hash.len() == 8
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
        "public, max-age=31536000, immutable"
    } else {
        NO_STORE
    };
    let module = response(client.get(url(asset)), StatusCode::OK, cache).await;
    assert!(!module.bytes().await.unwrap().is_empty());
    let direct = format!("/sections/{}/NB/{}", target.term(), support::INDEX);
    for path in ["/sections", "/watch", &direct, "/health/live", "/metrics"] {
        response(client.get(url(path)), StatusCode::OK, NO_STORE).await;
    }
    response(
        client.get(url("/health/ready")),
        StatusCode::SERVICE_UNAVAILABLE,
        NO_STORE,
    )
    .await;
    for path in [
        "/assets/missing.js",
        "/assets/missing-abcdefgh.js",
        "/asset-manifest.json",
        "/api/missing",
    ] {
        response(client.get(url(path)), StatusCode::NOT_FOUND, NO_STORE).await;
    }
    response(
        client.post(url("/health/live")),
        StatusCode::METHOD_NOT_ALLOWED,
        NO_STORE,
    )
    .await;
    let scoped = format!(
        "{PRODUCT_SERVICE_STATUS_PATH}?activeTerm={}&activeCampus=NB",
        target.term()
    );
    for request in [
        client.get(url(PRODUCT_SERVICE_STATUS_PATH)),
        client.get(url(&scoped)).header("x-bcsp-session", nonce),
    ] {
        let status: Value = response(request, StatusCode::OK, NO_STORE)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(status["data"]["runtime"], "PUBLIC");
        assert!(
            status["data"]["targets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["target"] == serde_json::json!(target) && row["usable"] == true)
        );
    }
    let post = |path| {
        client
            .post(url(path))
            .header("origin", ORIGIN)
            .header("x-bcsp-session", nonce)
    };
    let mut filters = FilterValuesInputV1::for_term(target.term().clone());
    filters.campuses.push(target.campus().clone());
    filters.text = Some(FilterSearchTextV1::try_from("Algorithms").unwrap());
    let query = CourseQueryRequestV1 {
        filters: FilterRequestV1::new(NormalizedFilterValuesV1::try_new(filters).unwrap()),
        page: Default::default(),
        sort: Default::default(),
    };
    let courses: Value = response(
        post(PRODUCT_COURSE_SEARCH_PATH).json(&HttpRequestEnvelope::new(query)),
        StatusCode::OK,
        NO_STORE,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(courses["data"]["page"]["total"], 1);
    assert_eq!(
        courses["data"]["items"][0]["group"]["key"]["courseString"],
        support::COURSE
    );
    let batch = OpenBatchStatusRequestV1::new(target.into(), vec![section.clone()]);
    let open: Value = response(
        post(PRODUCT_OPEN_BATCH_STATUS_PATH).json(&HttpRequestEnvelope::new(batch)),
        StatusCode::OK,
        NO_STORE,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(open["data"]["sections"].as_array().unwrap().len(), 1);
    assert_eq!(
        open["data"]["sections"][0]["sectionKey"],
        serde_json::json!(section)
    );
    assert_eq!(open["data"]["sections"][0]["state"], "OPEN");
    runtime.shutdown().await.expect("drain the public host");
    directory.close().expect("release the file-backed fixture");
}

// The Public host dispatches HTTP requests on Tokio's blocking pool. Install the
// same subscriber around the real route handler there and around startup on this thread.
struct TracedPublicRoutes {
    routes: PublicProductRoutes,
    dispatch: tracing::Dispatch,
}

impl RouteExtension for TracedPublicRoutes {
    fn route_inventory(&self) -> &'static [ExtensionRoute] {
        self.routes.route_inventory()
    }

    fn handle(&self, request: ExtensionRequest) -> ExtensionResponse {
        tracing::dispatcher::with_default(&self.dispatch, || self.routes.handle(request))
    }
}

struct PublicSession {
    client: Client,
    base: String,
    nonce: String,
    calendar: PublicCalendar,
}

#[derive(Debug)]
enum ReseedWindow {
    CalendarRollover,
}

type WindowResult<T> = Result<T, ReseedWindow>;
type PublicCalendar = (RutgersTermWindow, String);

fn check_calendar(calendar: &PublicCalendar, at: OffsetDateTime) -> WindowResult<()> {
    if &public_calendar(at) != calendar {
        return Err(ReseedWindow::CalendarRollover);
    }
    Ok(())
}

// A response spanning Rutgers midnight can belong to the next calendar window.
// Check the date before interpreting that response. Assertion failures propagate separately.
async fn window_response(
    request: RequestBuilder,
    calendar: &PublicCalendar,
) -> WindowResult<Response> {
    let response = request.header("host", AUTHORITY).send().await.unwrap();
    check_calendar(calendar, OffsetDateTime::now_utc())?;
    Ok(checked_response(response, StatusCode::OK, NO_STORE))
}

impl PublicSession {
    async fn connect(address: SocketAddr, start: OffsetDateTime) -> WindowResult<Self> {
        let client = Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{address}");
        let calendar = public_calendar(start);
        let document = window_response(client.get(format!("{base}/")), &calendar)
            .await?
            .text()
            .await
            .unwrap();
        let bootstrap = support::document_bootstrap(&document);
        Ok(Self {
            client,
            base,
            nonce: bootstrap["data"]["sessionNonce"].as_str().unwrap().into(),
            calendar,
        })
    }

    async fn data<T: DeserializeOwned>(&self, request: RequestBuilder) -> WindowResult<T> {
        Ok(window_response(request, &self.calendar)
            .await?
            .json::<HttpSuccessEnvelope<T>>()
            .await
            .unwrap()
            .into_data())
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        payload: &impl Serialize,
    ) -> WindowResult<T> {
        self.data(
            self.client
                .post(format!("{}{path}", self.base))
                .header("origin", ORIGIN)
                .header("x-bcsp-session", &self.nonce)
                .json(&HttpRequestEnvelope::new(payload)),
        )
        .await
    }

    async fn compared<T: DeserializeOwned + Debug + PartialEq>(
        &self,
        path: &str,
        payload: &impl Serialize,
        expected: T,
    ) -> WindowResult<T> {
        let actual = self.post(path, payload).await?;
        assert_eq!(actual, expected, "{path}");
        Ok(actual)
    }

    async fn compared_at_request_time<T: DeserializeOwned + Debug + PartialEq>(
        &self,
        path: &str,
        payload: &impl Serialize,
        reference_at: impl Fn(OffsetDateTime) -> T,
    ) -> WindowResult<T> {
        let before = OffsetDateTime::now_utc();
        let actual = self.post(path, payload).await?;
        let after = OffsetDateTime::now_utc();
        let mut expected = reference_at(before);
        if actual != expected && after > before {
            expected = reference_at(after);
        }
        assert_eq!(actual, expected, "{path} between {before} and {after}");
        Ok(actual)
    }
}

fn public_context<C: ApplicationClock>(
    clock: C,
) -> SharedRuntimeContext<C, FixedRefreshPolicyProvider> {
    SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        clock,
        FixedRefreshPolicyProvider::new(fixed_public_refresh_policy().unwrap()),
    )
}

struct ColdReference {
    db: OperationalStorage,
    snapshot: PreparedServingSnapshot,
}

impl ColdReference {
    fn open(path: &Path, at: OffsetDateTime) -> Self {
        let mut db = OperationalStorage::open(path).unwrap();
        let snapshot = build_prepared_serving_snapshot(
            &mut db,
            &public_context(|| at),
            &OpenRuntimeSnapshotRegistry::default(),
            ServiceRuntimeV1::Public,
        )
        .expect("cold Public generation");
        Self { db, snapshot }
    }

    fn target_versions(&self, targets: &[TermCampusKey]) -> Vec<FilterOptionTargetVersionV2> {
        targets
            .iter()
            .map(|target| {
                let state = self
                    .db
                    .target_state(target)
                    .unwrap()
                    .expect("published target");
                FilterOptionTargetVersionV2 {
                    target: target.clone(),
                    content_version: state.current_content_version.try_into().unwrap(),
                }
            })
            .collect()
    }

    // Replay status at its own observation time with a separate read-only connection.
    fn service_status(&self, at: OffsetDateTime, scope: Option<String>) -> ServiceStatusV2 {
        let reader = self
            .db
            .open_prepared_snapshot_reader()
            .unwrap()
            .expect("file-backed reader");
        let routes = SharedProductRoutes::new_with_service_status(
            Arc::new(Mutex::new(reader)),
            public_context(move || at),
            Arc::default(),
            Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Public)),
        );
        let result = routes.handle(ExtensionRequest::new(
            RequestMethod::Get,
            PRODUCT_SERVICE_STATUS_PATH,
            scope,
            vec![],
        ));
        assert_eq!(result.status(), 200);
        serde_json::from_slice::<HttpSuccessEnvelope<ServiceStatusV2>>(result.body())
            .unwrap()
            .into_data()
    }
}

async fn check_service_status(
    http: &PublicSession,
    cold: &ColdReference,
    terms: &[SeededTerm; 3],
    scope: Option<&SeededTarget>,
) -> WindowResult<()> {
    let query = scope.map(|t| {
        format!(
            "activeTerm={}&activeCampus={}",
            t.key.term(),
            t.key.campus()
        )
    });
    let mut request = http
        .client
        .get(format!("{}{PRODUCT_SERVICE_STATUS_PATH}", http.base));
    if let Some(target) = scope {
        request = request
            .query(&[
                ("activeTerm", target.key.term().as_str()),
                ("activeCampus", target.key.campus().as_str()),
            ])
            .header("x-bcsp-session", &http.nonce);
    }
    let before = OffsetDateTime::now_utc();
    let actual: ServiceStatusV2 = http.data(request).await?;
    let after = OffsetDateTime::now_utc();
    assert!(
        (before..=after).contains(&actual.observed_at),
        "service status observed at {}",
        actual.observed_at
    );
    assert_eq!(actual, cold.service_status(actual.observed_at, query));
    assert_eq!(actual.runtime, ServiceRuntimeV1::Public);
    assert_eq!(actual.term_window.current_term, terms[0].term);
    assert_eq!(actual.term_window.next_term, terms[1].term);
    assert_eq!(actual.targets.len(), 9);
    assert_eq!(actual.term_window.visible_terms.len(), 3);
    assert_eq!(actual.automatic_term_summaries.len(), 3);
    for (i, seeded) in terms.iter().enumerate() {
        let visible = &actual.term_window.visible_terms[i];
        assert_eq!(visible.term, seeded.term);
        assert_eq!(visible.relative_offset, i as i8);
        assert!(visible.auto_managed && visible.watchable && !visible.manual_pull_allowed);
        let summary = &actual.automatic_term_summaries[i];
        assert_eq!(summary.term, seeded.term);
        assert_eq!(
            (summary.ready_target_count, summary.total_target_count),
            (2, 3)
        );
    }
    assert_eq!(
        actual
            .targets
            .iter()
            .filter(|t| t.usable)
            .map(|t| &t.target)
            .collect::<BTreeSet<_>>(),
        terms
            .iter()
            .flat_map(|term| term.targets.iter().map(|t| &t.key))
            .collect()
    );
    Ok(())
}

async fn check_discovery(
    http: &PublicSession,
    cold: &mut ColdReference,
    terms: &[SeededTerm; 3],
) -> WindowResult<()> {
    let before = OffsetDateTime::now_utc();
    let actual: CatalogDiscoveryResponseV1 = http
        .post(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            &CatalogDiscoveryRequestV1::new(),
        )
        .await?;
    let after = OffsetDateTime::now_utc();
    assert!(
        (before..=after).contains(&actual.observed_at),
        "discovery observed at {}",
        actual.observed_at
    );
    assert_eq!(actual, cold.snapshot.discovery_at(actual.observed_at));
    let selector = cold.db.published_discovery_snapshot().unwrap();
    let joint_id = selector.state.last_success.as_ref().unwrap().observation_id;
    let expected_terms = terms.iter().map(|t| &t.term).collect::<BTreeSet<_>>();
    let targets: BTreeSet<_> = terms
        .iter()
        .flat_map(|t| t.targets.iter().map(|target| &target.key))
        .collect();
    // V1 carries term identity on each target. The selector also has explicit term rows.
    assert_eq!(
        selector
            .snapshot
            .terms
            .iter()
            .map(|t| &t.term_id)
            .collect::<BTreeSet<_>>(),
        expected_terms
    );
    assert_eq!(
        actual
            .targets
            .iter()
            .map(|t| t.key.term())
            .collect::<BTreeSet<_>>(),
        expected_terms
    );
    assert_eq!(
        selector
            .snapshot
            .campuses
            .iter()
            .map(|t| &t.target)
            .collect::<BTreeSet<_>>(),
        targets
    );
    assert_eq!(
        actual
            .targets
            .iter()
            .map(|t| &t.key)
            .collect::<BTreeSet<_>>(),
        targets
    );
    assert_eq!(actual.sources.len(), 1);
    assert_eq!(actual.targets.len(), targets.len());
    assert!(
        actual
            .targets
            .iter()
            .all(|t| t.provenance.observation_id == joint_id)
    );
    assert_eq!(actual.subjects.len(), targets.len() * 2);
    assert_eq!(actual.core_code_dictionaries.len(), targets.len());
    let mut publication_ids = BTreeSet::from([joint_id]);
    for target in terms.iter().flat_map(|term| &term.targets) {
        let catalog = cold
            .db
            .published_catalog_snapshot(&target.key)
            .unwrap()
            .unwrap();
        let open = cold.db.open_batch_state(&target.key).unwrap().unwrap();
        let attempt = cold
            .db
            .open_attempt(&open.lkg_attempt_id.unwrap())
            .unwrap()
            .unwrap();
        let revised = target.key.term() == &terms[1].term && target.key.campus().as_str() == "NK";
        assert_eq!(catalog.content_version, if revised { 2 } else { 1 });
        assert_eq!(
            attempt.captured_catalog_content_version,
            catalog.content_version
        );
        let observation = cold
            .db
            .open_batch_observation(&attempt.attempt_id)
            .unwrap()
            .unwrap();
        for id in [
            catalog.publication.observation_id,
            attempt.attempt_id,
            attempt.run_id,
            observation.observation_id,
        ] {
            assert!(publication_ids.insert(id), "duplicate publication ID {id}");
        }
        let selected = selector
            .snapshot
            .subjects
            .iter()
            .find(|s| s.term_id == *target.key.term() && s.campus_code == *target.key.campus())
            .unwrap();
        assert_eq!(selected.subject_code, target.common.spec.subject);
        assert_eq!(
            selected.display_name.as_deref(),
            Some(support::SELECTOR_SUBJECT_LABEL)
        );
        let dictionary = actual
            .core_code_dictionaries
            .iter()
            .find(|d| d.target == target.key)
            .unwrap();
        assert_eq!(dictionary.content_version.get(), catalog.content_version);
        assert_eq!(
            dictionary.provenance.observation_id,
            catalog.publication.observation_id
        );
        assert_eq!(dictionary.options.len(), target.courses().len());
        for course in target.courses() {
            let facts = &catalog
                .snapshot
                .course_variants
                .iter()
                .find(|v| v.key.group() == &course.group)
                .unwrap()
                .canonical_facts;
            let code = facts["subject"].as_str().unwrap();
            let subject = actual
                .subjects
                .iter()
                .find(|s| s.target == target.key && s.code.as_str() == code)
                .unwrap();
            let catalog_label = facts["subjectDescription"].as_str().unwrap();
            if code == selected.subject_code {
                assert_ne!(catalog_label, support::SELECTOR_SUBJECT_LABEL);
                assert_eq!(
                    subject.label,
                    CatalogFieldKnowledge::present(support::SELECTOR_SUBJECT_LABEL.into())
                );
                assert!(
                    matches!(&subject.provenance, CatalogSubjectProvenanceV1::Discovery { discovery } if discovery.observation_id == joint_id)
                );
            } else {
                assert_eq!(
                    subject.label,
                    CatalogFieldKnowledge::present(catalog_label.into())
                );
                assert!(
                    matches!(&subject.provenance, CatalogSubjectProvenanceV1::Catalog { content_version, catalog: source }
                    if content_version.get() == catalog.content_version && source.observation_id == catalog.publication.observation_id)
                );
            }
            let core = &facts["coreCodes"][0];
            let option = dictionary
                .options
                .iter()
                .find(|o| o.code == core["coreCode"].as_str().unwrap())
                .unwrap();
            assert_eq!(
                option.description,
                CatalogFieldKnowledge::present(
                    core["coreCodeDescription"].as_str().unwrap().into()
                )
            );
        }
    }
    Ok(())
}

fn band(spec: &CourseSpec) -> u32 {
    spec.number.parse::<u32>().unwrap() / 100 * 100
}

async fn check_options(
    http: &PublicSession,
    cold: &mut ColdReference,
    scope: &[SeededTarget],
) -> WindowResult<()> {
    use FilterOptionsFieldV2::*;
    let targets: Vec<_> = scope.iter().map(|t| t.key.clone()).collect();
    let expected_versions = cold.target_versions(&targets);
    let mut keywords = BTreeSet::new();
    for target in scope {
        let catalog = cold
            .db
            .published_catalog_snapshot(&target.key)
            .unwrap()
            .unwrap();
        let tokens = cold
            .db
            .published_course_fts_terms(&target.key, catalog.content_version, None, 100)
            .unwrap();
        assert_eq!(
            tokens.iter().cloned().collect::<BTreeSet<_>>(),
            target
                .courses()
                .iter()
                .flat_map(|c| c.spec.title.split_whitespace().map(str::to_ascii_lowercase))
                .collect()
        );
        keywords.extend(tokens);
        keywords.extend(
            catalog
                .snapshot
                .course_groups
                .iter()
                .map(|g| g.key.course_string().as_str().to_owned()),
        );
    }
    for field in [
        Keyword,
        CourseNumberBand,
        CourseLevel,
        Instructor,
        MeetingLocation,
        ExamCode,
    ] {
        let request = FilterOptionsRequestV2 {
            contract_version: QUERY_CONTRACT_VERSION,
            term: targets[0].term().clone(),
            campuses: targets.iter().map(|t| t.campus().clone()).collect(),
            field,
            query: None,
            limit: Some(100),
        };
        let reference = PreparedQueryService::new(&cold.snapshot)
            .filter_options(&targets, &request)
            .unwrap();
        let actual = http
            .compared(PRODUCT_FILTER_OPTIONS_PATH, &request, reference)
            .await?;
        let expected: BTreeSet<_> = if field == Keyword {
            keywords.clone()
        } else {
            scope
                .iter()
                .flat_map(SeededTarget::courses)
                .map(|c| match field {
                    CourseNumberBand => band(c.spec).to_string(),
                    CourseLevel => c.spec.level.into(),
                    Instructor => c.spec.instructor.into(),
                    MeetingLocation => c.spec.location.into(),
                    ExamCode => c.spec.exam.into(),
                    Keyword => unreachable!(),
                })
                .collect()
        };
        assert!(!actual.truncated);
        assert_eq!(actual.target_versions, expected_versions);
        assert_eq!(
            actual
                .options
                .into_iter()
                .map(|o| o.value)
                .collect::<BTreeSet<_>>(),
            expected,
            "{field:?} in {targets:?}"
        );
    }
    Ok(())
}

fn add_course_filters(input: &mut FilterValuesInputV1, spec: &CourseSpec) {
    input.subjects.push(spec.subject.try_into().unwrap());
    input.course_number_bands.push(band(spec));
    input.levels.push(spec.level.try_into().unwrap());
    input.core.codes.push(spec.core.try_into().unwrap());
    input.instructors.push(spec.instructor.try_into().unwrap());
    input
        .meeting_locations
        .locations
        .push(spec.location.try_into().unwrap());
    input.exam_codes.push(spec.exam.try_into().unwrap());
}

fn specialty_filters(term: &SeededTerm) -> FilterValuesInputV1 {
    let mut input = FilterValuesInputV1::for_term(term.term.clone());
    input.text = Some(term.keyword.try_into().unwrap());
    add_course_filters(&mut input, term.targets[0].specialty.spec);
    input
}

async fn check_validation(
    http: &PublicSession,
    cold: &ColdReference,
    term: &SeededTerm,
    other: &SeededTerm,
) -> WindowResult<()> {
    let targets = term.targets.each_ref().map(|t| t.key.clone());
    let expected_versions = cold.target_versions(&targets);
    let valid = specialty_filters(term);
    let mut mixed = valid.clone();
    let foreign = other.targets[0].specialty.spec;
    add_course_filters(&mut mixed, foreign);
    mixed.text =
        Some(FilterSearchTextV1::try_from_keywords([term.keyword, other.keyword]).unwrap());
    let invalid = BTreeSet::from([
        (FilterFieldId::CourseText, other.keyword.to_owned()),
        (FilterFieldId::CourseSubject, foreign.subject.into()),
        (FilterFieldId::CourseLevel, foreign.level.into()),
        (FilterFieldId::CourseNumberBand, band(foreign).to_string()),
        (FilterFieldId::CourseCoreCode, foreign.core.into()),
        (FilterFieldId::SectionInstructor, foreign.instructor.into()),
        (
            FilterFieldId::SectionMeetingLocation,
            foreign.location.into(),
        ),
        (FilterFieldId::SectionExam, foreign.exam.into()),
    ]);
    for (input, expected_invalid) in [
        (
            FilterValuesInputV1::for_term(term.term.clone()),
            BTreeSet::new(),
        ),
        (valid, BTreeSet::new()),
        (mixed, invalid),
    ] {
        let request = DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
            NormalizedFilterValuesV1::try_new(input).unwrap(),
        ));
        let reference = PreparedQueryService::new(&cold.snapshot)
            .dynamic_filter_validation(&targets, request.filters.values())
            .unwrap();
        let actual = http
            .compared(PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH, &request, reference)
            .await?;
        assert_eq!(actual.target_versions, expected_versions);
        assert_eq!(
            actual
                .invalid_values
                .into_iter()
                .map(|v| (v.field, v.value))
                .collect::<BTreeSet<_>>(),
            expected_invalid
        );
    }
    Ok(())
}

async fn searches(
    http: &PublicSession,
    cold: &ColdReference,
    targets: &[TermCampusKey],
    input: FilterValuesInputV1,
) -> WindowResult<(CourseQueryResponseV1, SectionQueryResponseV1)> {
    let service = PreparedQueryService::new(&cold.snapshot);
    let filters = FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap());
    let courses = CourseQueryRequestV1 {
        filters: filters.clone(),
        page: Default::default(),
        sort: Default::default(),
    };
    let sections = SectionQueryRequestV1 {
        filters,
        page: Default::default(),
        sort: Default::default(),
    };
    let courses = http
        .compared_at_request_time(PRODUCT_COURSE_SEARCH_PATH, &courses, |at| {
            service.course_search(targets, &courses, at).unwrap()
        })
        .await?;
    let sections = http
        .compared_at_request_time(PRODUCT_SECTION_SEARCH_PATH, &sections, |at| {
            service.section_search(targets, &sections, at).unwrap()
        })
        .await?;
    Ok((courses, sections))
}

fn assert_search_keys<'a>(
    (courses, sections): &(CourseQueryResponseV1, SectionQueryResponseV1),
    expected: impl IntoIterator<Item = &'a support::SeededCourse>,
) {
    let (groups, keys): (BTreeSet<_>, BTreeSet<_>) =
        expected.into_iter().map(|c| (&c.group, &c.section)).unzip();
    assert_eq!(courses.page.total, groups.len() as u64);
    assert_eq!(
        courses
            .items
            .iter()
            .map(|i| &i.group.key)
            .collect::<BTreeSet<_>>(),
        groups
    );
    assert_eq!(sections.page.total, keys.len() as u64);
    assert_eq!(
        sections
            .items
            .iter()
            .map(|i| &i.section.section.key)
            .collect::<BTreeSet<_>>(),
        keys
    );
}

async fn check_term_searches(
    http: &PublicSession,
    cold: &ColdReference,
    term: &SeededTerm,
    fresh_until: OffsetDateTime,
) -> WindowResult<()> {
    let targets = term.targets.each_ref().map(|t| t.key.clone());
    let neutral = FilterValuesInputV1::for_term(term.term.clone());
    let all = searches(http, cold, &targets, neutral.clone()).await?;
    assert_search_keys(&all, term.targets.iter().flat_map(SeededTarget::courses));

    let mut keyword = neutral.clone();
    keyword.text = Some(term.keyword.try_into().unwrap());
    let matches = searches(http, cold, &targets, keyword).await?;
    assert_search_keys(&matches, term.targets.iter().map(|t| &t.specialty));
    for target in &term.targets {
        let mut keyword = neutral.clone();
        keyword.text = Some(target.keyword.try_into().unwrap());
        let matches = searches(http, cold, &targets, keyword).await?;
        assert_search_keys(&matches, [&target.specialty]);
    }

    let matches = searches(http, cold, &targets, specialty_filters(term)).await?;
    assert_search_keys(&matches, [&term.targets[0].specialty]);
    for state in [LiveOpenStateV1::Open, LiveOpenStateV1::Closed] {
        let mut input = neutral.clone();
        input.open_statuses.push(state);
        let before_open_filter = OffsetDateTime::now_utc();
        let matches = searches(http, cold, &targets, input).await?;
        let after_open_filter = OffsetDateTime::now_utc();
        if after_open_filter <= fresh_until {
            assert_search_keys(
                &matches,
                term.targets.iter().map(|t| {
                    t.courses()
                        .into_iter()
                        .find(|c| (c.section == t.open) == (state == LiveOpenStateV1::Open))
                        .unwrap()
                }),
            );
        } else if before_open_filter > fresh_until {
            // Expired evidence admits every section as an uncertain match.
            assert_search_keys(
                &matches,
                term.targets.iter().flat_map(SeededTarget::courses),
            );
        }
    }
    Ok(())
}

async fn check_target_queries(
    http: &PublicSession,
    cold: &mut ColdReference,
    target: &SeededTarget,
) -> WindowResult<()> {
    let scope = std::slice::from_ref(&target.key);
    let mut input = FilterValuesInputV1::for_term(target.key.term().clone());
    input.campuses.push(target.key.campus().clone());
    input.text = Some("atlas".try_into().unwrap());
    let ranked = searches(http, cold, scope, input).await?;
    assert_search_keys(&ranked, target.courses());
    let catalog = cold
        .db
        .published_catalog_snapshot(&target.key)
        .unwrap()
        .unwrap();
    let hits = cold
        .db
        .search_course_variants(
            &target.key,
            catalog.content_version,
            &CourseTextSearchTokens::try_new(["atlas"]).unwrap(),
        )
        .unwrap()
        .hits;
    // The repeated token places the specialty ahead of the lexically earlier common course.
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].key.group(), &target.specialty.group);
    assert_eq!(
        ranked
            .0
            .items
            .iter()
            .map(|i| &i.variants[0].variant.key)
            .collect::<Vec<_>>(),
        hits.iter().map(|h| &h.key).collect::<Vec<_>>()
    );

    let service = PreparedQueryService::new(&cold.snapshot);
    for c in target.courses() {
        let course = CourseDetailRequestV1::new(c.group.clone());
        let section = SectionDetailRequestV1::new(c.section.clone());
        let course = http
            .compared_at_request_time(PRODUCT_COURSE_DETAIL_PATH, &course, |at| {
                service.course_detail(scope, &course, at).unwrap()
            })
            .await?;
        let section = http
            .compared_at_request_time(PRODUCT_SECTION_DETAIL_PATH, &section, |at| {
                service.section_detail(scope, &section, at).unwrap()
            })
            .await?;
        let expected = if c.section == target.open {
            LiveOpenStateV1::Open
        } else {
            LiveOpenStateV1::Closed
        };
        assert_eq!(course.course.group.key, c.group);
        assert_eq!(section.section.section.key, c.section);
        let [course_section] = course.course.variants[0].sections.as_slice() else {
            panic!("expected one section for {:?}", c.group);
        };
        assert_eq!(course_section.section, section.section.section);
        assert_eq!(course_section.open.state, expected);
        assert_eq!(section.section.open.state, expected);
    }
    Ok(())
}

// Seeded completions and Rutgers midnight fall on whole seconds. LKG age
// changes at the tick and freshness expires one nanosecond after its deadline.
fn open_probe_times(
    before: OffsetDateTime,
    after: OffsetDateTime,
) -> impl Iterator<Item = OffsetDateTime> {
    let ticks = (before.unix_timestamp()..=after.unix_timestamp()).flat_map(|second| {
        let tick = OffsetDateTime::from_unix_timestamp(second).unwrap();
        [tick, tick + Duration::NANOSECOND]
    });
    std::iter::once(before)
        .chain(ticks.filter(move |&at| before < at && at < after))
        .chain((after > before).then_some(after))
}

#[test]
fn open_status_probes_cover_expiry_within_the_same_age_second() {
    let deadline = OffsetDateTime::from_unix_timestamp(75).unwrap();
    let before = deadline - Duration::milliseconds(100);
    let after = deadline + Duration::milliseconds(1100);
    let next = deadline + Duration::SECOND;
    assert_eq!(
        open_probe_times(before, after).collect::<Vec<_>>(),
        [
            before,
            deadline,
            deadline + Duration::NANOSECOND,
            next,
            next + Duration::NANOSECOND,
            after,
        ]
    );
}

async fn compare_open<T: DeserializeOwned + Debug + PartialEq>(
    http: &PublicSession,
    db: &mut OperationalStorage,
    key: &TermCampusKey,
    path: &str,
    payload: &impl Serialize,
    select: impl Fn(ProjectedOpenStatusV1) -> T,
) -> WindowResult<T> {
    let before = OffsetDateTime::now_utc();
    let actual = http.post(path, payload).await?;
    let after = OffsetDateTime::now_utc();
    let mut runtime = public_context(|| before)
        .projection_runtime(&Default::default())
        .unwrap();
    let mut reference_at = |at| {
        runtime.now = at;
        select(project_open_status(db, key, &runtime).unwrap())
    };
    if !open_probe_times(before, after).any(|at| actual == reference_at(at)) {
        assert_eq!(
            actual,
            reference_at(after),
            "{path} {key:?} between {before} and {after}"
        );
    }
    Ok(actual)
}

async fn check_open(
    http: &PublicSession,
    cold: &mut ColdReference,
    target: &SeededTarget,
) -> WindowResult<()> {
    let key = &target.key;
    let request = OpenStatusRequestV1::new(key.clone().into());
    let refresh: OpenRefreshStatusV1 = compare_open(
        http,
        &mut cold.db,
        key,
        PRODUCT_OPEN_STATUS_PATH,
        &request,
        |p| p.refresh,
    )
    .await?;
    for keys in [
        target.courses().iter().map(|c| c.section.clone()).collect(),
        vec![target.open.clone()],
    ] {
        let request = OpenBatchStatusRequestV1::new(key.clone().into(), keys);
        let batch = compare_open(
            http,
            &mut cold.db,
            key,
            PRODUCT_OPEN_BATCH_STATUS_PATH,
            &request,
            |p| {
                let sections = p
                    .sections
                    .into_iter()
                    .filter(|s| request.section_keys.contains(&s.section_key))
                    .collect();
                OpenBatchStatusV1::new(p.refresh, sections)
            },
        )
        .await?;
        assert_eq!(
            batch.refresh.last_valid_observation,
            refresh.last_valid_observation
        );
        assert_eq!(
            batch
                .sections
                .into_iter()
                .map(|s| s.section_key)
                .collect::<Vec<_>>(),
            request.section_keys
        );
    }
    for course in target.courses() {
        let section = &course.section;
        let request = OpenSectionStatusRequestV1::new(section.clone());
        let single: OpenSectionStatusV1 = compare_open(
            http,
            &mut cold.db,
            key,
            PRODUCT_OPEN_SECTION_STATUS_PATH,
            &request,
            |p| {
                p.sections
                    .into_iter()
                    .find(|s| &s.section_key == section)
                    .unwrap()
            },
        )
        .await?;
        assert_eq!(
            single.state,
            if *section == target.open {
                OpenState::Open
            } else {
                OpenState::Closed
            }
        );
    }
    Ok(())
}

async fn check_public_window(
    http: &PublicSession,
    path: &Path,
    terms: &[SeededTerm; 3],
    keys: &[TermCampusKey],
) -> WindowResult<()> {
    let build_at = OffsetDateTime::now_utc();
    check_calendar(&http.calendar, build_at)?;
    let mut cold = ColdReference::open(path, build_at);
    let observed_at = OffsetDateTime::now_utc();
    let evidence = cold.snapshot.open_evidence(keys, observed_at).unwrap();
    let fresh_until = evidence
        .first()
        .expect("seeded Open sections")
        .evidence
        .fresh_until
        .expect("seeded Open LKG deadline");
    for row in evidence {
        assert_eq!(
            row.evidence.fresh_until,
            Some(fresh_until),
            "shared expiry for {:?}",
            row.section_key
        );
        assert_eq!(
            row.evidence.uncertainty.is_some(),
            observed_at > fresh_until,
            "Open evidence for {:?} at {observed_at}",
            row.section_key
        );
    }
    check_discovery(http, &mut cold, terms).await?;
    check_service_status(http, &cold, terms, None).await?;
    for (term, other) in [
        (&terms[0], &terms[1]),
        (&terms[1], &terms[0]),
        (&terms[2], &terms[1]),
    ] {
        check_service_status(http, &cold, terms, Some(&term.targets[0])).await?;
        check_options(http, &mut cold, &term.targets).await?;
        check_validation(http, &cold, term, other).await?;
        check_term_searches(http, &cold, term, fresh_until).await?;
        for target in &term.targets {
            check_options(http, &mut cold, std::slice::from_ref(target)).await?;
            check_target_queries(http, &mut cold, target).await?;
            check_open(http, &mut cold, target).await?;
        }
    }
    // Revisit current after querying both later terms.
    check_term_searches(http, &cold, &terms[0], fresh_until).await
}

fn public_calendar(at: OffsetDateTime) -> PublicCalendar {
    (
        RutgersTermWindow::at(at, RutgersTermWindowScope::Public).unwrap(),
        bcsp_open::rutgers_day_at(at).unwrap(),
    )
}

const WINDOW_WORKER_ROOT: &str = "BCSP_TEST_PUBLIC_WINDOW_WORKER_ROOT";
const WINDOW_WORKER_TIMEOUT: StdDuration = StdDuration::from_secs(90);
const STORAGE_WAIT: StdDuration = StdDuration::from_secs(5);
const STORAGE_POLL: StdDuration = StdDuration::from_millis(5);
const LOCKED_STORAGE_EXIT: i32 = 79;
const STORAGE_DRAIN_FAILURE: &str =
    "SharedProductStorage strong reference leaked past 5s shutdown drain";

fn spawn_pipe_reader(
    mut pipe: impl Read + Send + 'static,
) -> io::Result<thread::JoinHandle<io::Result<Vec<u8>>>> {
    thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn supervise_window_worker(mut child: Child) -> io::Result<(bool, Output)> {
    let deadline = Instant::now() + WINDOW_WORKER_TIMEOUT;
    let stdout = spawn_pipe_reader(child.stdout.take().expect("piped worker stdout"));
    let stderr = spawn_pipe_reader(child.stderr.take().expect("piped worker stderr"));
    let poll = loop {
        match child.try_wait() {
            Ok(None) if stdout.is_ok() && stderr.is_ok() && Instant::now() < deadline => {
                thread::sleep(StdDuration::from_millis(10));
            }
            state => break state,
        }
    };
    // Reap the child on timeout and on supervision errors before joining either reader.
    if !matches!(poll, Ok(Some(_))) {
        let _ = child.kill();
    }
    let status = child.wait();
    let join = |reader: thread::JoinHandle<io::Result<Vec<u8>>>| {
        reader
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("Public worker pipe reader panicked")))
    };
    let stdout = stdout.and_then(join);
    let stderr = stderr.and_then(join);
    Ok((
        poll?.is_none(),
        Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        },
    ))
}

fn close_worker_root(root: tempfile::TempDir) -> io::Result<()> {
    let path = root.path().to_owned();
    let mut removal = root.close();
    // Windows may briefly deny deletion just after the worker has been reaped.
    let deadline = Instant::now() + StdDuration::from_secs(1);
    while let Err(error) = removal {
        if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(error);
        }
        thread::sleep(StdDuration::from_millis(10));
        removal = std::fs::remove_dir_all(&path);
    }
    Ok(())
}

// The parent owns the fixture directory. Even a worker that keeps a Rust mutex
// guard forever releases its Windows file handles when its process exits.
fn isolated_window_test(name: &str, run: impl AsyncFnOnce(&Path)) {
    if let Some(root) = std::env::var_os(WINDOW_WORKER_ROOT)
        && std::env::args_os()
            .skip(1)
            .eq(["--exact", name].map(std::ffi::OsString::from))
    {
        let root = PathBuf::from(root);
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            executor.block_on(run(&root))
        }));
        // Let the worker exit even if a detached blocking task is still parked.
        executor.shutdown_background();
        result.unwrap_or_else(|failure| std::panic::resume_unwind(failure));
        std::fs::write(root.join("completed-test"), name).unwrap();
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let worker = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env(WINDOW_WORKER_ROOT, root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(supervise_window_worker);
    let completed = std::fs::read_to_string(root.path().join("completed-test"));
    close_worker_root(root).expect("remove fixtures after the Public test worker exits");
    let (timed_out, output) = worker.expect("run isolated Public window test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !timed_out,
        "{name} worker exceeded {WINDOW_WORKER_TIMEOUT:?}\nstdout\n{stdout}\nstderr\n{stderr}"
    );
    assert_ne!(
        output.status.code(),
        Some(LOCKED_STORAGE_EXIT),
        "{name} storage mutex still held after interrupt\nstdout\n{stdout}\nstderr\n{stderr}"
    );
    assert!(
        output.status.success(),
        "{name} worker exited with {}\nstdout\n{stdout}\nstderr\n{stderr}",
        output.status
    );
    assert_eq!(
        completed.expect("the selected test ran in the worker"),
        name
    );
}

fn exit_locked_storage(message: &str) -> ! {
    let _ = writeln!(io::stderr().lock(), "{message}");
    std::process::exit(LOCKED_STORAGE_EXIT)
}

// The explicit Open write and its rebuild both acquire the same storage mutex.
struct WindowUpdateStorage {
    storage: Arc<Mutex<OperationalStorage>>,
    interrupt: Arc<OperationalStorageInterruptHandle>,
}

impl ProductStorageAccess for WindowUpdateStorage {
    type Guard<'a> = MutexGuard<'a, OperationalStorage>;

    fn lock_operational(&self) -> Result<Self::Guard<'_>, ProductStorageLockError> {
        let deadline = Instant::now() + STORAGE_WAIT;
        loop {
            match self.storage.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => return Err(ProductStorageLockError),
                Err(TryLockError::WouldBlock) => {}
            }
            if Instant::now() >= deadline {
                self.interrupt.interrupt();
                exit_locked_storage("Open update storage mutex remained locked for 5s");
            }
            thread::sleep(STORAGE_POLL);
        }
    }
}

async fn run_public_window_attempt(root: &Path, start: OffsetDateTime) -> WindowResult<()> {
    let directory = tempfile::tempdir_in(root).unwrap();
    let path = directory.path().join("public-window.sqlite");
    let mut db = OperationalStorage::open(&path).unwrap();
    let mut terms = support::seed_public_window(&mut db, start);
    let interrupt = Arc::new(db.interrupt_handle());
    let storage = Arc::new(Mutex::new(db));
    let open = Arc::new(OpenRuntimeSnapshotRegistry::default());
    let count = Arc::new(AtomicUsize::new(0));
    let expected_publishes = Arc::new(AtomicUsize::new(1));
    let dispatch =
        tracing::Dispatch::new(tracing_subscriber::registry().with(PublishCount(count.clone())));
    let routes = tracing::dispatcher::with_default(&dispatch, || {
        create_public_product_routes(storage.clone(), open.clone()).unwrap()
    });
    let startup_publishes = count.load(Ordering::Relaxed);
    let service_runtime = routes.service_status_registry().runtime();
    let registry = routes.prepared_serving_registry();
    let initial = registry.snapshot();

    let config =
        PublicHostConfig::try_new("127.0.0.1:0".parse().unwrap(), ORIGIN, "three-terms").unwrap();
    let routes = Arc::new(TracedPublicRoutes {
        routes,
        dispatch: dispatch.clone(),
    });
    let runtime =
        PublicRuntime::spawn_with_open_runtime(config, storage.clone(), routes, open.clone())
            .await
            .unwrap();
    // Join the assertions separately so a failing comparison also drains the host
    // and closes the SQLite fixture before the test reports its panic.
    let address = runtime.address();
    let checks = tokio::task::LocalSet::new();
    let request_storage = WindowUpdateStorage {
        storage: Arc::clone(&storage),
        interrupt: Arc::clone(&interrupt),
    };
    let request_count = Arc::clone(&count);
    let expected_after_update = Arc::clone(&expected_publishes);
    let assertions = checks.spawn_local(async move {
        let http = PublicSession::connect(address, start).await?;
        let keys: Vec<_> = terms
            .iter()
            .flat_map(|term| term.targets.iter().map(|t| t.key.clone()))
            .collect();
        let initial = initial.expect("generation captured at startup");
        for key in &keys {
            assert!(
                initial.generation().is_ready(key),
                "missing startup target {key:?}"
            );
        }
        let previous_open = initial.open_vector(&keys).unwrap();
        let previous_catalog = initial.catalog_vector(&keys).unwrap();
        let startup = Arc::downgrade(initial.generation());
        drop(initial);
        check_public_window(&http, &path, &terms, &keys).await?;
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            1,
            "term switches published another generation"
        );
        assert!(startup.ptr_eq(&Arc::downgrade(registry.snapshot().unwrap().generation())));

        let update_at = OffsetDateTime::now_utc();
        check_calendar(&http.calendar, update_at)?;
        let (terms, updated) = tokio::task::spawn_blocking(move || {
            let changed = &mut terms[0].targets[0];
            changed.open = changed.common.section.clone();
            // Independent attempts can report in the same second. Keep the fixture's
            // four deadlines aligned so every multi-campus HTTP response has at most
            // one freshness transition between sending the request and receiving it.
            {
                let mut db = request_storage
                    .lock_operational()
                    .expect("lock storage for the Open update");
                support::publish_open_section(&mut db, &changed.common, start);
            }
            let updated = tracing::dispatcher::with_default(&dispatch, || {
                expected_after_update.store(2, Ordering::Relaxed);
                rebuild_prepared_open_from_access(
                    &request_storage,
                    &public_context(|| update_at),
                    &open,
                    std::slice::from_ref(&changed.key),
                    &registry,
                )
            })
            .unwrap();
            (terms, updated)
        })
        .await
        .unwrap_or_else(|failure| std::panic::resume_unwind(failure.into_panic()));
        assert_eq!(updated.catalog_vector(&keys).unwrap(), previous_catalog);
        for (old, new) in previous_open
            .iter()
            .zip(updated.open_vector(&keys).unwrap())
        {
            if new.target == terms[0].targets[0].key {
                assert_eq!(new.observation_sequence, old.observation_sequence + 1);
            } else {
                assert_eq!(old, &new);
            }
        }
        drop(updated);
        check_public_window(&http, &path, &terms, &keys).await?;
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            2,
            "only the Open update added a publication"
        );

        drop(http);
        Ok::<(), ReseedWindow>(())
    });
    let result = checks.run_until(assertions).await;
    let shutdown = runtime.shutdown().await;
    // A blocking watch tick already submitted at shutdown can still own the DB.
    let drained = tokio::time::timeout(STORAGE_WAIT, async {
        while Arc::strong_count(&storage) != 1 {
            tokio::time::sleep(STORAGE_POLL).await;
        }
    })
    .await
    .is_ok();
    if drained {
        drop(Arc::into_inner(storage).expect("sole owner of the serving database"));
    } else {
        interrupt.interrupt();
        let replacement =
            OperationalStorage::open_in_memory().expect("in-memory database for remaining holders");
        let mut guard = match storage.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            // SQLite interruption cannot release a permanently held Rust guard.
            // The parent reaps this worker before closing its fixture directory.
            Err(TryLockError::WouldBlock) => exit_locked_storage(STORAGE_DRAIN_FAILURE),
        };
        let file_backed = std::mem::replace(&mut *guard, replacement);
        drop(guard);
        drop(file_backed);
        drop(storage);
    }
    directory
        .close()
        .expect("release both serving and cold SQLite handles");
    shutdown.expect("drain the three-term Public host");
    assert!(drained, "{STORAGE_DRAIN_FAILURE}");
    assert_eq!(
        startup_publishes, 1,
        "all three terms in one startup publication"
    );
    assert_eq!(service_runtime, ServiceRuntimeV1::Public);
    let publishes = count.load(Ordering::Relaxed);
    assert_eq!(
        publishes,
        expected_publishes.load(Ordering::Relaxed),
        "unexpected prepared snapshot publication count"
    );
    let checked = result.unwrap_or_else(|failure| std::panic::resume_unwind(failure.into_panic()));
    check_calendar(&public_calendar(start), OffsetDateTime::now_utc())?;
    checked.expect("Rutgers calendar changed during the checks and reverted before teardown");
    Ok(())
}

#[test]
fn public_window_closes_the_attempt_when_the_rutgers_day_changes() {
    isolated_window_test(
        "public_window_closes_the_attempt_when_the_rutgers_day_changes",
        async |root| {
            let now = OffsetDateTime::now_utc();
            // A 26-hour separation crosses Rutgers midnight even over the fall DST change.
            let other_day = [now - Duration::hours(26), now + Duration::hours(26)]
                .into_iter()
                .find(|at| RutgersTermWindow::at(*at, RutgersTermWindowScope::Public).is_ok())
                .expect("an adjacent day covered by the bundled calendar");
            assert!(matches!(
                run_public_window_attempt(root, other_day).await,
                Err(ReseedWindow::CalendarRollover)
            ));
        },
    );
}

#[test]
fn public_three_term_publication_matches_reference() {
    isolated_window_test(
        "public_three_term_publication_matches_reference",
        async |root| {
            if let Err(ReseedWindow::CalendarRollover) =
                run_public_window_attempt(root, OffsetDateTime::now_utc()).await
            {
                run_public_window_attempt(root, OffsetDateTime::now_utc())
                    .await
                    .expect("Rutgers calendar changed again during the retry");
            }
        },
    );
}
