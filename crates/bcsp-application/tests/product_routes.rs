mod prepared_semantics;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use bcsp_application::{
    ApplicationClock, CoordinatorStatusSink, ExtensionRequest, ExtensionResponse,
    FixedRefreshPolicyProvider, OpenRuntimeSnapshot, OpenRuntimeSnapshotRegistry,
    PRODUCT_CATALOG_DISCOVERY_PATH, PRODUCT_COURSE_DETAIL_PATH, PRODUCT_COURSE_SEARCH_PATH,
    PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH, PRODUCT_FILTER_OPTIONS_PATH,
    PRODUCT_FILTER_SCHEMA_PATH, PRODUCT_OPEN_BATCH_STATUS_PATH, PRODUCT_OPEN_SECTION_STATUS_PATH,
    PRODUCT_OPEN_STATUS_PATH, PRODUCT_SECTION_DETAIL_PATH, PRODUCT_SECTION_SEARCH_PATH,
    PRODUCT_SERVICE_STATUS_PATH, PreparedServingError, PreparedServingRebuildRuntime,
    ProductStorageAccess, ProductStorageLockError, REFRESH_MAX_CONCURRENCY, RefreshPolicy,
    RefreshPolicyProvider, RefreshPolicyReadError, RequestMethod, RouteExtension,
    SHARED_PRODUCT_ROUTE_INVENTORY, ServiceStatusRegistry, SharedProductRoutes,
    SharedRuntimeContext, TargetRefreshDemand, TargetWorkActivity, TargetWorkflowKind,
    WorkflowOperationActivity, WorkflowOperationId,
};
use bcsp_catalog::{normalize_target, to_catalog_refresh_command, to_discovery_refresh_command};
use bcsp_contracts::{
    ApiErrorCode, ApiErrorDetail, ApiErrorEnvelope, CampusCode, CatalogDiscoveryRequestV1,
    CatalogDiscoveryResponseV1, CatalogFieldKnowledge, CatalogSubjectProvenanceV1,
    CourseDetailRequestV1, CourseDetailResponseV1, CourseQueryRequestV1, CourseQueryResponseV1,
    CourseSortV1, DynamicFilterValidationRequestV3, DynamicFilterValidationResponseV3,
    FilterFieldId, FilterOptionsFieldV2, FilterOptionsRequestV2, FilterOptionsResponseV2,
    FilterRequestV1, FilterSchemaV1, FilterSearchTextV1, FilterTokenV1, FilterValuesInputV1,
    HttpRequestEnvelope, HttpSuccessEnvelope, LiveOpenStateV1, MAX_OPEN_BATCH_STATUS_SECTIONS,
    OpenBatchKey, OpenBatchStatusRequestV1, OpenBatchStatusV1, OpenRefreshStatusV1,
    OpenSchedulerLane, OpenSectionStatusRequestV1, OpenSectionStatusV1, OpenState,
    OpenStatusRequestV1, PageRequestV1, QUERY_CONTRACT_VERSION, SectionDetailRequestV1,
    SectionDetailResponseV1, SectionKey, SectionQueryRequestV1, SectionQueryResponseV1,
    SectionSortV1, ServiceIssueComponentV1, ServiceLevelV1, ServiceOperationStageV2,
    ServiceRuntimeV1, ServiceSnapshotAvailabilityV2, ServiceStatusV1, ServiceStatusV2,
    ServiceTargetErrorV2, ServiceTermPublicationV2, ServiceWorkStateV2, TermCampusKey, TermId,
    TraceId,
};
use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
use bcsp_operational_storage::{
    BeginOpenPullAttemptCommand, EmptySnapshotDecision, FinishOpenPullFailureCommand,
    FinishOpenPullSuccessCommand, OpenCacheStatus, OpenHttpAuditMetadata, OpenRequestLane,
    OperationalStorage, PublishOutcome, StorageError,
};
use bcsp_rutgers_client::{
    DiscoverySnapshot, DiscoverySourceInput, SourceProvenance, decode_catalog_payload,
    decode_discovery_payload,
};
use rusqlite::Connection;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use time::OffsetDateTime;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

const STARTED: &str = "2026-07-17T12:00:00Z";
const COMPLETED: &str = "2026-07-17T12:00:01Z";
const BODY_SHA256: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WINDOW_NOW_UNIX: i64 = 1_784_289_602;

#[derive(Clone, Copy)]
struct FixedClock(OffsetDateTime);

impl ApplicationClock for FixedClock {
    fn now(&self) -> OffsetDateTime {
        self.0
    }
}

type Routes = SharedProductRoutes<FixedClock, FixedRefreshPolicyProvider>;

struct Fixture {
    routes: Routes,
    storage: Arc<Mutex<OperationalStorage>>,
    status: Arc<ServiceStatusRegistry>,
    target: TermCampusKey,
    section: SectionKey,
    content_version: u64,
    _directory: TempDir,
}

fn trace(suffix: u8) -> TraceId {
    format!("00000000-0000-4000-8000-{suffix:012x}")
        .parse()
        .expect("synthetic trace ID")
}

fn publish_discovery(storage: &mut OperationalStorage) {
    publish_discovery_campuses(storage, &[("NB", "New Brunswick")]);
}

fn publish_discovery_campuses(storage: &mut OperationalStorage, campuses: &[(&str, &str)]) {
    publish_discovery_campuses_with_suffix(storage, campuses, 1);
}

fn publish_discovery_campuses_with_suffix(
    storage: &mut OperationalStorage,
    campuses: &[(&str, &str)],
    suffix: u8,
) {
    let body = serde_json::to_vec(&serde_json::json!({
      "sourceVersion": "synthetic-v1",
      "terms": [
        {
          "termId": "72026",
          "year": 2026,
          "termCode": "7",
          "display": "Summer 2026",
          "published": true
        },
        {
          "termId": "92026",
          "year": 2026,
          "termCode": "9",
          "display": "Fall 2026",
          "published": true
        }
      ],
      "campuses": campuses.iter().map(|(code, display)| serde_json::json!({
        "campusCode": code,
        "display": display,
        "enabled": true
      })).collect::<Vec<_>>(),
      "targets": campuses.iter().map(|(code, _)| serde_json::json!({
        "termId": "72026",
        "campusCode": code,
        "enabled": true
      })).collect::<Vec<_>>(),
      "subjects": []
    }))
    .expect("synthetic discovery JSON");
    let snapshot = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::selector(
        decode_discovery_payload(&body).expect("synthetic discovery JSON"),
        SourceProvenance::from_body("SYNTHETIC_DISCOVERY", STARTED, &body),
    )])
    .expect("synthetic discovery");
    storage
        .apply_discovery_refresh(
            to_discovery_refresh_command(&snapshot, trace(suffix), STARTED, COMPLETED)
                .expect("discovery command"),
        )
        .expect("publish discovery");
}

fn publish_catalog(storage: &mut OperationalStorage, target: &TermCampusKey) -> u64 {
    publish_catalog_subject(
        storage,
        target,
        "198",
        "Computer Science",
        2,
        STARTED,
        COMPLETED,
    )
}

fn publish_catalog_subject(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    subject: &str,
    subject_description: &str,
    observation_suffix: u8,
    started_at: &str,
    completed_at: &str,
) -> u64 {
    publish_catalog_subject_with_core(
        storage,
        target,
        (subject, subject_description),
        observation_suffix,
        started_at,
        completed_at,
        ("CCO", "Communication"),
    )
}

fn publish_catalog_subject_with_core(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    (subject, subject_description): (&str, &str),
    observation_suffix: u8,
    started_at: &str,
    completed_at: &str,
    (core_code, core_description): (&str, &str),
) -> u64 {
    let body = serde_json::to_vec(&serde_json::json!([{
        "campusCode": target.campus().as_str(),
        "courseString": format!("01:{subject}:111"),
        "subject": subject,
        "subjectDescription": subject_description,
        "courseNumber": "111",
        "title": "Introduction to a Synthetic Subject",
        "coreCodes": [{
            "coreCode": core_code,
            "coreCodeDescription": core_description
        }],
        "sections": [{
            "campusCode": target.campus().as_str(),
            "index": "10001",
            "number": "01",
            "sectionCourseType": "LECTURE",
            "openStatus": false,
            "meetingTimes": [],
            "instructors": [{"name": "Pat Smith"}]
        }]
    }]))
    .expect("synthetic Catalog JSON");
    let request_id = format!("SYNTHETIC_CATALOG_{observation_suffix}");
    let normalized = normalize_target(
        target.clone(),
        decode_catalog_payload(&body).expect("synthetic Catalog JSON"),
        SourceProvenance::from_body(&request_id, started_at, &body),
    )
    .expect("normalize synthetic Catalog");
    match storage
        .apply_catalog_refresh(
            to_catalog_refresh_command(
                &normalized,
                trace(observation_suffix),
                started_at,
                completed_at,
            )
            .expect("Catalog command"),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .expect("publish Catalog")
    {
        PublishOutcome::AppliedChanged {
            content_version, ..
        }
        | PublishOutcome::AppliedUnchanged {
            content_version, ..
        } => content_version,
        outcome => panic!("unexpected Catalog outcome: {outcome:?}"),
    }
}

fn publish_open(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    section: &SectionKey,
    catalog_content_version: u64,
) {
    publish_open_with_suffix(storage, target, section, catalog_content_version, 3, 4);
}

fn publish_open_with_suffix(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    section: &SectionKey,
    catalog_content_version: u64,
    attempt_suffix: u8,
    run_suffix: u8,
) {
    publish_open_state_with_suffix(
        storage,
        target,
        section,
        catalog_content_version,
        attempt_suffix,
        run_suffix,
        true,
    );
}

fn publish_open_state_with_suffix(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    section: &SectionKey,
    catalog_content_version: u64,
    attempt_suffix: u8,
    run_suffix: u8,
    open: bool,
) {
    storage
        .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            attempt_id: trace(attempt_suffix),
            run_id: trace(run_suffix),
            target: target.clone(),
            captured_catalog_content_version: catalog_content_version,
            rutgers_day: "2026-07-17".to_owned(),
            started_at: STARTED.to_owned(),
            lane: OpenRequestLane::ActiveWatch,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(10),
            schedule_lag_ms: Some(25),
        })
        .expect("begin synthetic Open pull");
    storage
        .finish_open_pull_success(FinishOpenPullSuccessCommand {
            gate_hold: false,
            gate_catalog_set_identity: None,
            attempt_id: trace(attempt_suffix),
            completed_at: COMPLETED.to_owned(),
            open_sections: open.then(|| section.clone()).into_iter().collect(),
            source_value_count: u64::from(open),
            watched_sections: vec![section.clone()],
            http: OpenHttpAuditMetadata {
                http_status: Some(200),
                cache_status: Some(OpenCacheStatus::Miss),
                decoded_bytes: Some(9),
                decoded_body_sha256: Some(BODY_SHA256.to_owned()),
                content_type: Some("application/json".to_owned()),
                etag: None,
                cache_control: Some("no-store".to_owned()),
                date: None,
                age_seconds: None,
                last_modified: None,
                retry_after: None,
                retry_after_seconds: None,
            },
        })
        .expect("publish synthetic Open set");
}

fn fixture() -> Fixture {
    let directory = TempDir::new().expect("temporary directory");
    let database = directory.path().join("product-routes.sqlite");
    let mut storage = OperationalStorage::open(database).expect("file-backed operational SQLite");
    let target = TermCampusKey::try_new("72026", "NB").expect("synthetic target");
    let section = SectionKey::try_new("72026", "NB", "10001").expect("synthetic section");
    publish_discovery(&mut storage);
    let content_version = publish_catalog(&mut storage, &target);
    publish_open(&mut storage, &target, &section, content_version);

    let now = OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("2026-07-17 timestamp");
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(now),
        FixedRefreshPolicyProvider::new(policy),
    );
    let open_runtime = Arc::new(OpenRuntimeSnapshotRegistry::default());
    open_runtime
        .replace(
            target.clone(),
            OpenRuntimeSnapshot {
                lane: OpenSchedulerLane::ActiveWatch,
                active_watch_count: 2,
                scheduler_lag_milliseconds: 25,
                ..OpenRuntimeSnapshot::default()
            },
        )
        .expect("register target runtime");
    let storage = Arc::new(Mutex::new(storage));
    let status = Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Public));
    let routes = SharedProductRoutes::new(storage.clone(), runtime, open_runtime)
        .with_service_status(Arc::clone(&status));
    Fixture {
        routes,
        storage,
        status,
        target,
        section,
        content_version,
        _directory: directory,
    }
}

/// Holds a mutex on a helper thread until released, so a test can keep the
/// rebuild worker parked on its storage lock without holding a std guard
/// across an await.
struct HeldMutex {
    release: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HeldMutex {
    fn hold<T: Send + 'static>(mutex: Arc<Mutex<T>>) -> Self {
        let (held, held_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let guard = mutex.lock().expect("hold the mutex");
            held.send(()).expect("announce the hold");
            let _ = release_rx.recv();
            drop(guard);
        });
        held_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the holder thread acquires the mutex");
        Self {
            release: Some(release),
            thread: Some(thread),
        }
    }

    fn release(mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("holder thread");
        }
    }
}

fn spawn_prepared_worker(
    storage: &Arc<Mutex<OperationalStorage>>,
    routes: &Routes,
) -> PreparedServingRebuildRuntime {
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    PreparedServingRebuildRuntime::spawn(
        storage.clone(),
        FixedRefreshPolicyProvider::new(policy),
        OpenCounterAudience::Public,
        routes.open_runtime(),
        routes.prepared_serving_registry(),
    )
}

async fn course_search_response(
    routes: Arc<Routes>,
) -> (bcsp_application::ExtensionResponse, Duration) {
    tokio::task::spawn_blocking(move || {
        let body = serde_json::to_vec(&HttpRequestEnvelope::new(CourseQueryRequestV1 {
            filters: search_filters(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        }))
        .expect("request envelope");
        let started = Instant::now();
        let response = routes.handle(ExtensionRequest::new(
            RequestMethod::Post,
            PRODUCT_COURSE_SEARCH_PATH,
            None,
            body,
        ));
        (response, started.elapsed())
    })
    .await
    .expect("request task")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn course_search_issued_during_committed_open_rebuild_succeeds_once_the_worker_clears() {
    let fixture = fixture();
    let routes = Arc::new(
        fixture
            .routes
            .with_prepared_admission_wait(Duration::from_secs(5)),
    );
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let demand = worker.demand();
    let old = Arc::clone(
        registry
            .snapshot()
            .expect("initial generation")
            .generation(),
    );

    // The authoritative Open attempt commits behind a publication barrier
    // exactly as the refresh coordinator does it: begin, write, commit.
    let barrier = demand
        .begin_open_publication(fixture.target.clone())
        .expect("Open publication barrier");
    {
        let mut storage = fixture.storage.lock().expect("authoritative writer lock");
        publish_open_state_with_suffix(
            &mut storage,
            &fixture.target,
            &fixture.section,
            fixture.content_version,
            5,
            6,
            false,
        );
    }
    // Keep the worker from clearing the ticket until the request is parked.
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit();
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotRebuilding)
    ));

    let request = tokio::spawn(course_search_response(routes.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !request.is_finished(),
        "the request must wait for the committed ticket instead of failing"
    );
    held.release();

    let (response, elapsed) = request.await.expect("request task");
    assert_eq!(
        response.status(),
        200,
        "{}",
        String::from_utf8_lossy(response.body())
    );
    assert!(elapsed >= Duration::from_millis(100), "elapsed {elapsed:?}");
    let courses =
        serde_json::from_slice::<HttpSuccessEnvelope<CourseQueryResponseV1>>(response.body())
            .expect("success envelope")
            .into_data();
    assert_eq!(
        courses.items[0].variants[0].sections[0].open.state,
        LiveOpenStateV1::Closed,
        "the response reflects the attempt that committed behind the barrier"
    );
    let admitted = registry.snapshot().expect("cleared ticket");
    assert!(!Arc::ptr_eq(admitted.generation(), &old));
    let vector = admitted
        .open_vector(std::slice::from_ref(&fixture.target))
        .expect("open vector");
    let old_vector = old
        .open_vector(std::slice::from_ref(&fixture.target))
        .expect("old vector");
    assert!(vector[0].attempt_sequence > old_vector[0].attempt_sequence);
    assert_eq!(registry.snapshot_wait_timeouts(), 0);

    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn course_search_returns_503_after_admission_wait_timeout() {
    let fixture = fixture();
    let routes = Arc::new(
        fixture
            .routes
            .with_prepared_admission_wait(Duration::from_millis(50)),
    );
    assert_eq!(routes.prepared_admission_wait(), Duration::from_millis(50));
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&fixture.storage, &routes);
    let demand = worker.demand();

    let barrier = demand
        .begin_open_publication(fixture.target.clone())
        .expect("Open publication barrier");
    // The worker never gets its storage lock, so the ticket is never cleared.
    let held = HeldMutex::hold(fixture.storage.clone());
    barrier.commit();

    let (response, elapsed) = course_search_response(routes.clone()).await;
    assert_eq!(response.status(), 503);
    let error: ApiErrorEnvelope = serde_json::from_slice(response.body()).expect("error envelope");
    assert_eq!(error.error().code(), ApiErrorCode::UpstreamUnavailable);
    assert!(
        elapsed >= Duration::from_millis(50) && elapsed < Duration::from_secs(2),
        "elapsed {elapsed:?}"
    );
    assert_eq!(registry.snapshot_wait_timeouts(), 1);

    // Once the worker can run it clears the ticket and the same request succeeds.
    held.release();
    let waiting_registry = registry.clone();
    tokio::task::spawn_blocking(move || waiting_registry.snapshot_within(Duration::from_secs(5)))
        .await
        .expect("waiting task")
        .expect("the worker clears the ticket once it can rebuild");
    let (response, _) = course_search_response(routes.clone()).await;
    assert_eq!(response.status(), 200);

    worker.shutdown().await;
}

fn post<Request, Response>(
    routes: &impl RouteExtension,
    path: &'static str,
    request: Request,
) -> Response
where
    Request: Serialize,
    Response: DeserializeOwned,
{
    let body = serde_json::to_vec(&HttpRequestEnvelope::new(request)).expect("request envelope");
    let response = routes.handle(ExtensionRequest::new(RequestMethod::Post, path, None, body));
    assert_eq!(
        response.status(),
        200,
        "{}",
        String::from_utf8_lossy(response.body())
    );
    serde_json::from_slice::<HttpSuccessEnvelope<Response>>(response.body())
        .expect("success envelope")
        .into_data()
}

fn get<Response>(routes: &impl RouteExtension, path: &'static str) -> Response
where
    Response: DeserializeOwned,
{
    let response = routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        path,
        None,
        Vec::new(),
    ));
    assert_eq!(
        response.status(),
        200,
        "{}",
        String::from_utf8_lossy(response.body())
    );
    serde_json::from_slice::<HttpSuccessEnvelope<Response>>(response.body())
        .expect("success envelope")
        .into_data()
}

#[derive(Clone)]
struct StorageLockSensitivePolicy {
    storage: Arc<Mutex<OperationalStorage>>,
    policy: RefreshPolicy,
}

impl RefreshPolicyProvider for StorageLockSensitivePolicy {
    fn refresh_policy(&self) -> Result<RefreshPolicy, RefreshPolicyReadError> {
        let _storage = self
            .storage
            .try_lock()
            .map_err(|_| RefreshPolicyReadError)?;
        Ok(self.policy)
    }
}

fn search_filters() -> FilterRequestV1 {
    let mut input =
        FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
    input.text =
        Some(FilterSearchTextV1::try_from("Computer Science").expect("synthetic search text"));
    FilterRequestV1::new(
        bcsp_contracts::NormalizedFilterValuesV1::try_new(input).expect("normalized filters"),
    )
}

// Helpers for the scoped service status (R1) and the Open status (R2),
// batch-status (R3) and section-status (R4) routes.

/// A canonical lowercase SHA-256 value that matches no stored Catalog rows.
const FORGED_SEMANTIC_HASH: &str =
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn target_key(term: &str, campus: &str) -> TermCampusKey {
    TermCampusKey::try_new(term, campus).expect("synthetic target")
}

fn section_10001(target: &TermCampusKey) -> SectionKey {
    SectionKey::try_new(target.term().as_str(), target.campus().as_str(), "10001")
        .expect("synthetic section")
}

/// The database file that `fixture()` opened. The existence check keeps a
/// renamed file from letting a test open a new, empty database instead.
fn fixture_database(fixture: &Fixture) -> PathBuf {
    let database = fixture._directory.path().join("product-routes.sqlite");
    assert!(
        database.is_file(),
        "fixture() database not found at {}",
        database.display()
    );
    database
}

/// Rewrites stored rows through a second SQLite connection, as the storage
/// tests do; the routes read the change in their next transaction.
fn tamper(database: &Path, sql: &str) {
    let connection = Connection::open(database).expect("tamper connection");
    let changed = connection.execute(sql, []).expect("tamper statement");
    assert!(changed > 0, "the tamper statement changed no row: {sql}");
}

fn poison_storage(storage: &Arc<Mutex<OperationalStorage>>) {
    let storage = Arc::clone(storage);
    let poisoned = std::thread::spawn(move || {
        let _guard = storage.lock().expect("storage");
        panic!("simulate a failed storage owner");
    });
    assert!(poisoned.join().is_err());
}

/// Publishes a Catalog and a successful Open pull for `target`, making its
/// Section 10001 ready and OPEN whether or not discovery lists the target.
fn publish_ready_target(
    storage: &Arc<Mutex<OperationalStorage>>,
    target: &TermCampusKey,
    suffix: u8,
) {
    let mut storage = storage.lock().expect("storage lock");
    let version = publish_catalog_subject(
        &mut storage,
        target,
        "198",
        "Computer Science",
        suffix,
        STARTED,
        COMPLETED,
    );
    publish_open_with_suffix(
        &mut storage,
        target,
        &section_10001(target),
        version,
        suffix + 1,
        suffix + 2,
    );
}

/// Publishes a selector whose terms carry their own `published` flag and
/// whose targets may sit in any term with their own `enabled` flag.
fn publish_discovery_targets(
    storage: &mut OperationalStorage,
    terms: &[(&str, bool)],
    targets: &[(&str, &str, bool)],
    suffix: u8,
) {
    let campuses = targets
        .iter()
        .map(|(_, campus, _)| *campus)
        .collect::<BTreeSet<_>>();
    let body = serde_json::to_vec(&serde_json::json!({
      "sourceVersion": "synthetic-v1",
      "terms": terms.iter().map(|(term, published)| serde_json::json!({
        "termId": term,
        "year": term[1..].parse::<u16>().expect("synthetic term year"),
        "termCode": &term[..1],
        "display": format!("Synthetic {term}"),
        "published": published
      })).collect::<Vec<_>>(),
      "campuses": campuses.iter().map(|campus| serde_json::json!({
        "campusCode": campus,
        "display": format!("Synthetic {campus}"),
        "enabled": true
      })).collect::<Vec<_>>(),
      "targets": targets.iter().map(|(term, campus, enabled)| serde_json::json!({
        "termId": term,
        "campusCode": campus,
        "enabled": enabled
      })).collect::<Vec<_>>(),
      "subjects": []
    }))
    .expect("synthetic discovery JSON");
    let snapshot = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::selector(
        decode_discovery_payload(&body).expect("synthetic discovery JSON"),
        SourceProvenance::from_body("SYNTHETIC_DISCOVERY", STARTED, &body),
    )])
    .expect("synthetic discovery");
    storage
        .apply_discovery_refresh(
            to_discovery_refresh_command(&snapshot, trace(suffix), STARTED, COMPLETED)
                .expect("discovery command"),
        )
        .expect("publish discovery");
}

fn window_now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("2026-07-17 timestamp")
}

/// A day the bundled term calendar does not cover. The Unix epoch precedes
/// its first academic year, so adding later academic years keeps it uncovered.
fn uncovered_calendar_now() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
}

fn fixed_public_policy() -> FixedRefreshPolicyProvider {
    FixedRefreshPolicyProvider::new(
        RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
            .expect("fixed public refresh policy"),
    )
}

/// Routes at `now` over any storage access and refresh-policy provider, with
/// their own Open runtime and service status registries.
fn routes_at<P, S>(
    storage: S,
    now: OffsetDateTime,
    policy: P,
    runtime: ServiceRuntimeV1,
) -> SharedProductRoutes<FixedClock, P, S>
where
    P: RefreshPolicyProvider + 'static,
    S: ProductStorageAccess,
{
    SharedProductRoutes::with_storage_access(
        storage,
        SharedRuntimeContext::new(OpenCounterAudience::Public, FixedClock(now), policy),
        Arc::new(OpenRuntimeSnapshotRegistry::default()),
    )
    .with_service_status(Arc::new(ServiceStatusRegistry::new(runtime)))
}

/// Public or Local routes over an existing fixture database with their own
/// demand registry, so the demand of one request is observed on its own.
fn routes_with_demand(
    storage: &Arc<Mutex<OperationalStorage>>,
    runtime: ServiceRuntimeV1,
) -> (Routes, TargetRefreshDemand) {
    routes_with_demand_at(storage, window_now(), runtime)
}

fn routes_with_demand_at(
    storage: &Arc<Mutex<OperationalStorage>>,
    now: OffsetDateTime,
    runtime: ServiceRuntimeV1,
) -> (Routes, TargetRefreshDemand) {
    let demand = TargetRefreshDemand::default();
    let routes = routes_at(Arc::clone(storage), now, fixed_public_policy(), runtime)
        .with_target_refresh_demand(demand.clone());
    (routes, demand)
}

/// The targets the selector projection of the published discovery lists.
fn selectable_targets(storage: &Arc<Mutex<OperationalStorage>>) -> Vec<TermCampusKey> {
    let published = storage
        .lock()
        .expect("storage lock")
        .published_discovery_snapshot()
        .expect("discovery read");
    bcsp_catalog::to_catalog_discovery_response_v1(&published, &[], window_now())
        .expect("selector projection")
        .targets
        .into_iter()
        .map(|target| target.key)
        .collect()
}

fn complete_snapshot_ready(
    storage: &Arc<Mutex<OperationalStorage>>,
    target: &TermCampusKey,
) -> bool {
    storage
        .lock()
        .expect("storage lock")
        .complete_target_snapshot_state(target)
        .expect("complete snapshot state")
        .ready
}

fn demand_targets(demand: &TargetRefreshDemand) -> Vec<TermCampusKey> {
    demand.snapshot().expect("demand snapshot")
}

fn scope_query(target: &TermCampusKey) -> String {
    format!(
        "activeTerm={}&activeCampus={}",
        target.term().as_str(),
        target.campus().as_str()
    )
}

/// Sends the service status request with a raw query string and leaves the
/// status code to the caller.
fn scoped_status(routes: &impl RouteExtension, query: &str) -> ExtensionResponse {
    routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        PRODUCT_SERVICE_STATUS_PATH,
        Some(query.to_owned()),
        Vec::new(),
    ))
}

/// Posts one enveloped request and leaves the status code to the caller.
fn open_request<Request>(
    routes: &impl RouteExtension,
    path: &'static str,
    request: Request,
) -> ExtensionResponse
where
    Request: Serialize,
{
    let body = serde_json::to_vec(&HttpRequestEnvelope::new(request)).expect("request envelope");
    routes.handle(ExtensionRequest::new(RequestMethod::Post, path, None, body))
}

#[derive(Clone, Copy, Debug)]
enum ScopedRoute {
    R1,
    R2,
    R3,
    R4,
}

const SCOPED_ROUTES: [ScopedRoute; 4] = [
    ScopedRoute::R1,
    ScopedRoute::R2,
    ScopedRoute::R3,
    ScopedRoute::R4,
];

const OPEN_ROUTES: [ScopedRoute; 3] = [ScopedRoute::R2, ScopedRoute::R3, ScopedRoute::R4];

/// Sends one of R1 to R4 for `target`; R3 and R4 name its Section 10001.
fn scoped_route(
    routes: &impl RouteExtension,
    route: ScopedRoute,
    target: &TermCampusKey,
) -> ExtensionResponse {
    let batch = OpenBatchKey::from(target.clone());
    let section = section_10001(target);
    match route {
        ScopedRoute::R1 => scoped_status(routes, &scope_query(target)),
        ScopedRoute::R2 => open_request(
            routes,
            PRODUCT_OPEN_STATUS_PATH,
            OpenStatusRequestV1::new(batch),
        ),
        ScopedRoute::R3 => open_request(
            routes,
            PRODUCT_OPEN_BATCH_STATUS_PATH,
            OpenBatchStatusRequestV1::new(batch, vec![section]),
        ),
        ScopedRoute::R4 => open_request(
            routes,
            PRODUCT_OPEN_SECTION_STATUS_PATH,
            OpenSectionStatusRequestV1::new(section),
        ),
    }
}

/// Asserts the status, error code and details of an error envelope. The
/// trace ID is generated per response and is not compared.
fn assert_api_error(
    response: &ExtensionResponse,
    status: u16,
    code: ApiErrorCode,
    details: &[ApiErrorDetail],
    case: &str,
) {
    assert_eq!(
        response.status(),
        status,
        "{case}: {}",
        String::from_utf8_lossy(response.body())
    );
    let error: ApiErrorEnvelope = serde_json::from_slice(response.body())
        .unwrap_or_else(|error| panic!("{case}: error envelope: {error}"));
    assert_eq!(error.error().code(), code, "{case}");
    assert_eq!(error.error().details(), details, "{case}");
}

fn success_data<Response>(response: &ExtensionResponse, case: &str) -> Response
where
    Response: DeserializeOwned,
{
    assert_eq!(
        response.status(),
        200,
        "{case}: {}",
        String::from_utf8_lossy(response.body())
    );
    serde_json::from_slice::<HttpSuccessEnvelope<Response>>(response.body())
        .unwrap_or_else(|error| panic!("{case}: success envelope: {error}"))
        .into_data()
}

/// Asserts a 200 answer from one of R1 to R4 for a ready target whose
/// Section 10001 was published OPEN.
fn assert_scoped_success(
    response: &ExtensionResponse,
    route: ScopedRoute,
    target: &TermCampusKey,
    case: &str,
) {
    let section = section_10001(target);
    match route {
        ScopedRoute::R1 => {
            let status: ServiceStatusV2 = success_data(response, case);
            assert_eq!(status.contract_version, 2, "{case}");
        }
        ScopedRoute::R2 => {
            let status: OpenRefreshStatusV1 = success_data(response, case);
            assert_eq!(status.batch.target(), *target, "{case}");
        }
        ScopedRoute::R3 => {
            let status: OpenBatchStatusV1 = success_data(response, case);
            assert_eq!(
                status
                    .sections
                    .iter()
                    .map(|section| section.section_key.clone())
                    .collect::<Vec<_>>(),
                vec![section],
                "{case}"
            );
        }
        ScopedRoute::R4 => {
            let status: OpenSectionStatusV1 = success_data(response, case);
            assert_eq!(status.section_key, section, "{case}");
            assert_eq!(status.state, OpenState::Open, "{case}");
        }
    }
}

/// Counts every operational-storage lock that the routes take.
struct CountingStorageAccess {
    storage: Arc<Mutex<OperationalStorage>>,
    lock_calls: Arc<AtomicUsize>,
}

impl ProductStorageAccess for CountingStorageAccess {
    type Guard<'a> = MutexGuard<'a, OperationalStorage>;

    fn lock_operational(&self) -> Result<Self::Guard<'_>, ProductStorageLockError> {
        self.lock_calls.fetch_add(1, Ordering::SeqCst);
        self.storage.lock().map_err(|_| ProductStorageLockError)
    }
}

#[derive(Default)]
struct RecordedPhases {
    counts: BTreeMap<String, usize>,
    catalog_loads: BTreeMap<String, usize>,
}

thread_local! {
    /// Phase counts of the request that `performance_phases` runs on this
    /// thread; `None` on every other test thread.
    static RECORDED_PHASES: RefCell<Option<RecordedPhases>> =
        const { RefCell::new(None) };
    static AT_INDEX_READY: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    static AT_VERIFICATION_ROW: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Keeps the global maximum level off until `PhaseRecorder` is the process
/// default, so that no callsite is registered against the no-op default.
static PHASE_RECORDER_ARMED: AtomicBool = AtomicBool::new(false);

/// Process-wide recorder of `bcsp_performance` events. Tracing caches one
/// interest per callsite for all threads; under a thread-local subscriber, a
/// callsite first reached on another test thread would cache "never".
///
/// `performance_phases` installs it as the global default of this test
/// binary. No other test here may install a global subscriber: whichever
/// installation runs second fails, depending on the test order.
struct PhaseRecorder;

impl<S> Layer<S> for PhaseRecorder
where
    S: tracing::Subscriber,
{
    fn register_callsite(&self, metadata: &'static tracing::Metadata<'static>) -> Interest {
        if metadata.target() == "bcsp_performance" {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        if PHASE_RECORDER_ARMED.load(Ordering::SeqCst) {
            None
        } else {
            Some(LevelFilter::OFF)
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        if event.metadata().target() != "bcsp_performance" {
            return;
        }
        let mut index_ready = false;
        let mut final_fts_row = false;
        RECORDED_PHASES.with(|recorded| {
            let mut recorded = recorded.borrow_mut();
            let Some(recorded) = recorded.as_mut() else {
                return;
            };
            let mut fields = PhaseFields::default();
            event.record(&mut fields);
            if let Some(phase) = fields.phase {
                index_ready = phase == "prepared_fts_index_ready";
                final_fts_row = phase == "prepared_fts_verification_scan";
                if phase == "sqlite_discovery_catalog_load" {
                    let target = fields.target.expect("SQLite Catalog load has a target");
                    *recorded.catalog_loads.entry(target).or_default() += 1;
                }
                *recorded.counts.entry(phase).or_default() += 1;
            }
        });
        if index_ready && let Some(action) = AT_INDEX_READY.with(|slot| slot.borrow_mut().take()) {
            action();
        }
        if final_fts_row {
            let action = AT_VERIFICATION_ROW.with(|slot| slot.borrow_mut().take());
            if let Some(action) = action {
                action();
            }
        }
    }
}

#[derive(Default)]
struct PhaseFields {
    phase: Option<String>,
    target: Option<String>,
}

impl Visit for PhaseFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "phase" {
            self.phase = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "target_key" {
            self.target = Some(format!("{value:?}"));
        }
    }
}

/// Runs `request` on this thread and returns the `bcsp_performance` events
/// it emitted, counted by phase.
fn performance_phases(request: impl FnOnce()) -> BTreeMap<String, usize> {
    performance_trace(request).counts
}

fn performance_trace(request: impl FnOnce()) -> RecordedPhases {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(PhaseRecorder))
            .expect("no other global subscriber in this test binary");
        PHASE_RECORDER_ARMED.store(true, Ordering::SeqCst);
        // Recompute the maximum level and the cached callsite interest now
        // that the armed recorder is the global default.
        tracing::callsite::rebuild_interest_cache();
    });
    RECORDED_PHASES.with(|recorded| *recorded.borrow_mut() = Some(RecordedPhases::default()));
    request();
    RECORDED_PHASES
        .with(|recorded| recorded.borrow_mut().take())
        .expect("phase counts of this thread")
}

/// The four phases `SharedRuntimeContext::catalog_discovery` records.
const CATALOG_DISCOVERY_PHASES: [&str; 4] = [
    "sqlite_discovery_snapshot_load",
    "discovery_selector_projection",
    "sqlite_discovery_catalog_load",
    "discovery_full_projection",
];

fn catalog_discovery_phase_counts(phases: &BTreeMap<String, usize>) -> [usize; 4] {
    CATALOG_DISCOVERY_PHASES.map(|phase| phases.get(phase).copied().unwrap_or(0))
}

#[test]
fn shared_inventory_serves_real_sqlite_catalog_query_detail_and_open_projections() {
    let fixture = fixture();
    assert_eq!(SHARED_PRODUCT_ROUTE_INVENTORY.len(), 12);
    assert!(SHARED_PRODUCT_ROUTE_INVENTORY.iter().all(|route| {
        route.path().starts_with("/api/v1/")
            && matches!(route.method(), RequestMethod::Get | RequestMethod::Post)
    }));

    let schema_response = fixture.routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        PRODUCT_FILTER_SCHEMA_PATH,
        None,
        Vec::new(),
    ));
    assert_eq!(schema_response.status(), 200);
    let schema =
        serde_json::from_slice::<HttpSuccessEnvelope<FilterSchemaV1>>(schema_response.body())
            .expect("filter-schema envelope")
            .into_data();
    assert_eq!(schema.fields.len(), bcsp_contracts::FILTER_FIELD_COUNT);

    let discovery: CatalogDiscoveryResponseV1 = post(
        &fixture.routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(discovery.targets.len(), 1);
    assert_eq!(discovery.targets[0].key, fixture.target);

    let options: FilterOptionsResponseV2 = post(
        &fixture.routes,
        PRODUCT_FILTER_OPTIONS_PATH,
        FilterOptionsRequestV2 {
            contract_version: QUERY_CONTRACT_VERSION,
            term: TermId::try_from("72026").unwrap(),
            campuses: vec![CampusCode::try_from("NB").unwrap()],
            field: FilterOptionsFieldV2::Instructor,
            query: Some("SMI".to_owned()),
            limit: Some(10),
        },
    );
    assert_eq!(options.options.len(), 1);
    assert_eq!(options.options[0].value, "Pat Smith");

    let mut validation_input =
        FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
    validation_input.campuses = vec![CampusCode::try_from("NB").unwrap()];
    validation_input.subjects = ["997", "999"]
        .into_iter()
        .map(|value| value.try_into().unwrap())
        .collect();
    validation_input.text = Some(FilterSearchTextV1::try_from("retired missing").unwrap());
    validation_input.course_number_bands = vec![900];
    validation_input.levels = vec![FilterTokenV1::try_from("G").unwrap()];
    validation_input.core.codes = ["AAA", "ZZZ"]
        .into_iter()
        .map(|value| FilterTokenV1::try_from(value).unwrap())
        .collect();
    validation_input.instructors = vec![FilterTokenV1::try_from("Removed Instructor").unwrap()];
    validation_input.meeting_locations.locations = vec![FilterTokenV1::try_from("BUSCH").unwrap()];
    validation_input.exam_codes = vec![FilterTokenV1::try_from("X").unwrap()];
    let validation: DynamicFilterValidationResponseV3 = post(
        &fixture.routes,
        PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
        DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
            bcsp_contracts::NormalizedFilterValuesV1::try_new(validation_input)
                .expect("validation filters"),
        )),
    );
    assert_eq!(validation.contract_version, QUERY_CONTRACT_VERSION);
    assert_eq!(validation.target_versions.len(), 1);
    assert_eq!(validation.target_versions[0].target, fixture.target);
    assert_eq!(validation.target_versions[0].content_version.get(), 1);
    assert_eq!(
        validation
            .invalid_values
            .iter()
            .map(|invalid| (invalid.field, invalid.value.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (FilterFieldId::CourseSubject, "997"),
            (FilterFieldId::CourseSubject, "999"),
            (FilterFieldId::CourseText, "missing"),
            (FilterFieldId::CourseText, "retired"),
            (FilterFieldId::CourseNumberBand, "900"),
            (FilterFieldId::CourseLevel, "G"),
            (FilterFieldId::CourseCoreCode, "AAA"),
            (FilterFieldId::CourseCoreCode, "ZZZ"),
            (FilterFieldId::SectionInstructor, "Removed Instructor"),
            (FilterFieldId::SectionMeetingLocation, "BUSCH"),
            (FilterFieldId::SectionExam, "X"),
        ]
    );

    let filters = search_filters();
    let courses: CourseQueryResponseV1 = post(
        &fixture.routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: filters.clone(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        },
    );
    assert_eq!(courses.page.total, 1);
    let course_key = courses.items[0].group.key.clone();
    assert_eq!(
        courses.items[0].variants[0].sections[0].open.state,
        LiveOpenStateV1::Open
    );

    let sections: SectionQueryResponseV1 = post(
        &fixture.routes,
        PRODUCT_SECTION_SEARCH_PATH,
        SectionQueryRequestV1 {
            filters,
            page: PageRequestV1::default(),
            sort: SectionSortV1::default(),
        },
    );
    assert_eq!(sections.page.total, 1);
    assert_eq!(sections.items[0].section.section.key, fixture.section);
    assert_eq!(sections.items[0].section.open.state, LiveOpenStateV1::Open);

    let course_detail: CourseDetailResponseV1 = post(
        &fixture.routes,
        PRODUCT_COURSE_DETAIL_PATH,
        CourseDetailRequestV1::new(course_key.clone()),
    );
    assert_eq!(course_detail.course.group.key, course_key);
    let section_detail: SectionDetailResponseV1 = post(
        &fixture.routes,
        PRODUCT_SECTION_DETAIL_PATH,
        SectionDetailRequestV1::new(fixture.section.clone()),
    );
    assert_eq!(section_detail.section.section.key, fixture.section);
    assert_eq!(section_detail.section.open.state, LiveOpenStateV1::Open);

    let open: OpenRefreshStatusV1 = post(
        &fixture.routes,
        PRODUCT_OPEN_STATUS_PATH,
        OpenStatusRequestV1::new(OpenBatchKey::from(fixture.target.clone())),
    );
    assert_eq!(open.scheduler.lane, OpenSchedulerLane::ActiveWatch);
    assert_eq!(open.scheduler.active_watch_count, 2);
    assert!(open.last_valid_observation.is_some());

    let open_section: OpenSectionStatusV1 = post(
        &fixture.routes,
        PRODUCT_OPEN_SECTION_STATUS_PATH,
        OpenSectionStatusRequestV1::new(fixture.section.clone()),
    );
    assert_eq!(open_section.section_key, fixture.section);
    assert_eq!(open_section.state, OpenState::Open);
}

#[test]
fn batch_status_projects_once_and_keeps_valid_sections_when_one_saved_key_is_missing() {
    let fixture = fixture();
    let missing = SectionKey::try_new(
        fixture.target.term().as_str(),
        fixture.target.campus().as_str(),
        "99999",
    )
    .expect("valid stale Section identity");

    let status: OpenBatchStatusV1 = post(
        &fixture.routes,
        PRODUCT_OPEN_BATCH_STATUS_PATH,
        OpenBatchStatusRequestV1::new(
            OpenBatchKey::from(fixture.target.clone()),
            vec![fixture.section.clone(), missing],
        ),
    );

    assert_eq!(status.refresh.batch.target(), fixture.target);
    assert_eq!(status.sections.len(), 1);
    assert_eq!(status.sections[0].section_key, fixture.section);
    assert_eq!(status.sections[0].state, OpenState::Open);
}

#[test]
fn service_status_v2_requires_complete_snapshots_before_reporting_ready() {
    let directory = TempDir::new().expect("temporary directory");
    let storage = Arc::new(Mutex::new(
        OperationalStorage::open(directory.path().join("status-readiness.sqlite"))
            .expect("file-backed storage"),
    ));
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("public policy");
    let routes = SharedProductRoutes::new(
        Arc::clone(&storage),
        SharedRuntimeContext::new(
            OpenCounterAudience::Public,
            FixedClock(OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("clock")),
            FixedRefreshPolicyProvider::new(policy),
        ),
        Arc::new(OpenRuntimeSnapshotRegistry::default()),
    )
    .with_service_status(Arc::new(ServiceStatusRegistry::new(
        ServiceRuntimeV1::Public,
    )));

    let initial: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(initial.level, ServiceLevelV1::Initializing);
    assert_eq!(initial.targets.len(), 9);
    assert!(initial.targets.iter().all(|target| !target.usable));

    for (position, target) in initial.targets.iter().enumerate() {
        let suffix = 10 + u8::try_from(position).expect("nine automatic targets") * 3;
        let section = SectionKey::new(
            target.target.term().clone(),
            target.target.campus().clone(),
            "10001".parse().expect("index"),
        );
        let version = {
            let mut storage = storage.lock().expect("storage");
            publish_catalog_subject(
                &mut storage,
                &target.target,
                "198",
                "Computer Science",
                suffix,
                STARTED,
                COMPLETED,
            )
        };
        let catalog_only: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
        let pending = catalog_only
            .targets
            .iter()
            .find(|item| item.target == target.target)
            .expect("catalog-only target");
        assert_eq!(
            pending.snapshot_availability,
            ServiceSnapshotAvailabilityV2::NoCompleteSnapshot
        );
        assert!(
            !pending.usable,
            "a Catalog without Open is not a complete snapshot"
        );
        assert_ne!(catalog_only.level, ServiceLevelV1::Ready);

        publish_open_with_suffix(
            &mut storage.lock().expect("storage"),
            &target.target,
            &section,
            version,
            suffix + 1,
            suffix + 2,
        );
        let completed: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
        assert_eq!(
            completed.level,
            if position + 1 == initial.targets.len() {
                ServiceLevelV1::Ready
            } else {
                ServiceLevelV1::PartiallyReady
            },
        );
    }

    routes
        .service_status_registry()
        .publish_target_activity(TargetWorkActivity {
            target: initial.targets[0].target.clone(),
            work_state: ServiceWorkStateV2::RetryWait,
            stage: Some(ServiceOperationStageV2::OpenFetch),
            started_at: None,
            next_retry_at: Some(
                OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX + 30).expect("retry"),
            ),
            error: None,
        });
    let retrying: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(retrying.level, ServiceLevelV1::Degraded);
    assert!(retrying.targets.iter().all(|target| target.usable));
}

#[test]
fn service_status_keeps_the_v1_error_payload_when_storage_is_unavailable() {
    let fixture = fixture();
    let storage = Arc::clone(&fixture.storage);
    let poisoned = std::thread::spawn(move || {
        let _guard = storage.lock().expect("storage");
        panic!("simulate a failed storage owner");
    });
    assert!(poisoned.join().is_err());

    let status: ServiceStatusV1 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(status.contract_version, 1);
    assert_eq!(status.level, ServiceLevelV1::Error);
    assert!(status.targets.is_empty());
    assert_eq!(status.issues.len(), 1);
    assert_eq!(status.issues[0].code, "SERVICE_STATUS_STORAGE_UNAVAILABLE");
}

// ST-08
#[test]
fn scoped_and_open_status_routes_report_a_poisoned_storage_lock_before_validating_targets() {
    // R1 keeps the V1 payload, the Open routes answer 500, and an invalid
    // batch is still rejected before the lock.
    let poisoned = fixture();
    let demand = TargetRefreshDemand::default();
    let storage = Arc::clone(&poisoned.storage);
    let target = poisoned.target.clone();
    let routes = poisoned.routes.with_target_refresh_demand(demand.clone());
    poison_storage(&storage);

    let status: ServiceStatusV1 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &target),
        "R1 behind a poisoned storage lock",
    );
    assert_eq!(status.contract_version, 1);
    assert_eq!(status.level, ServiceLevelV1::Error);
    assert!(status.targets.is_empty());
    assert_eq!(status.issues.len(), 1);
    assert_eq!(status.issues[0].component, ServiceIssueComponentV1::Storage);
    assert_eq!(status.issues[0].code, "SERVICE_STATUS_STORAGE_UNAVAILABLE");
    for route in OPEN_ROUTES {
        assert_api_error(
            &scoped_route(&routes, route, &target),
            500,
            ApiErrorCode::InternalError,
            &[],
            &format!("{route:?} behind a poisoned storage lock"),
        );
    }
    assert_api_error(
        &open_request(
            &routes,
            PRODUCT_OPEN_BATCH_STATUS_PATH,
            OpenBatchStatusRequestV1::new(OpenBatchKey::from(target.clone()), Vec::new()),
        ),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "R3 without Sections behind a poisoned storage lock",
    );
    assert!(demand_targets(&demand).is_empty());
}

// ST-08
#[test]
fn open_status_routes_report_an_unreadable_refresh_policy_that_scoped_status_does_not_read() {
    // The Open routes read the policy before the lock; R1 never reads it.
    let fixture = fixture();
    let demand = TargetRefreshDemand::default();
    let routes = routes_at(
        Arc::clone(&fixture.storage),
        window_now(),
        || -> Result<RefreshPolicy, RefreshPolicyReadError> { Err(RefreshPolicyReadError) },
        ServiceRuntimeV1::Public,
    )
    .with_target_refresh_demand(demand.clone());
    for route in OPEN_ROUTES {
        assert_api_error(
            &scoped_route(&routes, route, &fixture.target),
            503,
            ApiErrorCode::UpstreamUnavailable,
            &[],
            &format!("{route:?} with an unreadable refresh policy"),
        );
    }
    assert!(demand_targets(&demand).is_empty());
    let status: ServiceStatusV2 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &fixture.target),
        "R1 with an unreadable refresh policy",
    );
    assert_eq!(status.contract_version, 2);
    assert_eq!(demand_targets(&demand), vec![fixture.target.clone()]);
}

#[test]
fn service_status_v2_reports_the_latest_open_failure_and_clears_it_after_success() {
    let fixture = fixture();
    {
        let mut storage = fixture.storage.lock().expect("storage");
        storage
            .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
                attempt_id: trace(30),
                run_id: trace(31),
                target: fixture.target.clone(),
                captured_catalog_content_version: fixture.content_version,
                rutgers_day: "2026-07-17".to_owned(),
                started_at: STARTED.to_owned(),
                lane: OpenRequestLane::ActiveWatch,
                requested_interval_seconds: Some(30),
                effective_interval_seconds: Some(10),
                schedule_lag_ms: None,
            })
            .expect("begin failing pull");
        storage
            .finish_open_pull_failure(&FinishOpenPullFailureCommand {
                attempt_id: trace(30),
                completed_at: COMPLETED.to_owned(),
                http: OpenHttpAuditMetadata {
                    http_status: Some(503),
                    content_type: Some("application/json".to_owned()),
                    ..OpenHttpAuditMetadata::default()
                },
                error_code: "OPEN_UPSTREAM_TRANSPORT".to_owned(),
                diagnostic_token: None,
            })
            .expect("record failing pull");
    }

    let failed: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    let target = failed
        .targets
        .iter()
        .find(|target| target.target == fixture.target)
        .expect("target after failure");
    assert!(
        target.usable,
        "a failed refresh retains the last complete snapshot"
    );
    let error = target.error.as_ref().expect("latest failure is visible");
    assert_eq!(error.code, "OPEN_UPSTREAM_TRANSPORT");
    assert_eq!(error.http_status, Some(503));
    assert_eq!(error.trace_id, Some(trace(30)));

    publish_open_with_suffix(
        &mut fixture.storage.lock().expect("storage"),
        &fixture.target,
        &fixture.section,
        fixture.content_version,
        32,
        33,
    );
    let recovered: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    let target = recovered
        .targets
        .iter()
        .find(|target| target.target == fixture.target)
        .expect("target after recovery");
    assert!(target.usable);
    assert!(
        target.error.is_none(),
        "a historical failure is not the current failure"
    );
}

fn assert_summer_automatic_summaries(status: &ServiceStatusV2) {
    assert_eq!(
        status
            .automatic_term_summaries
            .iter()
            .map(|summary| (
                summary.term.as_str(),
                summary.ready_target_count,
                summary.total_target_count
            ))
            .collect::<Vec<_>>(),
        [("72026", 1, 3), ("92026", 0, 3), ("02027", 0, 3)]
    );
}

#[test]
fn service_status_v2_reports_the_window_and_complete_target_readiness() {
    let fixture = fixture();
    let target = fixture.target.clone();
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);

    assert_eq!(status.contract_version, 2);
    assert_eq!(status.term_window.current_term.as_str(), "72026");
    assert_eq!(status.term_window.next_term.as_str(), "92026");
    assert_eq!(
        status
            .term_window
            .visible_terms
            .iter()
            .map(|term| (term.term.as_str(), term.relative_offset))
            .collect::<Vec<_>>(),
        [("72026", 0), ("92026", 1), ("02027", 2)]
    );
    assert!(
        status
            .term_window
            .visible_terms
            .iter()
            .all(|term| { term.auto_managed && term.watchable && !term.manual_pull_allowed })
    );
    assert_eq!(
        status.term_window.visible_terms[0].publication,
        ServiceTermPublicationV2::Published,
    );
    assert!(
        status.term_window.visible_terms[1..]
            .iter()
            .all(|term| { term.publication == ServiceTermPublicationV2::Unpublished })
    );
    assert_eq!(status.targets.len(), 9);
    assert_eq!(status.level, ServiceLevelV1::PartiallyReady);
    assert_summer_automatic_summaries(&status);
    assert!(
        status
            .targets
            .iter()
            .all(|target| { matches!(target.target.campus().as_str(), "NB" | "NK" | "CM") })
    );
    let ready = status
        .targets
        .iter()
        .find(|state| state.target == target)
        .expect("ready current target");
    assert_eq!(
        ready.snapshot_availability,
        ServiceSnapshotAvailabilityV2::Ready
    );
    assert!(ready.usable);
    assert!(demand.snapshot().expect("demand snapshot").is_empty());
}

#[test]
fn stale_publication_evidence_does_not_remove_ready_target_usability() {
    let fixture = fixture();
    let stale_now = OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX + 6 * 60 * 60 + 1)
        .expect("stale discovery timestamp");
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(stale_now),
        FixedRefreshPolicyProvider::new(policy),
    );
    let routes = SharedProductRoutes::new(
        fixture.storage.clone(),
        runtime,
        Arc::new(OpenRuntimeSnapshotRegistry::default()),
    )
    .with_service_status(Arc::new(ServiceStatusRegistry::new(
        ServiceRuntimeV1::Public,
    )));

    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    let current = status
        .term_window
        .visible_terms
        .iter()
        .find(|term| &term.term == fixture.target.term())
        .expect("current visible term");
    assert_eq!(current.publication, ServiceTermPublicationV2::Unknown);
    let ready = status
        .targets
        .iter()
        .find(|target| target.target == fixture.target)
        .expect("retained ready target");
    assert_eq!(
        ready.snapshot_availability,
        ServiceSnapshotAvailabilityV2::Ready,
    );
    assert!(ready.usable);
}

#[test]
fn local_service_status_v2_is_a_five_term_by_three_campus_matrix() {
    let fixture = fixture();
    let routes = fixture
        .routes
        .with_service_status(Arc::new(ServiceStatusRegistry::new(
            ServiceRuntimeV1::Local,
        )));

    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);

    assert_eq!(status.term_window.visible_terms.len(), 5);
    assert_eq!(
        status
            .term_window
            .visible_terms
            .iter()
            .map(|term| (term.term.as_str(), term.relative_offset))
            .collect::<Vec<_>>(),
        vec![
            ("02026", -2),
            ("12026", -1),
            ("72026", 0),
            ("92026", 1),
            ("02027", 2),
        ]
    );
    assert_eq!(status.targets.len(), 15);
    assert_summer_automatic_summaries(&status);
    for term in &status.term_window.visible_terms {
        assert_eq!(term.auto_managed, term.relative_offset >= 0);
        assert_eq!(term.watchable, term.relative_offset >= 0);
        assert_eq!(term.manual_pull_allowed, term.relative_offset < 0);
        assert_eq!(
            status
                .targets
                .iter()
                .filter(|target| target.target.term() == &term.term)
                .map(|target| target.target.campus().as_str())
                .collect::<Vec<_>>(),
            vec!["CM", "NB", "NK"],
        );
    }
}

#[test]
fn service_status_v2_preserves_concurrent_workflow_identity_for_one_target() {
    let fixture = fixture();
    let catalog_operation = WorkflowOperationId {
        target: fixture.target.clone(),
        kind: TargetWorkflowKind::CompleteSnapshot,
    };
    let serving_open_operation = WorkflowOperationId {
        target: fixture.target.clone(),
        kind: TargetWorkflowKind::OpenRefresh,
    };
    let third_operation = WorkflowOperationId {
        target: TermCampusKey::try_new("92026", "NK").expect("third target"),
        kind: TargetWorkflowKind::CompleteSnapshot,
    };
    for (id, stage) in [
        (
            catalog_operation.clone(),
            ServiceOperationStageV2::CatalogProcess,
        ),
        (
            serving_open_operation.clone(),
            ServiceOperationStageV2::OpenFetch,
        ),
        (third_operation, ServiceOperationStageV2::CatalogFetch),
    ] {
        fixture
            .status
            .publish_workflow_operation(WorkflowOperationActivity {
                id,
                stage,
                started_at: OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX)
                    .expect("operation timestamp"),
            });
    }

    let concurrent: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(concurrent.operations.len(), REFRESH_MAX_CONCURRENCY);
    assert!(concurrent.operations.len() <= REFRESH_MAX_CONCURRENCY);
    assert_eq!(
        concurrent
            .operations
            .iter()
            .filter(|operation| operation.target == fixture.target)
            .count(),
        2
    );
    let target = concurrent
        .targets
        .iter()
        .find(|target| target.target == fixture.target)
        .expect("aggregated target");
    assert_eq!(target.work_state, ServiceWorkStateV2::Running);
    assert_eq!(target.stage, Some(ServiceOperationStageV2::CatalogProcess));

    fixture
        .status
        .clear_workflow_operation(&serving_open_operation);
    let after_open: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(after_open.operations.len(), 2);
    assert!(after_open.operations.iter().any(|operation| {
        operation.target == catalog_operation.target
            && operation.stage == ServiceOperationStageV2::CatalogProcess
    }));
    assert_eq!(
        after_open
            .operations
            .iter()
            .filter(|operation| operation.target == fixture.target)
            .count(),
        1
    );
}

#[test]
fn product_routes_read_dynamic_policy_before_locking_the_shared_database() {
    let fixture = fixture();
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(
            OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("2026-07-17 timestamp"),
        ),
        StorageLockSensitivePolicy {
            storage: fixture.storage.clone(),
            policy,
        },
    );
    let open_runtime = Arc::new(OpenRuntimeSnapshotRegistry::default());
    open_runtime
        .replace(
            fixture.target.clone(),
            OpenRuntimeSnapshot {
                lane: OpenSchedulerLane::ActiveWatch,
                active_watch_count: 1,
                ..OpenRuntimeSnapshot::default()
            },
        )
        .expect("register target runtime");
    let routes = SharedProductRoutes::new(fixture.storage.clone(), runtime, open_runtime)
        .with_service_status(Arc::new(ServiceStatusRegistry::new(
            ServiceRuntimeV1::Public,
        )));

    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert!(
        status
            .targets
            .iter()
            .any(|target| target.target == fixture.target && target.usable)
    );

    let courses: CourseQueryResponseV1 = post(
        &routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: search_filters(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        },
    );
    assert_eq!(courses.page.total, 1);

    let open: OpenRefreshStatusV1 = post(
        &routes,
        PRODUCT_OPEN_STATUS_PATH,
        OpenStatusRequestV1::new(OpenBatchKey::from(fixture.target)),
    );
    assert!(open.last_valid_observation.is_some());
}

#[test]
fn discovery_subject_dictionary_follows_the_current_catalog_publication() {
    let fixture = fixture();
    let first: CatalogDiscoveryResponseV1 = post(
        &fixture.routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(first.subjects.len(), 1);
    assert_eq!(first.subjects[0].code.as_str(), "198");
    assert_eq!(
        first.subjects[0].label,
        CatalogFieldKnowledge::present("Computer Science".to_owned())
    );
    let CatalogSubjectProvenanceV1::Catalog {
        content_version,
        catalog,
    } = &first.subjects[0].provenance
    else {
        panic!("an empty selector dictionary must be supplemented by Catalog evidence");
    };
    assert_eq!(content_version.get(), 1);
    assert_eq!(catalog.observation_id, trace(2));
    assert_eq!(catalog.target, fixture.target);

    let replacement_version = publish_catalog_subject(
        &mut fixture.storage.lock().expect("operational storage lock"),
        &fixture.target,
        "640",
        "Statistics",
        5,
        "2026-07-18T00:00:00Z",
        "2026-07-18T00:00:01Z",
    );
    assert_eq!(replacement_version, 2);
    publish_open_with_suffix(
        &mut fixture.storage.lock().expect("operational storage lock"),
        &fixture.target,
        &fixture.section,
        replacement_version,
        8,
        9,
    );
    fixture
        .routes
        .rebuild_prepared_serving_snapshot()
        .expect("publish replacement prepared generation");

    let replacement: CatalogDiscoveryResponseV1 = post(
        &fixture.routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(replacement.subjects.len(), 1);
    assert_eq!(replacement.subjects[0].code.as_str(), "640");
    assert_eq!(
        replacement.subjects[0].label,
        CatalogFieldKnowledge::present("Statistics".to_owned())
    );
    let CatalogSubjectProvenanceV1::Catalog {
        content_version,
        catalog,
    } = &replacement.subjects[0].provenance
    else {
        panic!("replacement dictionary entry must retain Catalog provenance");
    };
    assert_eq!(content_version.get(), 2);
    assert_eq!(catalog.observation_id, trace(5));
    assert_eq!(catalog.target, fixture.target);
    assert!(
        replacement
            .subjects
            .iter()
            .all(|subject| subject.code.as_str() != "198")
    );
}

#[test]
fn discovery_exposes_dictionaries_for_each_ready_target_without_a_global_term_gate() {
    let directory = TempDir::new().expect("temporary directory");
    let database = directory.path().join("subject-hydration.sqlite");
    let mut storage = OperationalStorage::open(database).expect("operational SQLite");
    publish_discovery_campuses(&mut storage, &[("NB", "New Brunswick"), ("NK", "Newark")]);
    let first_target = TermCampusKey::try_new("72026", "NB").expect("first target");
    let second_target = TermCampusKey::try_new("72026", "NK").expect("second target");
    let first_section = SectionKey::try_new("72026", "NB", "10001").expect("first section");
    let second_section = SectionKey::try_new("72026", "NK", "10001").expect("second section");
    let first_version = publish_catalog_subject(
        &mut storage,
        &first_target,
        "198",
        "Computer Science",
        6,
        STARTED,
        COMPLETED,
    );
    publish_open_with_suffix(
        &mut storage,
        &first_target,
        &first_section,
        first_version,
        8,
        9,
    );

    let now = OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("2026-07-17 timestamp");
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(now),
        FixedRefreshPolicyProvider::new(policy),
    );
    let routes = SharedProductRoutes::new(
        Arc::new(Mutex::new(storage)),
        runtime,
        Arc::new(OpenRuntimeSnapshotRegistry::default()),
    )
    .with_service_status(Arc::new(ServiceStatusRegistry::new(
        ServiceRuntimeV1::Public,
    )));

    let partial: CatalogDiscoveryResponseV1 = post(
        &routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(partial.subjects.len(), 1);
    assert_eq!(partial.subjects[0].target, first_target);
    assert_eq!(partial.subjects[0].code.as_str(), "198");
    assert_eq!(partial.core_code_dictionaries.len(), 1);
    assert_eq!(partial.core_code_dictionaries[0].target, first_target);
    assert_eq!(partial.core_code_dictionaries[0].options[0].code, "CCO");

    let second_version = publish_catalog_subject(
        &mut routes.storage().lock().expect("operational storage lock"),
        &second_target,
        "640",
        "Statistics",
        7,
        "2026-07-18T00:00:00Z",
        "2026-07-18T00:00:01Z",
    );
    publish_open_with_suffix(
        &mut routes.storage().lock().expect("operational storage lock"),
        &second_target,
        &second_section,
        second_version,
        10,
        11,
    );
    routes
        .rebuild_prepared_serving_snapshot()
        .expect("publish second-target prepared generation");
    let complete: CatalogDiscoveryResponseV1 = post(
        &routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(complete.subjects.len(), 2);
    assert!(
        complete
            .subjects
            .iter()
            .any(|subject| { subject.target == first_target && subject.code.as_str() == "198" })
    );
    assert!(
        complete
            .subjects
            .iter()
            .any(|subject| { subject.target == second_target && subject.code.as_str() == "640" })
    );
}

#[test]
fn product_routes_require_typed_http_envelopes_and_do_not_guess_unlisted_routes() {
    let fixture = fixture();
    let bare_request = CourseQueryRequestV1 {
        filters: search_filters(),
        page: PageRequestV1::default(),
        sort: CourseSortV1::default(),
    };
    let response = fixture.routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        PRODUCT_COURSE_SEARCH_PATH,
        None,
        serde_json::to_vec(&bare_request).expect("bare request"),
    ));
    assert_eq!(response.status(), 400);
    let error: ApiErrorEnvelope = serde_json::from_slice(response.body()).expect("error envelope");
    assert_eq!(error.error().code(), ApiErrorCode::MalformedRequest);

    let response = fixture.routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        "/api/v1/query/unlisted",
        None,
        Vec::new(),
    ));
    assert_eq!(response.status(), 404);
}

#[test]
fn selected_discovered_target_without_a_complete_snapshot_returns_target_details() {
    let fixture = fixture();
    publish_discovery_campuses_with_suffix(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("NB", "New Brunswick"), ("NK", "Newark")],
        9,
    );
    fixture
        .routes
        .rebuild_prepared_serving_snapshot()
        .expect("publish discovery-only prepared generation");
    let mut input =
        FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
    input.campuses = vec![CampusCode::try_from("NK").expect("synthetic campus")];
    let request = CourseQueryRequestV1 {
        filters: FilterRequestV1::new(
            bcsp_contracts::NormalizedFilterValuesV1::try_new(input).expect("filters"),
        ),
        page: PageRequestV1::default(),
        sort: CourseSortV1::default(),
    };
    let body = serde_json::to_vec(&HttpRequestEnvelope::new(request)).expect("request envelope");

    let response = fixture.routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        PRODUCT_COURSE_SEARCH_PATH,
        None,
        body,
    ));

    assert_eq!(response.status(), 503);
    assert!(String::from_utf8_lossy(response.body()).contains("\"kind\":\"TARGET_NOT_READY\""));
    let error: ApiErrorEnvelope = serde_json::from_slice(response.body()).expect("error envelope");
    assert_eq!(error.error().code(), ApiErrorCode::SearchDataNotReady);
    assert_eq!(
        error.error().details(),
        &[ApiErrorDetail::TargetNotReady {
            target: TermCampusKey::try_new("72026", "NK").expect("unready target")
        }]
    );
}

#[test]
fn exact_selected_target_gate_ignores_unselected_unready_targets() {
    let fixture = fixture();
    {
        let mut storage = fixture.storage.lock().expect("storage lock");
        publish_discovery_campuses_with_suffix(
            &mut storage,
            &[("NB", "New Brunswick"), ("NK", "Newark")],
            9,
        );
    }

    let mut input =
        FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
    input.campuses = vec![CampusCode::try_from("NB").expect("synthetic campus")];
    let filters = FilterRequestV1::new(
        bcsp_contracts::NormalizedFilterValuesV1::try_new(input).expect("filters"),
    );
    let course = CourseQueryRequestV1 {
        filters: filters.clone(),
        page: PageRequestV1::default(),
        sort: CourseSortV1::default(),
    };
    let section = SectionQueryRequestV1 {
        filters,
        page: PageRequestV1::default(),
        sort: SectionSortV1::default(),
    };
    let options = FilterOptionsRequestV2 {
        contract_version: QUERY_CONTRACT_VERSION,
        term: TermId::try_from("72026").unwrap(),
        campuses: vec![CampusCode::try_from("NB").unwrap()],
        field: FilterOptionsFieldV2::Instructor,
        query: Some("smi".to_owned()),
        limit: None,
    };

    let courses: CourseQueryResponseV1 = post(&fixture.routes, PRODUCT_COURSE_SEARCH_PATH, course);
    assert_eq!(courses.page.total, 1);
    let sections: SectionQueryResponseV1 =
        post(&fixture.routes, PRODUCT_SECTION_SEARCH_PATH, section);
    assert_eq!(sections.page.total, 1);
    let options: FilterOptionsResponseV2 =
        post(&fixture.routes, PRODUCT_FILTER_OPTIONS_PATH, options);
    assert_eq!(options.options[0].value, "Pat Smith");
}

#[test]
fn mixed_case_core_codes_validate_and_match_in_their_canonical_uppercase_form() {
    let directory = TempDir::new().expect("temporary directory");
    let database = directory.path().join("mixed-case-core.sqlite");
    let mut storage = OperationalStorage::open(database).expect("operational SQLite");
    publish_discovery(&mut storage);
    let target = TermCampusKey::try_new("72026", "NB").expect("synthetic target");
    let section = SectionKey::try_new("72026", "NB", "10001").expect("synthetic section");
    let content_version = publish_catalog_subject_with_core(
        &mut storage,
        &target,
        ("198", "Computer Science"),
        2,
        STARTED,
        COMPLETED,
        ("AHo", "Arts and Humanities (o)"),
    );
    publish_open(&mut storage, &target, &section, content_version);
    let now = OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX).expect("2026-07-17 timestamp");
    let policy = RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
        .expect("fixed public refresh policy");
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        FixedClock(now),
        FixedRefreshPolicyProvider::new(policy),
    );
    let routes = SharedProductRoutes::new(
        Arc::new(Mutex::new(storage)),
        runtime,
        Arc::new(OpenRuntimeSnapshotRegistry::default()),
    )
    .with_service_status(Arc::new(ServiceStatusRegistry::new(
        ServiceRuntimeV1::Public,
    )));

    // Discovery keeps the feed's spelling: it is what the page displays.
    let discovery: CatalogDiscoveryResponseV1 = post(
        &routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(discovery.core_code_dictionaries.len(), 1);
    assert_eq!(discovery.core_code_dictionaries[0].options[0].code, "AHo");

    let filters_for = |code: &str| {
        let mut input =
            FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
        input.campuses = vec![CampusCode::try_from("NB").expect("NB")];
        input.core.codes = vec![FilterTokenV1::try_from(code).expect("core token")];
        FilterRequestV1::new(
            bcsp_contracts::NormalizedFilterValuesV1::try_new(input).expect("normalized filters"),
        )
    };
    // Whatever case the page sends, the canonical request is uppercase and
    // must validate and match against the mixed-case stored code.
    for requested in ["AHo", "AHO", "aho"] {
        let filters = filters_for(requested);
        let validation: DynamicFilterValidationResponseV3 = post(
            &routes,
            PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
            DynamicFilterValidationRequestV3::new(filters.clone()),
        );
        assert!(
            validation.invalid_values.is_empty(),
            "{requested}: {:?}",
            validation.invalid_values
        );
        let courses: CourseQueryResponseV1 = post(
            &routes,
            PRODUCT_COURSE_SEARCH_PATH,
            CourseQueryRequestV1 {
                filters: filters.clone(),
                page: PageRequestV1::default(),
                sort: CourseSortV1::default(),
            },
        );
        assert_eq!(courses.page.total, 1, "{requested}");
        let sections: SectionQueryResponseV1 = post(
            &routes,
            PRODUCT_SECTION_SEARCH_PATH,
            SectionQueryRequestV1 {
                filters,
                page: PageRequestV1::default(),
                sort: SectionSortV1::default(),
            },
        );
        assert_eq!(sections.page.total, 1, "{requested}");
    }

    // A code the target does not carry stays invalid in every case.
    let validation: DynamicFilterValidationResponseV3 = post(
        &routes,
        PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
        DynamicFilterValidationRequestV3::new(filters_for("AHp")),
    );
    assert_eq!(
        validation
            .invalid_values
            .iter()
            .map(|invalid| (invalid.field, invalid.value.as_str()))
            .collect::<Vec<_>>(),
        vec![(FilterFieldId::CourseCoreCode, "AHP")]
    );
}

#[test]
fn unknown_target_scoped_core_code_returns_the_existing_invalid_option_error() {
    let fixture = fixture();
    let mut input =
        FilterValuesInputV1::for_term(TermId::try_from("72026").expect("synthetic term"));
    input.core.codes = vec![FilterTokenV1::try_from("NOT_A_REAL_CORE").expect("core token")];
    let request = CourseQueryRequestV1 {
        filters: FilterRequestV1::new(
            bcsp_contracts::NormalizedFilterValuesV1::try_new(input).expect("filters"),
        ),
        page: PageRequestV1::default(),
        sort: CourseSortV1::default(),
    };
    let body = serde_json::to_vec(&HttpRequestEnvelope::new(request)).expect("request envelope");

    let response = fixture.routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        PRODUCT_COURSE_SEARCH_PATH,
        None,
        body,
    ));

    assert_eq!(response.status(), 400);
    let error: ApiErrorEnvelope = serde_json::from_slice(response.body()).expect("error envelope");
    assert_eq!(error.error().code(), ApiErrorCode::InvalidFilterOption);
}

#[test]
fn scoped_service_status_renews_target_demand_without_an_apply_endpoint() {
    let fixture = fixture();
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    let response = routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        PRODUCT_SERVICE_STATUS_PATH,
        Some("activeTerm=72026&activeCampus=NB".to_owned()),
        Vec::new(),
    ));

    assert_eq!(response.status(), 200);
    let status = serde_json::from_slice::<HttpSuccessEnvelope<ServiceStatusV2>>(response.body())
        .expect("status envelope")
        .into_data();
    assert_eq!(status.term_window.current_term.as_str(), "72026");
    assert_eq!(
        demand.snapshot().expect("demand snapshot"),
        vec![TermCampusKey::try_new("72026", "NB").expect("scoped target")]
    );
}

#[test]
fn scoped_service_status_rejects_non_product_and_online_alias_campuses() {
    let fixture = fixture();
    for campus in ["NWK", "CAM", "ONLINE_NB"] {
        let response = fixture.routes.handle(ExtensionRequest::new(
            RequestMethod::Get,
            PRODUCT_SERVICE_STATUS_PATH,
            Some(format!("activeTerm=72026&activeCampus={campus}")),
            Vec::new(),
        ));
        assert_eq!(
            response.status(),
            400,
            "{campus} must not enter product scope"
        );
        let error: ApiErrorEnvelope =
            serde_json::from_slice(response.body()).expect("error envelope");
        assert_eq!(error.error().code(), ApiErrorCode::InvalidFilter);
    }
}

// ST-01
#[test]
fn scoped_service_status_rejects_malformed_scope_queries_before_taking_the_storage_lock() {
    let fixture = fixture();
    let demand = TargetRefreshDemand::default();
    let storage = Arc::clone(&fixture.storage);
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    for query in [
        "activeTerm=72026",
        "activeCampus=NB",
        "activeTerm=72026&activeTerm=72026&activeCampus=NB",
        "activeTerm=72026&activeCampus=NB&x=1",
        "activeTerm=72026&activeCampus",
        "activeTerm=&activeCampus=NB",
        "activeTerm=72026&activeCampus=",
        "activeTerm=72026&activeCampus=N%42",
        "activeTerm=72026&activeCampus=N+B",
        "activeTerm=72026&activeCampus=nb",
    ] {
        assert_api_error(
            &scoped_status(&routes, query),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            query,
        );
        assert!(
            demand_targets(&demand).is_empty(),
            "{query} registered demand"
        );
    }

    // Empty pairs are skipped: these queries are the unscoped request.
    for query in ["", "&&"] {
        let case = format!("query {query:?}");
        let status: ServiceStatusV2 = success_data(&scoped_status(&routes, query), &case);
        assert_eq!(status.contract_version, 2, "{case}");
        assert!(
            demand_targets(&demand).is_empty(),
            "{case} registered demand"
        );
    }
    let status: ServiceStatusV2 = success_data(
        &scoped_status(&routes, "activeTerm=72026&activeCampus=NB&"),
        "scope with a trailing separator",
    );
    assert_eq!(status.contract_version, 2);
    assert_eq!(demand_targets(&demand), vec![target_key("72026", "NB")]);

    // Parsing precedes the lock: a malformed scope stays 400 when the lock is
    // poisoned instead of reaching the V1 storage fallback.
    poison_storage(&storage);
    assert_api_error(
        &scoped_status(&routes, "activeTerm=72026"),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "malformed scope behind a poisoned storage lock",
    );
    assert_eq!(demand_targets(&demand), vec![target_key("72026", "NB")]);
}

#[test]
fn ready_target_in_retry_wait_remains_queryable_from_its_last_complete_snapshot() {
    let fixture = fixture();
    let registry = Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Public));
    registry.publish_target_activity(TargetWorkActivity {
        target: fixture.target.clone(),
        work_state: ServiceWorkStateV2::RetryWait,
        stage: Some(ServiceOperationStageV2::OpenFetch),
        started_at: None,
        next_retry_at: Some(
            OffsetDateTime::from_unix_timestamp(WINDOW_NOW_UNIX + 30).expect("retry timestamp"),
        ),
        error: Some(ServiceTargetErrorV2 {
            code: "OPEN_UPSTREAM_TRANSPORT".to_owned(),
            http_status: Some(503),
            content_type: Some("application/json".to_owned()),
            content_encoding: None,
            decoded_bytes: None,
            error_class: Some("TRANSIENT".to_owned()),
            error_chain: Some("upstream unavailable".to_owned()),
            trace_id: Some(trace(12)),
        }),
    });
    let routes = fixture.routes.with_service_status(registry);

    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    let target = status
        .targets
        .iter()
        .find(|target| target.target == fixture.target)
        .expect("target status");
    assert_eq!(
        target.snapshot_availability,
        ServiceSnapshotAvailabilityV2::Ready
    );
    assert_eq!(target.work_state, ServiceWorkStateV2::RetryWait);
    assert!(target.usable);
    assert!(target.error.is_some());

    let courses: CourseQueryResponseV1 = post(
        &routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: search_filters(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        },
    );
    assert_eq!(courses.page.total, 1);
}

#[test]
fn online_aliases_are_excluded_from_discovery_status_and_implicit_search_scope() {
    let fixture = fixture();
    publish_discovery_campuses_with_suffix(
        &mut fixture.storage.lock().expect("storage lock"),
        &[
            ("NB", "New Brunswick"),
            ("ONLINE_NB", "New Brunswick Online"),
            ("ONLINE_NK", "Newark Online"),
            ("ONLINE_CM", "Camden Online"),
        ],
        13,
    );

    let discovery: CatalogDiscoveryResponseV1 = post(
        &fixture.routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(discovery.targets.len(), 1);
    assert_eq!(discovery.targets[0].key, fixture.target);
    let status: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(status.targets.len(), 9);
    assert!(
        status
            .targets
            .iter()
            .all(|target| { matches!(target.target.campus().as_str(), "NB" | "NK" | "CM") })
    );
    assert!(
        status
            .targets
            .iter()
            .any(|target| target.target == fixture.target)
    );

    let courses: CourseQueryResponseV1 = post(
        &fixture.routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: search_filters(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        },
    );
    assert_eq!(courses.page.total, 1);
}

#[test]
fn open_runtime_registry_is_target_scoped_and_missing_targets_are_neutral() {
    let registry = OpenRuntimeSnapshotRegistry::default();
    let first = TermCampusKey::try_new("72026", "NB").expect("first target");
    let second = TermCampusKey::try_new("72026", "NWK").expect("second target");
    registry
        .replace(
            first.clone(),
            OpenRuntimeSnapshot {
                active_watch_count: 7,
                ..OpenRuntimeSnapshot::default()
            },
        )
        .expect("replace snapshot");
    assert_eq!(registry.snapshot(&first).unwrap().active_watch_count, 7);
    assert_eq!(
        registry.snapshot(&second).unwrap(),
        OpenRuntimeSnapshot::default()
    );
    assert_eq!(
        registry.remove(&first).unwrap().unwrap().active_watch_count,
        7
    );
    assert_eq!(
        registry.snapshot(&first).unwrap(),
        OpenRuntimeSnapshot::default()
    );
}

// ST-02
#[test]
fn scoped_service_status_serves_the_unscoped_payload_and_only_adds_demand() {
    let fixture = fixture();
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    let unscoped = routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        PRODUCT_SERVICE_STATUS_PATH,
        None,
        Vec::new(),
    ));
    assert_eq!(
        unscoped.status(),
        200,
        "{}",
        String::from_utf8_lossy(unscoped.body())
    );
    assert!(demand_targets(&demand).is_empty());
    let scoped = scoped_status(&routes, "activeTerm=72026&activeCampus=NB");
    assert_eq!(
        scoped.status(),
        200,
        "{}",
        String::from_utf8_lossy(scoped.body())
    );
    assert_eq!(demand_targets(&demand), vec![fixture.target.clone()]);

    let unscoped: serde_json::Value =
        serde_json::from_slice(unscoped.body()).expect("unscoped status body");
    let scoped: serde_json::Value =
        serde_json::from_slice(scoped.body()).expect("scoped status body");
    assert_eq!(unscoped["data"]["contractVersion"], 2);
    assert_eq!(scoped, unscoped);
}

// ST-03
#[test]
fn scoped_service_status_registers_demand_only_after_every_requested_campus_passes() {
    let fixture = fixture();
    publish_discovery_campuses_with_suffix(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("NB", "New Brunswick"), ("NK", "Newark")],
        9,
    );
    let new_brunswick = target_key("72026", "NB");
    let newark = target_key("72026", "NK");

    for (query, registered) in [
        (
            "activeTerm=72026&activeCampus=NB",
            Some(vec![new_brunswick.clone()]),
        ),
        // Discovered without a Catalog: valid, registered, not usable.
        (
            "activeTerm=72026&activeCampus=NK",
            Some(vec![newark.clone()]),
        ),
        // Inside the public window but neither discovered nor ready.
        ("activeTerm=92026&activeCampus=NB", None),
        // Outside the public window.
        ("activeTerm=12026&activeCampus=NB", None),
        // One undiscovered, unready Campus rejects the whole scope.
        ("activeTerm=72026&activeCampus=NB&activeCampus=CM", None),
        (
            "activeTerm=72026&activeCampus=NB&activeCampus=NB",
            Some(vec![new_brunswick.clone()]),
        ),
    ] {
        let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
        let response = scoped_status(&routes, query);
        match registered {
            Some(registered) => {
                let status: ServiceStatusV2 = success_data(&response, query);
                assert_eq!(demand_targets(&demand), registered, "{query}");
                for target in &registered {
                    let state = status
                        .targets
                        .iter()
                        .find(|state| &state.target == target)
                        .unwrap_or_else(|| panic!("{query}: {target:?} status"));
                    assert_eq!(state.usable, *target == new_brunswick, "{query}");
                }
            }
            None => {
                assert_api_error(&response, 400, ApiErrorCode::InvalidFilter, &[], query);
                assert!(demand_targets(&demand).is_empty(), "{query}");
            }
        }
    }
}

#[test]
fn scoped_status_registers_the_third_term_without_manual_pull_across_rollover() {
    let fixture = fixture();
    publish_discovery_targets(
        &mut fixture.storage.lock().unwrap(),
        &[("02027", true), ("12027", true)],
        &[("02027", "NB", true), ("12027", "NB", true)],
        9,
    );
    let winter = target_key("02027", "NB");
    let spring = target_key("12027", "NB");
    let september = time::macros::datetime!(2026-09-15 12:00 UTC);
    for runtime in [ServiceRuntimeV1::Public, ServiceRuntimeV1::Local] {
        let (routes, demand) = routes_with_demand(&fixture.storage, runtime);
        assert_api_error(
            &scoped_status(&routes, &scope_query(&spring)),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            "Spring 2027 is outside the July window",
        );
        assert!(demand_targets(&demand).is_empty());

        for (now, third) in [(window_now(), &winter), (september, &spring)] {
            let (routes, demand) = routes_with_demand_at(&fixture.storage, now, runtime);
            let status: ServiceStatusV2 = success_data(
                &scoped_status(&routes, &scope_query(third)),
                "scoped status for the third term",
            );
            assert_eq!(&status.automatic_term_summaries[2].term, third.term());
            assert_eq!(demand_targets(&demand), std::slice::from_ref(third));
            assert!(demand.manual_terms_snapshot().unwrap().is_empty());
        }
    }
}

// ST-03
#[test]
fn scoped_routes_reject_a_selectable_target_outside_the_public_window_even_when_ready() {
    let fixture = fixture();
    let spring = target_key("12026", "NB");
    publish_discovery_targets(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("12026", true), ("72026", true), ("92026", true)],
        &[("12026", "NB", true), ("72026", "NB", true)],
        9,
    );
    assert!(
        selectable_targets(&fixture.storage).contains(&spring),
        "12026/NB must be selectable, so only the window check can reject it"
    );
    let assert_rejected = |state: &str| {
        for route in SCOPED_ROUTES {
            let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
            let case = format!("{state}: {route:?} for 12026/NB");
            assert_api_error(
                &scoped_route(&routes, route, &spring),
                400,
                ApiErrorCode::InvalidFilter,
                &[],
                &case,
            );
            assert!(demand_targets(&demand).is_empty(), "{case}");
        }
    };

    assert_rejected("selectable 12026/NB without a Catalog");
    publish_ready_target(&fixture.storage, &spring, 23);
    assert!(complete_snapshot_ready(&fixture.storage, &spring));
    assert_rejected("selectable and ready 12026/NB");
}

// ST-04
#[test]
fn ready_undiscovered_target_passes_validation_without_loading_its_published_catalog() {
    let fixture = fixture();
    let database = fixture_database(&fixture);
    let fall_new_brunswick = target_key("92026", "NB");
    let fall_newark = target_key("92026", "NK");
    // Ready, but the fixture discovery lists no 92026 target.
    publish_ready_target(&fixture.storage, &fall_new_brunswick, 20);

    let assert_ready_target_is_served = |state: &str| {
        for route in SCOPED_ROUTES {
            let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
            let case = format!("{state}: {route:?} for 92026/NB");
            assert_scoped_success(
                &scoped_route(&routes, route, &fall_new_brunswick),
                route,
                &fall_new_brunswick,
                &case,
            );
            assert_eq!(
                demand_targets(&demand),
                vec![fall_new_brunswick.clone()],
                "{case}"
            );
        }
    };
    assert_ready_target_is_served("undiscovered ready target");
    for route in [ScopedRoute::R1, ScopedRoute::R2] {
        let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
        let case = format!("{route:?} for undiscovered unready 92026/NK");
        assert_api_error(
            &scoped_route(&routes, route, &fall_newark),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            &case,
        );
        assert!(demand_targets(&demand).is_empty(), "{case}");
    }

    // The forged hash fails the Catalog reader, yet the routes still answer:
    // catalog_discovery loads the published Catalog snapshot only for
    // selector targets, and the other reads of this target (version
    // pointers, status rows, the serving Section list) do not recompute the
    // semantic hash.
    tamper(
        &database,
        &format!(
            "UPDATE catalog_targets SET accepted_semantic_hash = '{FORGED_SEMANTIC_HASH}' \
             WHERE target_id = '92026/NB'"
        ),
    );
    assert!(matches!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .published_catalog_snapshot(&fall_new_brunswick),
        Err(StorageError::InvalidStoredProjection {
            field: "accepted_semantic_hash",
            ..
        })
    ));
    assert_ready_target_is_served("undiscovered ready target with a forged Catalog hash");
}

// ST-05
#[test]
fn discovered_but_unselectable_targets_are_rejected_like_undiscovered_targets() {
    let fixture = fixture();
    let disabled_target = target_key("72026", "NK");
    let unpublished_term_target = target_key("92026", "NB");
    {
        let mut storage = fixture.storage.lock().expect("storage lock");
        publish_discovery_targets(
            &mut storage,
            &[("72026", true), ("92026", false)],
            &[
                ("72026", "NB", true),
                ("72026", "NK", false),
                ("92026", "NB", true),
            ],
            9,
        );
        let discovered = storage.discovered_targets().expect("discovered targets");
        assert!(discovered.contains(&disabled_target));
        assert!(discovered.contains(&unpublished_term_target));
    }
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    for target in [&disabled_target, &unpublished_term_target] {
        for route in [ScopedRoute::R1, ScopedRoute::R2] {
            assert_api_error(
                &scoped_route(&routes, route, target),
                400,
                ApiErrorCode::InvalidFilter,
                &[],
                &format!("{route:?} for unselectable {target:?}"),
            );
        }
    }
    assert!(demand_targets(&demand).is_empty());
}

// ST-06
#[test]
fn open_status_routes_reject_invalid_targets_sections_and_envelopes() {
    let fixture = fixture();
    let demand = TargetRefreshDemand::default();
    let batch = OpenBatchKey::from(fixture.target.clone());
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    // Non-product Campuses and a term outside the public window.
    for target in [
        target_key("72026", "NWK"),
        target_key("72026", "ONLINE_NB"),
        target_key("12026", "NB"),
    ] {
        for route in OPEN_ROUTES {
            assert_api_error(
                &scoped_route(&routes, route, &target),
                400,
                ApiErrorCode::InvalidFilter,
                &[],
                &format!("{route:?} for {target:?}"),
            );
        }
    }
    assert!(demand_targets(&demand).is_empty());

    let missing = SectionKey::try_new("72026", "NB", "99999").expect("missing Section");
    assert_api_error(
        &open_request(
            &routes,
            PRODUCT_OPEN_SECTION_STATUS_PATH,
            OpenSectionStatusRequestV1::new(missing.clone()),
        ),
        404,
        ApiErrorCode::SectionNotFound,
        &[],
        "R4 for a missing Section",
    );
    let only_missing: OpenBatchStatusV1 = success_data(
        &open_request(
            &routes,
            PRODUCT_OPEN_BATCH_STATUS_PATH,
            OpenBatchStatusRequestV1::new(batch.clone(), vec![missing]),
        ),
        "R3 naming only a missing Section",
    );
    assert!(only_missing.sections.is_empty());

    // One Section more than the contract allows.
    let oversized = (0..=MAX_OPEN_BATCH_STATUS_SECTIONS)
        .map(|offset| {
            SectionKey::try_new("72026", "NB", &format!("{:05}", 20_000 + offset))
                .expect("synthetic Section")
        })
        .collect::<Vec<_>>();
    for (case, section_keys) in [
        ("R3 without Sections", Vec::new()),
        (
            "R3 with a duplicate Section",
            vec![fixture.section.clone(), fixture.section.clone()],
        ),
        (
            "R3 with another target's Section",
            vec![
                fixture.section.clone(),
                SectionKey::try_new("72026", "NK", "10001").expect("Newark Section"),
            ],
        ),
        ("R3 with one Section above the limit", oversized),
    ] {
        assert_api_error(
            &open_request(
                &routes,
                PRODUCT_OPEN_BATCH_STATUS_PATH,
                OpenBatchStatusRequestV1::new(batch.clone(), section_keys),
            ),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            case,
        );
    }

    let bare = routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        PRODUCT_OPEN_STATUS_PATH,
        None,
        serde_json::to_vec(&OpenStatusRequestV1::new(batch)).expect("bare request"),
    ));
    assert_api_error(
        &bare,
        400,
        ApiErrorCode::MalformedRequest,
        &[],
        "R2 without the HTTP envelope",
    );
}

// ST-06
#[test]
fn open_status_routes_reject_a_selectable_non_product_campus_target_even_when_ready() {
    let fixture = fixture();
    let online = target_key("72026", "ONLINE_NB");
    publish_discovery_targets(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("72026", true), ("92026", true)],
        &[("72026", "NB", true), ("72026", "ONLINE_NB", true)],
        9,
    );
    assert!(
        selectable_targets(&fixture.storage).contains(&online),
        "72026/ONLINE_NB must be selectable, so only the product Campus check can reject it"
    );
    let assert_rejected = |state: &str| {
        for route in OPEN_ROUTES {
            let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
            let case = format!("{state}: {route:?} for 72026/ONLINE_NB");
            assert_api_error(
                &scoped_route(&routes, route, &online),
                400,
                ApiErrorCode::InvalidFilter,
                &[],
                &case,
            );
            assert!(demand_targets(&demand).is_empty(), "{case}");
        }
    };

    assert_rejected("selectable 72026/ONLINE_NB without a Catalog");
    publish_ready_target(&fixture.storage, &online, 26);
    assert!(complete_snapshot_ready(&fixture.storage, &online));
    assert_rejected("selectable and ready 72026/ONLINE_NB");
}

// ST-07
#[test]
fn open_status_routes_register_demand_before_reporting_a_discovered_unready_target() {
    let fixture = fixture();
    publish_discovery_campuses_with_suffix(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("NB", "New Brunswick"), ("NK", "Newark")],
        9,
    );
    let newark = target_key("72026", "NK");
    let not_ready = [ApiErrorDetail::TargetNotReady {
        target: newark.clone(),
    }];
    let assert_not_ready = |state: &str| {
        for route in OPEN_ROUTES {
            let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
            let case = format!("{state}: {route:?}");
            assert_api_error(
                &scoped_route(&routes, route, &newark),
                503,
                ApiErrorCode::SearchDataNotReady,
                &not_ready,
                &case,
            );
            assert_eq!(demand_targets(&demand), vec![newark.clone()], "{case}");
        }
    };

    assert_not_ready("Newark without a Catalog");
    publish_catalog_subject(
        &mut fixture.storage.lock().expect("storage lock"),
        &newark,
        "198",
        "Computer Science",
        7,
        STARTED,
        COMPLETED,
    );
    assert_not_ready("Newark Catalog without Open");
}

/// A statement that makes the published discovery unreadable.
const UNREADABLE_DISCOVERY_SQL: &str =
    "UPDATE catalog_discovery_source_versions SET source_identity = 'ATTACK'";

fn assert_unscoped_status_reports_the_uncovered_term_calendar(routes: &Routes) {
    let unscoped: ServiceStatusV1 = get(routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(unscoped.contract_version, 1);
    assert_eq!(unscoped.issues.len(), 1);
    assert_eq!(
        unscoped.issues[0].component,
        ServiceIssueComponentV1::Scheduler
    );
    assert_eq!(unscoped.issues[0].code, "TERM_CALENDAR_UNAVAILABLE");
}

// ST-09
#[test]
fn scoped_routes_reject_targets_when_the_term_calendar_does_not_cover_the_clock() {
    let fixture = fixture();
    let (routes, demand) = routes_with_demand_at(
        &fixture.storage,
        uncovered_calendar_now(),
        ServiceRuntimeV1::Public,
    );

    assert_api_error(
        &scoped_route(&routes, ScopedRoute::R1, &fixture.target),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "R1 outside the term calendar",
    );
    assert!(demand_targets(&demand).is_empty());
    assert_unscoped_status_reports_the_uncovered_term_calendar(&routes);
    assert_api_error(
        &scoped_route(&routes, ScopedRoute::R2, &fixture.target),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "R2 outside the term calendar",
    );
    assert!(demand_targets(&demand).is_empty());
}

// ST-09
#[test]
fn uncovered_term_calendar_rejects_scoped_routes_before_unreadable_discovery_is_read() {
    let fixture = fixture();
    tamper(&fixture_database(&fixture), UNREADABLE_DISCOVERY_SQL);
    // Control: on a covered day the unreadable discovery answers 503.
    let (covered, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
    for route in SCOPED_ROUTES {
        assert_api_error(
            &scoped_route(&covered, route, &fixture.target),
            503,
            ApiErrorCode::UpstreamUnavailable,
            &[],
            &format!("{route:?} with unreadable discovery on a covered day"),
        );
    }
    assert!(demand_targets(&demand).is_empty());

    // The window is computed first, so the uncovered day answers 400.
    let (routes, demand) = routes_with_demand_at(
        &fixture.storage,
        uncovered_calendar_now(),
        ServiceRuntimeV1::Public,
    );
    for route in SCOPED_ROUTES {
        assert_api_error(
            &scoped_route(&routes, route, &fixture.target),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            &format!("{route:?} with unreadable discovery outside the term calendar"),
        );
    }
    assert!(demand_targets(&demand).is_empty());
    assert_unscoped_status_reports_the_uncovered_term_calendar(&routes);
}

// ST-09 (with the phase counts of ST-21)
#[test]
fn uncovered_term_calendar_rejects_scoped_routes_without_loading_discovery() {
    let fixture = fixture();
    let (routes, demand) = routes_with_demand_at(
        &fixture.storage,
        uncovered_calendar_now(),
        ServiceRuntimeV1::Public,
    );
    for route in SCOPED_ROUTES {
        let phases = performance_phases(|| {
            assert_api_error(
                &scoped_route(&routes, route, &fixture.target),
                400,
                ApiErrorCode::InvalidFilter,
                &[],
                &format!("{route:?} outside the term calendar"),
            );
        });
        // The storage lock wait is recorded, so the zeros are observations.
        assert!(!phases.is_empty(), "{route:?} recorded no phase");
        assert_eq!(
            catalog_discovery_phase_counts(&phases),
            [0, 0, 0, 0],
            "{route:?}: {phases:?}"
        );
    }
    assert!(demand_targets(&demand).is_empty());
}

/// ST-10: discovery that `sql` makes unreadable or unprojectable fails R1 to
/// R4, and R2 outside the window, with 503; the unscoped status falls back to
/// V1 with `component` and `code`.
fn assert_discovery_failure_answers_503(
    sql: &str,
    component: ServiceIssueComponentV1,
    code: &str,
    case: &str,
) {
    let fixture = fixture();
    tamper(&fixture_database(&fixture), sql);
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    for route in SCOPED_ROUTES {
        assert_api_error(
            &scoped_route(&routes, route, &fixture.target),
            503,
            ApiErrorCode::UpstreamUnavailable,
            &[],
            &format!("{case}: {route:?}"),
        );
    }
    // The failure precedes the per-target window check.
    assert_api_error(
        &scoped_route(&routes, ScopedRoute::R2, &target_key("12026", "NB")),
        503,
        ApiErrorCode::UpstreamUnavailable,
        &[],
        &format!("{case}: R2 outside the public window"),
    );
    assert!(demand_targets(&demand).is_empty(), "{case}");
    let unscoped: ServiceStatusV1 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(unscoped.contract_version, 1, "{case}");
    assert_eq!(unscoped.issues.len(), 1, "{case}");
    assert_eq!(unscoped.issues[0].component, component, "{case}");
    assert_eq!(unscoped.issues[0].code, code, "{case}");
}

// ST-10
#[test]
fn scoped_routes_answer_503_when_discovery_cannot_be_read() {
    assert_discovery_failure_answers_503(
        UNREADABLE_DISCOVERY_SQL,
        ServiceIssueComponentV1::Storage,
        "SERVICE_STATUS_STORAGE_UNAVAILABLE",
        "discovery storage read",
    );
}

// ST-10
#[test]
fn scoped_routes_answer_503_when_the_discovery_selector_cannot_be_projected() {
    assert_discovery_failure_answers_503(
        "UPDATE catalog_campuses \
         SET canonical_facts_json = json_set(canonical_facts_json, '$.schema', 'forged-v0') \
         WHERE term_id = '72026' AND campus_code = 'NB'",
        ServiceIssueComponentV1::Discovery,
        "DISCOVERY_STATUS_PROJECTION_FAILED",
        "selector projection",
    );
}

// ST-11
#[test]
fn scoped_routes_serve_open_rows_when_the_requested_catalog_hash_is_forged() {
    let fixture = fixture();
    tamper(
        &fixture_database(&fixture),
        &format!(
            "UPDATE catalog_targets SET accepted_semantic_hash = '{FORGED_SEMANTIC_HASH}' \
             WHERE target_id = '72026/NB'"
        ),
    );
    assert!(matches!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .published_catalog_snapshot(&fixture.target),
        Err(StorageError::InvalidStoredProjection {
            field: "accepted_semantic_hash",
            ..
        })
    ));
    let mut routes = fixture.routes;

    for route in SCOPED_ROUTES {
        let demand = TargetRefreshDemand::default();
        routes = routes.with_target_refresh_demand(demand.clone());
        assert_scoped_success(
            &scoped_route(&routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{route:?} with a forged Catalog hash"),
        );
        assert_eq!(
            demand_targets(&demand),
            std::slice::from_ref(&fixture.target)
        );
    }
    let unscoped: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert!(
        unscoped
            .targets
            .iter()
            .find(|state| state.target == fixture.target)
            .expect("72026/NB status")
            .usable
    );
    // The prepared generation was built before the tampering.
    let courses: CourseQueryResponseV1 = post(
        &routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: search_filters(),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        },
    );
    assert_eq!(courses.page.total, 1);
}

/// ST-12: Section rows that `sql` makes disagree with the publication of the
/// requested 72026/NB fail the Catalog reader with an error `reader_error`
/// accepts. The Open projection also checks those rows.
fn assert_requested_section_rows_mismatch_fails_open_routes(
    sql: &str,
    reader_error: fn(&StorageError) -> bool,
    case: &str,
) {
    let fixture = fixture();
    tamper(&fixture_database(&fixture), sql);
    let error = fixture
        .storage
        .lock()
        .expect("storage lock")
        .published_catalog_snapshot(&fixture.target)
        .expect_err("the Catalog reader rejects the rows");
    assert!(reader_error(&error), "{case}: {error:?}");
    let mut routes = fixture.routes;

    for route in SCOPED_ROUTES {
        let demand = TargetRefreshDemand::default();
        routes = routes.with_target_refresh_demand(demand.clone());
        let response = scoped_route(&routes, route, &fixture.target);
        let context = format!("{case}: {route:?}");
        match route {
            ScopedRoute::R1 => assert_scoped_success(&response, route, &fixture.target, &context),
            _ => assert_api_error(
                &response,
                503,
                ApiErrorCode::UpstreamUnavailable,
                &[],
                &context,
            ),
        }
        assert_eq!(
            demand_targets(&demand),
            std::slice::from_ref(&fixture.target),
            "{context}"
        );
    }
    let unscoped: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert!(
        unscoped
            .targets
            .iter()
            .find(|state| state.target == fixture.target)
            .expect("72026/NB status")
            .usable,
        "{case}"
    );
}

// ST-12
#[test]
fn requested_section_count_above_its_rows_fails_only_open_routes() {
    assert_requested_section_rows_mismatch_fails_open_routes(
        "UPDATE catalog_targets SET section_count = section_count + 1 \
         WHERE target_id = '72026/NB'",
        |error| {
            matches!(
                error,
                StorageError::InvalidStoredProjection {
                    table: "catalog_targets",
                    field: "entity counts",
                    ..
                }
            )
        },
        "section_count one above the rows",
    );
}

// ST-12
#[test]
fn requested_section_rows_on_another_version_fail_only_open_routes() {
    assert_requested_section_rows_mismatch_fails_open_routes(
        "UPDATE catalog_sections SET content_version = 2 WHERE target_id = '72026/NB'",
        |error| {
            matches!(
                error,
                StorageError::InconsistentPublishedVersion {
                    entity_kind: "section"
                }
            )
        },
        "Section rows on another content version",
    );
}

// ST-13
#[test]
fn scoped_routes_serve_a_requested_catalog_that_fails_only_the_full_projection() {
    let fixture = fixture();
    // The canonical facts keep subject 198; the semantic hash does not cover
    // the stored column, so only the full discovery projection notices.
    tamper(
        &fixture_database(&fixture),
        "UPDATE catalog_course_variants SET subject_code = '640' WHERE target_id = '72026/NB'",
    );
    assert!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .published_catalog_snapshot(&fixture.target)
            .expect("the Catalog reader accepts the rows")
            .is_some()
    );
    let mut routes = fixture.routes;

    for route in SCOPED_ROUTES {
        let demand = TargetRefreshDemand::default();
        routes = routes.with_target_refresh_demand(demand.clone());
        assert_scoped_success(
            &scoped_route(&routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{route:?} with a stored subject code outside the canonical facts"),
        );
        assert_eq!(
            demand_targets(&demand),
            std::slice::from_ref(&fixture.target)
        );
    }
    let unscoped: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(unscoped.contract_version, 2);
}

/// ST-14 and ST-16: Newark joins discovery with its own published Catalog.
fn publish_unrequested_newark_catalog(fixture: &Fixture) {
    let mut storage = fixture.storage.lock().expect("storage lock");
    publish_discovery_campuses_with_suffix(
        &mut storage,
        &[("NB", "New Brunswick"), ("NK", "Newark")],
        9,
    );
    publish_catalog_subject(
        &mut storage,
        &target_key("72026", "NK"),
        "198",
        "Computer Science",
        7,
        STARTED,
        COMPLETED,
    );
}

fn forge_catalog_hash(database: &Path, target: &TermCampusKey) {
    tamper(
        database,
        &format!(
            "UPDATE catalog_targets SET accepted_semantic_hash = '{FORGED_SEMANTIC_HASH}' \
             WHERE target_id = '{}/{}'",
            target.term().as_str(),
            target.campus().as_str()
        ),
    );
}

/// ST-14 and ST-16: forges the semantic hash of the unrequested Newark
/// Catalog, which the Catalog reader then rejects.
fn forge_newark_catalog_hash(fixture: &Fixture) {
    let newark = target_key("72026", "NK");
    forge_catalog_hash(&fixture_database(fixture), &newark);
    assert!(matches!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .published_catalog_snapshot(&newark),
        Err(StorageError::InvalidStoredProjection {
            field: "accepted_semantic_hash",
            ..
        })
    ));
}

/// ST-14 and ST-16: changes the stored subject code of the unrequested
/// Newark Catalog. The canonical facts keep subject 198 and the semantic hash
/// does not cover the column, so the Catalog reader still accepts the rows
/// and only the full discovery projection rejects them.
fn change_newark_subject_code(fixture: &Fixture) {
    tamper(
        &fixture_database(fixture),
        "UPDATE catalog_course_variants SET subject_code = '640' WHERE target_id = '72026/NK'",
    );
    assert!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .published_catalog_snapshot(&target_key("72026", "NK"))
            .expect("the Catalog reader accepts the Newark rows")
            .is_some()
    );
}

/// ST-14: the selected New Brunswick campus remains usable after corruption in Newark.
fn assert_scoped_routes_survive_newark_corruption(corrupt: fn(&Fixture), case: &str) {
    let fixture = fixture();
    publish_unrequested_newark_catalog(&fixture);
    assert!(
        selectable_targets(&fixture.storage).contains(&target_key("72026", "NK")),
        "{case}: 72026/NK must be selectable"
    );
    for route in SCOPED_ROUTES {
        assert_scoped_success(
            &scoped_route(&fixture.routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{case}: {route:?} before the Newark Catalog is corrupted"),
        );
    }
    corrupt(&fixture);
    let mut routes = fixture.routes;

    for route in SCOPED_ROUTES {
        let demand = TargetRefreshDemand::default();
        routes = routes.with_target_refresh_demand(demand.clone());
        assert_scoped_success(
            &scoped_route(&routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{case}: {route:?} for 72026/NB"),
        );
        assert_eq!(
            demand_targets(&demand),
            std::slice::from_ref(&fixture.target),
            "{case}"
        );
    }
    let unscoped: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(unscoped.contract_version, 2, "{case}");
}

// ST-14
#[test]
fn scoped_routes_survive_a_forged_hash_in_an_unrequested_selectable_catalog() {
    assert_scoped_routes_survive_newark_corruption(
        forge_newark_catalog_hash,
        "forged Newark Catalog hash",
    );
}

// ST-14
#[test]
fn scoped_routes_survive_a_full_projection_error_in_an_unrequested_catalog() {
    assert_scoped_routes_survive_newark_corruption(
        change_newark_subject_code,
        "Newark subject code outside its canonical facts",
    );
}

/// ST-15: a forged hash outside the requested target leaves its responses intact.
fn assert_scoped_routes_survive_unrequested_catalog_corruption(
    terms: &[(&str, bool)],
    targets: &[(&str, &str, bool)],
    corrupt: &TermCampusKey,
    case: &str,
) {
    let fixture = fixture();
    {
        let mut storage = fixture.storage.lock().expect("storage lock");
        publish_discovery_targets(&mut storage, terms, targets, 9);
        publish_catalog_subject(
            &mut storage,
            corrupt,
            "198",
            "Computer Science",
            7,
            STARTED,
            COMPLETED,
        );
    }
    assert!(
        selectable_targets(&fixture.storage).contains(corrupt),
        "{case}: {corrupt:?} must be selectable"
    );
    for route in [ScopedRoute::R1, ScopedRoute::R2] {
        assert_scoped_success(
            &scoped_route(&fixture.routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{case}: {route:?} before the hash is forged"),
        );
    }
    forge_catalog_hash(&fixture_database(&fixture), corrupt);
    let mut routes = fixture.routes;
    for route in SCOPED_ROUTES {
        let demand = TargetRefreshDemand::default();
        routes = routes.with_target_refresh_demand(demand.clone());
        assert_scoped_success(
            &scoped_route(&routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{case}: {route:?} for 72026/NB"),
        );
        assert_eq!(
            demand_targets(&demand),
            std::slice::from_ref(&fixture.target),
            "{case}"
        );
    }
}

// ST-15
#[test]
fn scoped_routes_survive_out_of_window_catalog_corruption() {
    assert_scoped_routes_survive_unrequested_catalog_corruption(
        &[("12026", true), ("72026", true), ("92026", true)],
        &[("12026", "NB", true), ("72026", "NB", true)],
        &target_key("12026", "NB"),
        "out-of-window term",
    );
}

// ST-15
#[test]
fn scoped_routes_survive_online_alias_catalog_corruption() {
    assert_scoped_routes_survive_unrequested_catalog_corruption(
        &[("72026", true), ("92026", true)],
        &[("72026", "NB", true), ("72026", "ONLINE_NB", true)],
        &target_key("72026", "ONLINE_NB"),
        "online alias Campus",
    );
}

/// ST-16: target rejection is independent of the unrequested Newark Catalog.
fn assert_target_rejection_with_corrupt_catalog(corrupt: fn(&Fixture), case: &str) {
    let fixture = fixture();
    publish_unrequested_newark_catalog(&fixture);
    corrupt(&fixture);
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());

    for (request, response) in [
        (
            "R1 outside the public window",
            scoped_status(&routes, "activeTerm=12026&activeCampus=NB"),
        ),
        (
            "R1 for undiscovered unready 92026/NK",
            scoped_status(&routes, "activeTerm=92026&activeCampus=NK"),
        ),
        (
            "R2 for a non-product Campus",
            scoped_route(&routes, ScopedRoute::R2, &target_key("72026", "NWK")),
        ),
        (
            "R2 outside the public window",
            scoped_route(&routes, ScopedRoute::R2, &target_key("12026", "NB")),
        ),
    ] {
        assert_api_error(
            &response,
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            &format!("{case}: {request}"),
        );
    }
    assert_api_error(
        &scoped_status(&routes, "activeTerm=72026&activeCampus=NWK"),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        &format!("{case}: R1 for a non-product Campus"),
    );
    assert!(demand_targets(&demand).is_empty(), "{case}");
}

// ST-16
#[test]
fn invalid_targets_are_rejected_in_the_presence_of_a_catalog_load_error() {
    assert_target_rejection_with_corrupt_catalog(
        forge_newark_catalog_hash,
        "forged Newark Catalog hash",
    );
}

// ST-16
#[test]
fn invalid_targets_are_rejected_in_the_presence_of_a_full_projection_error() {
    assert_target_rejection_with_corrupt_catalog(
        change_newark_subject_code,
        "Newark subject code outside its canonical facts",
    );
}

/// ST-17: makes the LKG pointer of `target` unreadable and asserts that the
/// readiness read now fails.
fn break_open_lkg_pointer(fixture: &Fixture, target: &TermCampusKey) {
    tamper(
        &fixture_database(fixture),
        &format!(
            "UPDATE open_batch_state SET lkg_attempt_id = 'not-a-trace-id' \
             WHERE target_id = '{}/{}'",
            target.term().as_str(),
            target.campus().as_str()
        ),
    );
    assert!(matches!(
        fixture
            .storage
            .lock()
            .expect("storage lock")
            .complete_target_snapshot_state(target),
        Err(StorageError::InvalidStoredTraceId {
            table: "open_batch_state",
            column: "lkg_attempt_id",
        })
    ));
}

// ST-17
#[test]
fn unreadable_open_lkg_pointer_of_an_undiscovered_target_is_swallowed_by_validation() {
    // Validation consults snapshot readiness only for undiscovered targets
    // and treats a read failure as "not ready".
    let fixture = fixture();
    let fall_new_brunswick = target_key("92026", "NB");
    publish_ready_target(&fixture.storage, &fall_new_brunswick, 20);
    // Before the tampering the readiness fallback admits the target.
    let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
    assert_scoped_success(
        &scoped_route(&routes, ScopedRoute::R1, &fall_new_brunswick),
        ScopedRoute::R1,
        &fall_new_brunswick,
        "R1 for undiscovered ready 92026/NB before the tampering",
    );
    assert_eq!(demand_targets(&demand), vec![fall_new_brunswick.clone()]);

    break_open_lkg_pointer(&fixture, &fall_new_brunswick);
    let demand = TargetRefreshDemand::default();
    let routes = fixture.routes.with_target_refresh_demand(demand.clone());
    for route in [ScopedRoute::R1, ScopedRoute::R2] {
        assert_api_error(
            &scoped_route(&routes, route, &fall_new_brunswick),
            400,
            ApiErrorCode::InvalidFilter,
            &[],
            &format!("{route:?} for undiscovered 92026/NB with an unreadable LKG pointer"),
        );
    }
    assert!(demand_targets(&demand).is_empty());
}

// ST-17
#[test]
fn unreadable_open_lkg_pointer_of_a_discovered_target_is_raised_after_demand_registration() {
    // For a discovered target the same failure surfaces after demand is
    // registered: R1 falls back to V1 and the Open routes answer 503.
    let fixture = fixture();
    break_open_lkg_pointer(&fixture, &fixture.target);
    let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
    let status: ServiceStatusV1 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &fixture.target),
        "R1 for discovered 72026/NB with an unreadable LKG pointer",
    );
    assert_eq!(status.contract_version, 1);
    assert_eq!(status.issues.len(), 1);
    assert_eq!(status.issues[0].code, "SERVICE_STATUS_STORAGE_UNAVAILABLE");
    assert_eq!(demand_targets(&demand), vec![fixture.target.clone()]);
    for route in OPEN_ROUTES {
        let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Public);
        let case = format!("{route:?} for discovered 72026/NB with an unreadable LKG pointer");
        assert_api_error(
            &scoped_route(&routes, route, &fixture.target),
            503,
            ApiErrorCode::UpstreamUnavailable,
            &[],
            &case,
        );
        assert_eq!(
            demand_targets(&demand),
            vec![fixture.target.clone()],
            "{case}"
        );
    }
}

// ST-18
#[test]
fn local_manual_term_scope_registers_demand_only_when_requested_or_ready() {
    let fixture = fixture();
    let spring = target_key("12026", "NB");
    publish_discovery_targets(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("12026", true), ("72026", true), ("92026", true)],
        &[("12026", "NB", true), ("72026", "NB", true)],
        9,
    );

    // 12026 is the Local window's offset -1 term: discovered, manual, unready.
    let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Local);
    let status: ServiceStatusV2 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &spring),
        "R1 for an unrequested manual term",
    );
    assert_eq!(status.contract_version, 2);
    assert!(demand_targets(&demand).is_empty());
    assert_api_error(
        &scoped_route(&routes, ScopedRoute::R2, &spring),
        503,
        ApiErrorCode::SearchDataNotReady,
        &[ApiErrorDetail::TargetNotReady {
            target: spring.clone(),
        }],
        "R2 for an unrequested manual term",
    );
    assert!(demand_targets(&demand).is_empty());

    demand
        .request_manual_term(TermId::try_from("12026").expect("manual term"))
        .expect("manual term request");
    let status: ServiceStatusV2 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &spring),
        "R1 for a requested manual term",
    );
    assert_eq!(status.contract_version, 2);
    assert_eq!(demand_targets(&demand), vec![spring.clone()]);

    publish_ready_target(&fixture.storage, &spring, 23);
    let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Local);
    let status: ServiceStatusV2 = success_data(
        &scoped_route(&routes, ScopedRoute::R1, &spring),
        "R1 for a ready target in an unrequested manual term",
    );
    assert_eq!(status.contract_version, 2);
    assert_eq!(demand_targets(&demand), vec![spring.clone()]);

    // The readiness read behind that rule raises its storage failure.
    tamper(
        &fixture_database(&fixture),
        "UPDATE open_batch_state SET lkg_attempt_id = 'not-a-trace-id' \
         WHERE target_id = '12026/NB'",
    );
    let (routes, demand) = routes_with_demand(&fixture.storage, ServiceRuntimeV1::Local);
    assert_api_error(
        &scoped_route(&routes, ScopedRoute::R1, &spring),
        503,
        ApiErrorCode::UpstreamUnavailable,
        &[],
        "R1 for a manual term whose readiness cannot be read",
    );
    assert!(demand_targets(&demand).is_empty());
}

// ST-19
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_routes_answer_while_a_committed_open_publication_blocks_prepared_admission() {
    let fixture = fixture();
    // The worker rebuilds through a second connection to the same file, so
    // holding that connection's mutex parks the rebuild while the routes keep
    // their own operational lock.
    let worker_storage = Arc::new(Mutex::new(
        OperationalStorage::open(fixture_database(&fixture))
            .expect("second operational connection"),
    ));
    let target = fixture.target.clone();
    let routes = Arc::new(
        fixture
            .routes
            .with_prepared_admission_wait(Duration::from_millis(50)),
    );
    let registry = routes.prepared_serving_registry();
    let worker = spawn_prepared_worker(&worker_storage, &routes);
    let demand = worker.demand();
    let barrier = demand
        .begin_open_publication(target.clone())
        .expect("Open publication barrier");
    let held = HeldMutex::hold(worker_storage.clone());
    barrier.commit();
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotRebuilding)
    ));

    for route in SCOPED_ROUTES {
        let request_routes = Arc::clone(&routes);
        let request_target = target.clone();
        let response = tokio::task::spawn_blocking(move || {
            scoped_route(request_routes.as_ref(), route, &request_target)
        })
        .await
        .expect("request task");
        assert_scoped_success(
            &response,
            route,
            &target,
            &format!("{route:?} behind a committed Open publication barrier"),
        );
    }
    assert_eq!(
        registry.snapshot_wait_timeouts(),
        0,
        "R1 to R4 never wait for prepared admission"
    );
    assert!(
        matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ),
        "the barrier still blocks prepared admission after R1 to R4"
    );

    let (response, elapsed) = course_search_response(routes.clone()).await;
    assert_api_error(
        &response,
        503,
        ApiErrorCode::UpstreamUnavailable,
        &[],
        "course search behind a committed Open publication barrier",
    );
    assert!(elapsed >= Duration::from_millis(50), "elapsed {elapsed:?}");
    assert_eq!(registry.snapshot_wait_timeouts(), 1);

    held.release();
    let waiting_registry = registry.clone();
    tokio::task::spawn_blocking(move || waiting_registry.snapshot_within(Duration::from_secs(5)))
        .await
        .expect("waiting task")
        .expect("the worker clears the ticket once it can rebuild");
    worker.shutdown().await;
}

// ST-20
#[test]
fn scoped_and_open_status_requests_take_the_operational_lock_once_or_not_at_all() {
    let fixture = fixture();
    let lock_calls = Arc::new(AtomicUsize::new(0));
    let routes = routes_at(
        CountingStorageAccess {
            storage: Arc::clone(&fixture.storage),
            lock_calls: Arc::clone(&lock_calls),
        },
        window_now(),
        fixed_public_policy(),
        ServiceRuntimeV1::Public,
    );
    // Construction rebuilds the prepared generation through the same access.
    lock_calls.store(0, Ordering::SeqCst);
    let lock_count = || lock_calls.load(Ordering::SeqCst);

    assert_scoped_success(
        &scoped_route(&routes, ScopedRoute::R1, &fixture.target),
        ScopedRoute::R1,
        &fixture.target,
        "R1",
    );
    assert_eq!(lock_count(), 1, "R1");
    let status: ServiceStatusV2 = get(&routes, PRODUCT_SERVICE_STATUS_PATH);
    assert_eq!(status.contract_version, 2);
    assert_eq!(lock_count(), 2, "unscoped status");
    for (taken, route) in (3..).zip(OPEN_ROUTES) {
        assert_scoped_success(
            &scoped_route(&routes, route, &fixture.target),
            route,
            &fixture.target,
            &format!("{route:?}"),
        );
        assert_eq!(lock_count(), taken, "{route:?}");
    }

    assert_api_error(
        &scoped_status(&routes, "activeTerm=72026"),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "R1 scope without a Campus",
    );
    assert_api_error(
        &open_request(
            &routes,
            PRODUCT_OPEN_BATCH_STATUS_PATH,
            OpenBatchStatusRequestV1::new(OpenBatchKey::from(fixture.target.clone()), Vec::new()),
        ),
        400,
        ApiErrorCode::InvalidFilter,
        &[],
        "R3 without Sections",
    );
    assert_eq!(lock_count(), 5, "requests rejected before the lock");
}

// ST-21
#[test]
fn each_scoped_request_projects_the_selector_without_loading_catalogs() {
    let fixture = fixture();
    for route in SCOPED_ROUTES {
        let phases = performance_phases(|| {
            assert_scoped_success(
                &scoped_route(&fixture.routes, route, &fixture.target),
                route,
                &fixture.target,
                &format!("{route:?}"),
            );
        });
        assert_eq!(
            catalog_discovery_phase_counts(&phases),
            [1, 1, 0, 0],
            "{route:?}: {phases:?}"
        );
        assert_eq!(
            phases.get("open_status_projection").copied().unwrap_or(0),
            usize::from(!matches!(route, ScopedRoute::R1)),
            "{route:?}: {phases:?}"
        );
    }
    let phases = performance_phases(|| {
        let status: ServiceStatusV2 = get(&fixture.routes, PRODUCT_SERVICE_STATUS_PATH);
        assert_eq!(status.contract_version, 2);
    });
    // The call's other phases were recorded, so the zeros are observations.
    assert!(!phases.is_empty(), "unscoped status recorded no phase");
    assert_eq!(
        catalog_discovery_phase_counts(&phases),
        [0, 0, 0, 0],
        "unscoped status: {phases:?}"
    );

    // Adding a selectable campus leaves the Catalog read count at zero.
    publish_discovery_campuses_with_suffix(
        &mut fixture.storage.lock().expect("storage lock"),
        &[("NB", "New Brunswick"), ("NK", "Newark")],
        9,
    );
    let phases = performance_phases(|| {
        assert_scoped_success(
            &scoped_route(&fixture.routes, ScopedRoute::R1, &fixture.target),
            ScopedRoute::R1,
            &fixture.target,
            "R1 with two selectable targets",
        );
    });
    assert_eq!(
        catalog_discovery_phase_counts(&phases),
        [1, 1, 0, 0],
        "R1 with two selectable targets: {phases:?}"
    );
}
