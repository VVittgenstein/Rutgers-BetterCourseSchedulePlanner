#[path = "support/term_window_fixture.rs"]
mod term_window_fixture;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use bcsp_application::{
    ExtensionRequest, ExtensionResponse, FixedRefreshPolicyProvider, NoopWatchDispatchSink,
    OfficialRefreshRuntime, PRODUCT_CATALOG_DISCOVERY_PATH, PRODUCT_COURSE_DETAIL_PATH,
    PRODUCT_COURSE_SEARCH_PATH, PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
    PRODUCT_FILTER_OPTIONS_PATH, PRODUCT_SECTION_DETAIL_PATH, PRODUCT_SECTION_SEARCH_PATH,
    PreparedResidencyMetrics, PreparedServingRebuildDemand, PreparedServingRebuildRuntime,
    PreparedServingRegistry, PreparedServingSnapshot, ProductStorageAccess,
    ProductStorageLockError, RefreshPolicy, RequestMethod, RouteExtension, ServiceStatusRegistry,
    SharedProductRoutes, SharedProductStorage, SharedRuntimeContext, SharedWatchSocket,
    TargetRefreshDemand, build_prepared_serving_snapshot, product_target_keys,
    rebuild_prepared_open_from_access, rebuild_prepared_serving_from_access,
};
use bcsp_contracts::{
    ApiErrorCode, ApiErrorEnvelope, CampusCode, CatalogDiscoveryRequestV1,
    CatalogDiscoveryResponseV1, CourseDetailRequestV1, CourseDetailResponseV1, CourseGroupKey,
    CourseQueryRequestV1, CourseQueryResponseV1, CourseSortFieldV1, CourseSortV1,
    DynamicFilterValidationRequestV3, DynamicFilterValidationResponseV3,
    FilterOptionTargetVersionV2, FilterOptionsFieldV2, FilterOptionsRequestV2,
    FilterOptionsResponseV2, FilterRequestV1, FilterValuesInputV1, HttpRequestEnvelope,
    HttpSuccessEnvelope, LiveOpenStateV1, NormalizedFilterValuesV1, PageRequestV1,
    QUERY_CONTRACT_VERSION, SectionDetailRequestV1, SectionDetailResponseV1, SectionKey,
    SectionQueryRequestV1, SectionQueryResponseV1, SectionSortV1, ServiceOperationPhaseV1,
    ServiceRuntimeV1, SortDirectionV1, TermCampusKey, TermId, TraceId,
};
use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
use bcsp_operational_storage::{CourseTextSearchTokens, OperationalStorage, WalCheckpointMode};
use bcsp_watch::WatchStartAdmission;
use serde::{Serialize, de::DeserializeOwned};
use tempfile::TempDir;
use time::OffsetDateTime;

use term_window_fixture::*;

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 512 * MIB;
const WAIT: Duration = Duration::from_secs(10);
type Clock = fn() -> OffsetDateTime;
type Runtime = SharedRuntimeContext<Clock, FixedRefreshPolicyProvider>;
type Routes = SharedProductRoutes<Clock, FixedRefreshPolicyProvider, CountedStorage>;

#[derive(Clone)]
struct CountedStorage {
    db: SharedProductStorage,
    accesses: Arc<AtomicUsize>,
}

impl ProductStorageAccess for CountedStorage {
    type Guard<'a> = std::sync::MutexGuard<'a, OperationalStorage>;

    fn lock_operational(&self) -> Result<Self::Guard<'_>, ProductStorageLockError> {
        self.accesses.fetch_add(1, Ordering::Relaxed);
        REQUEST.with_borrow_mut(|probe| {
            if let Some((cohort, readers)) = probe.as_mut().and_then(|p| p.first_reader.take()) {
                readers.send(cohort).unwrap();
            }
        });
        self.db.lock_operational()
    }
}

fn run_id() -> TraceId {
    "00000000-0000-4000-8000-111111111111".parse().unwrap()
}

fn runtime(mode: ServiceRuntimeV1, clock: Clock) -> Runtime {
    let (audience, interval) = match mode {
        ServiceRuntimeV1::Local => (
            OpenCounterAudience::Local { run_id: run_id() },
            GeneralOpenInterval::local_default(),
        ),
        ServiceRuntimeV1::Public => (OpenCounterAudience::Public, GeneralOpenInterval::public()),
    };
    SharedRuntimeContext::new(
        audience,
        clock,
        FixedRefreshPolicyProvider::new(
            RefreshPolicy::try_new(Duration::from_secs(600), interval).unwrap(),
        ),
    )
}

struct Fixture {
    routes: Routes,
    runtime: Runtime,
    registry: Arc<PreparedServingRegistry>,
    storage: SharedProductStorage,
    // Windows requires all SQLite and WAL handles to close before removing their directory.
    _directory: TempDir,
}

impl Fixture {
    fn new(clock: Clock, seed: impl FnOnce(&mut OperationalStorage)) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut db =
            OperationalStorage::open(directory.path().join("operational.sqlite3")).unwrap();
        seed(&mut db);
        let storage = Arc::new(Mutex::new(db));
        let runtime = runtime(ServiceRuntimeV1::Local, clock);
        let routes = SharedProductRoutes::new_with_service_status(
            CountedStorage {
                db: storage.clone(),
                accesses: Arc::default(),
            },
            runtime.clone(),
            Arc::default(),
            Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Local)),
        );
        let registry = routes.prepared_serving_registry();
        Self {
            routes,
            runtime,
            registry,
            storage,
            _directory: directory,
        }
    }

    fn seeded(terms: &[TermId], notes: usize) -> Self {
        Self::new(fixture_now, |db| {
            seed_full_window(db, fixture_now(), terms, notes);
        })
    }

    fn metrics(&self) -> PreparedResidencyMetrics {
        self.registry.residency_metrics().unwrap()
    }

    fn builds(&self) -> (u64, u64) {
        let metrics = self.metrics();
        (metrics.term_builds_started, metrics.term_builds_published)
    }

    fn assert_residency(&self, targets: &[TermCampusKey], resident: Option<&TermId>) {
        assert_eq!(self.checked_resident_term(targets).as_ref(), resident);
    }

    fn checked_resident_term(&self, targets: &[TermCampusKey]) -> Option<TermId> {
        let binding = self.registry.snapshot().unwrap();
        let resident = binding.resident_term();
        for key in targets {
            assert!(binding.is_ready(key), "{key:?}");
            assert_eq!(
                binding.is_resident(key),
                Some(key.term()) == resident,
                "{key:?}"
            );
        }
        let metrics = self.metrics();
        assert!(metrics.resident_estimated_bytes < BUDGET, "{metrics:?}");
        assert!(metrics.peak_estimated_bytes < BUDGET, "{metrics:?}");
        assert_eq!(metrics.budget_rejections, 0);
        resident.cloned()
    }

    fn worker(&self) -> PreparedServingRebuildRuntime {
        PreparedServingRebuildRuntime::spawn_with_clock(
            self.routes.storage_access().clone(),
            *self.runtime.refresh_policy_provider(),
            self.runtime.counter_audience(),
            self.routes.open_runtime(),
            self.registry.clone(),
            *self.runtime.clock(),
        )
    }

    async fn with_worker(&self, run: impl FnOnce(PreparedServingRebuildDemand)) {
        let worker = self.worker();
        let result = catch_unwind(AssertUnwindSafe(|| run(worker.demand())));
        worker.shutdown().await;
        if let Err(panic) = result {
            resume_unwind(panic);
        }
    }
}

fn request(routes: &Routes, path: &'static str, payload: impl Serialize) -> ExtensionResponse {
    routes.handle(ExtensionRequest::new(
        RequestMethod::Post,
        path,
        None,
        serde_json::to_vec(&HttpRequestEnvelope::new(payload)).unwrap(),
    ))
}

fn post<T: DeserializeOwned>(routes: &Routes, path: &'static str, payload: impl Serialize) -> T {
    let response = request(routes, path, payload);
    assert_eq!(
        response.status(),
        200,
        "{path}: {}",
        String::from_utf8_lossy(response.body())
    );
    serde_json::from_slice::<HttpSuccessEnvelope<T>>(response.body())
        .unwrap()
        .into_data()
}

fn assert_error(response: ExtensionResponse, status: u16, code: ApiErrorCode) {
    assert_eq!(
        response.status(),
        status,
        "{}",
        String::from_utf8_lossy(response.body())
    );
    let envelope: ApiErrorEnvelope = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(envelope.error().code(), code);
}

fn options_request(term: &TermId, campuses: &[CampusCode]) -> FilterOptionsRequestV2 {
    FilterOptionsRequestV2 {
        contract_version: QUERY_CONTRACT_VERSION,
        term: term.clone(),
        campuses: campuses.to_vec(),
        field: FilterOptionsFieldV2::Instructor,
        query: None,
        limit: None,
    }
}

fn assert_versions(versions: &[FilterOptionTargetVersionV2], targets: &[TermCampusKey]) {
    assert_eq!(versions.len(), targets.len());
    assert!(versions.iter().all(|v| v.content_version.get() == 1));
    assert_eq!(
        versions.iter().map(|v| &v.target).collect::<BTreeSet<_>>(),
        targets.iter().collect()
    );
}

fn options(routes: &Routes, term: &TermId, campuses: &[CampusCode]) -> FilterOptionsResponseV2 {
    let req = options_request(term, campuses);
    let targets = req.targets();
    let result: FilterOptionsResponseV2 = post(routes, PRODUCT_FILTER_OPTIONS_PATH, req);
    assert_eq!(result.contract_version, QUERY_CONTRACT_VERSION);
    assert_eq!(result.field, FilterOptionsFieldV2::Instructor);
    assert!(!result.truncated);
    assert_versions(&result.target_versions, &targets);
    let expected: BTreeSet<_> = targets
        .iter()
        .map(|key| target_descriptor(key).instructor)
        .chain([SECONDARY_INSTRUCTOR.to_owned()])
        .collect();
    assert_eq!(
        result
            .options
            .iter()
            .map(|o| o.value.clone())
            .collect::<BTreeSet<_>>(),
        expected
    );
    result
}

fn filters(input: FilterValuesInputV1) -> FilterRequestV1 {
    FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap())
}

fn course_keys(routes: &Routes, input: FilterValuesInputV1) -> Vec<CourseGroupKey> {
    let result: CourseQueryResponseV1 = post(
        routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: filters(input),
            sort: CourseSortV1 {
                field: CourseSortFieldV1::Relevance,
                ..Default::default()
            },
            page: PageRequestV1::default(),
        },
    );
    assert_eq!(result.page.total, result.items.len() as u64);
    result
        .items
        .into_iter()
        .map(|item| item.group.key)
        .collect()
}

fn validate(routes: &Routes, input: FilterValuesInputV1, targets: &[TermCampusKey]) {
    let result: DynamicFilterValidationResponseV3 = post(
        routes,
        PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
        DynamicFilterValidationRequestV3::new(filters(input)),
    );
    assert_versions(&result.target_versions, targets);
    assert!(
        result.invalid_values.is_empty(),
        "{:?}",
        result.invalid_values
    );
}

fn assert_discovery(routes: &Routes, targets: &[TermCampusKey]) {
    let result: CatalogDiscoveryResponseV1 = post(
        routes,
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    assert_eq!(result.observed_at, fixture_now());
    assert_eq!(result.targets.len(), targets.len());
    assert_eq!(
        result
            .targets
            .iter()
            .map(|t| &t.key)
            .collect::<BTreeSet<_>>(),
        targets.iter().collect()
    );
    assert_eq!(result.subjects.len(), 2 * targets.len());
    assert_eq!(result.core_code_dictionaries.len(), targets.len());
    for key in targets {
        let d = target_descriptor(key);
        let subjects: BTreeSet<_> = result
            .subjects
            .iter()
            .filter(|s| &s.target == key)
            .map(|s| s.code.as_str())
            .collect();
        assert_eq!(
            subjects,
            BTreeSet::from([SHARED_SUBJECT, d.beta.subject.as_str()])
        );
        let dict = result
            .core_code_dictionaries
            .iter()
            .find(|d| &d.target == key)
            .unwrap();
        let codes: BTreeSet<_> = dict.options.iter().map(|o| o.code.as_str()).collect();
        assert_eq!(
            codes,
            BTreeSet::from([SHARED_CORE_CODE, d.core_code.as_str()])
        );
    }
}

fn assert_term_routes(routes: &Routes, term: &TermId) {
    let campuses = product_campuses();
    let targets = product_target_keys(term);
    let nb = target_descriptor(&targets[0]);
    options(routes, term, &campuses);

    let mut scoped = FilterValuesInputV1::for_term(term.clone());
    scoped.campuses = campuses[..2].to_vec();
    scoped.subjects = vec![SHARED_SUBJECT.parse().unwrap()];
    scoped.core.codes = vec![SHARED_CORE_CODE.try_into().unwrap()];
    scoped.text = Some(SHARED_KEYWORD.try_into().unwrap());
    validate(routes, scoped, &targets[..2]);

    let mut plain = FilterValuesInputV1::for_term(term.clone());
    plain.campuses = campuses[..1].to_vec();
    let first_page: CourseQueryResponseV1 = post(
        routes,
        PRODUCT_COURSE_SEARCH_PATH,
        CourseQueryRequestV1 {
            filters: filters(plain),
            page: PageRequestV1::try_new(1, 1).unwrap(),
            sort: CourseSortV1 {
                field: CourseSortFieldV1::CourseIdentifier,
                direction: SortDirectionV1::Ascending,
            },
        },
    );
    assert_eq!(first_page.page.total, COURSES_PER_TARGET as u64);
    assert_eq!(first_page.items.len(), 1);
    assert_eq!(first_page.items[0].group.key, nb.alpha.group);

    let mut open = FilterValuesInputV1::for_term(term.clone());
    open.open_statuses = vec![LiveOpenStateV1::Open];
    let open_keys: BTreeSet<_> = course_keys(routes, open).into_iter().collect();
    assert_eq!(
        open_keys,
        targets
            .iter()
            .map(|k| target_descriptor(k).alpha.group)
            .collect()
    );

    let mut search = FilterValuesInputV1::for_term(term.clone());
    search.campuses = campuses[..2].to_vec();
    search.text = Some(BETA_KEYWORD.try_into().unwrap());
    let matches: BTreeSet<_> = course_keys(routes, search).into_iter().collect();
    assert_eq!(
        matches,
        targets[..2]
            .iter()
            .map(|k| target_descriptor(k).beta.group)
            .collect()
    );

    let mut sections = FilterValuesInputV1::for_term(term.clone());
    sections.campuses = campuses[..1].to_vec();
    sections.text = Some(ALPHA_KEYWORD.try_into().unwrap());
    let sections: SectionQueryResponseV1 = post(
        routes,
        PRODUCT_SECTION_SEARCH_PATH,
        SectionQueryRequestV1 {
            filters: filters(sections),
            page: PageRequestV1::default(),
            sort: SectionSortV1::default(),
        },
    );
    assert_eq!(sections.page.total, 1);
    assert_eq!(sections.items[0].section.section.key, nb.alpha.section);
    let course: CourseDetailResponseV1 = post(
        routes,
        PRODUCT_COURSE_DETAIL_PATH,
        CourseDetailRequestV1::new(nb.alpha.group.clone()),
    );
    assert_eq!(course.course.group.key, nb.alpha.group);
    let section: SectionDetailResponseV1 = post(
        routes,
        PRODUCT_SECTION_DETAIL_PATH,
        SectionDetailRequestV1::new(nb.alpha.section.clone()),
    );
    assert_eq!(section.section.section.key, nb.alpha.section);
    assert_eq!(section.section.open.state, LiveOpenStateV1::Open);
}

fn catalog_wire_bytes(db: &mut OperationalStorage, terms: &[TermId]) -> u64 {
    let mut total = 0;
    for term in terms {
        let mut term_bytes = 0;
        for key in product_target_keys(term) {
            let bytes = target_normalized_catalog_serialized_bytes(db, &key);
            assert!(bytes >= CAPACITY_NOTE_BYTES as u64);
            eprintln!("{term}/{} catalog_serialized_bytes={bytes}", key.campus());
            term_bytes += bytes;
        }
        assert!(
            (66 * MIB..67 * MIB).contains(&term_bytes),
            "{term}: {term_bytes}"
        );
        total += term_bytes;
        eprintln!("{term} catalog_serialized_bytes={term_bytes}");
    }
    total
}

fn exercise_window(terms: &[TermId], notes: usize) {
    let fixture = Fixture::seeded(terms, notes);
    let targets = window_targets(terms);
    let total = (notes == CAPACITY_NOTE_BYTES).then(|| {
        let total = catalog_wire_bytes(&mut fixture.storage.lock().unwrap(), terms);
        assert!(matches!(targets.len(), 9 | 15));
        assert!(total >= targets.len() as u64 * CAPACITY_NOTE_BYTES as u64 && total < BUDGET);
        total
    });
    fixture.assert_residency(&targets, None);
    assert_eq!(fixture.builds(), (0, 0));
    assert_discovery(&fixture.routes, &targets);
    for term in terms {
        validate(
            &fixture.routes,
            FilterValuesInputV1::for_term(term.clone()),
            &product_target_keys(term),
        );
        fixture.assert_residency(&targets, None);
        assert_eq!(fixture.builds(), (0, 0));
    }

    for (i, term) in terms.iter().chain(&terms[..1]).enumerate() {
        assert_term_routes(&fixture.routes, term);
        if notes == CAPACITY_NOTE_BYTES {
            let bytes = fixture.metrics().resident_estimated_bytes;
            // The three note buffers account for 66 MiB. The small catalog,
            // dictionary and window fixtures together occupy less than 1 MiB.
            assert!((66 * MIB..67 * MIB).contains(&bytes), "{term}: {bytes}");
        }
        fixture.assert_residency(&targets, Some(term));
        assert_eq!(fixture.builds(), (i as u64 + 1, i as u64 + 1));
    }

    let start = Barrier::new(terms.len());
    thread::scope(|scope| {
        let requests: Vec<_> = terms
            .iter()
            .map(|term| {
                scope.spawn(|| {
                    start.wait();
                    options(&fixture.routes, term, &product_campuses());
                    assert!(
                        fixture
                            .checked_resident_term(&targets)
                            .is_none_or(|term| terms.contains(&term))
                    );
                })
            })
            .collect();
        for request in requests {
            request.join().unwrap();
        }
    });
    assert!(
        fixture
            .checked_resident_term(&targets)
            .is_some_and(|term| terms.contains(&term))
    );
    if let Some(total) = total {
        let metrics = fixture.metrics();
        assert!((66 * MIB..67 * MIB).contains(&metrics.peak_estimated_bytes));
        eprintln!(
            "{} targets catalog_serialized_bytes={total} peak_estimated_bytes={}",
            targets.len(),
            metrics.peak_estimated_bytes
        );
    }
}

#[test]
fn nine_target_capacity_and_residency() {
    exercise_window(&nine_target_terms(), CAPACITY_NOTE_BYTES);
}

fn five_visible_terms() -> Vec<TermId> {
    let terms = fifteen_target_terms(fixture_now());
    assert_eq!(
        terms.iter().map(TermId::as_str).collect::<Vec<_>>(),
        ["12026", "72026", "92026", "02027", "12027"]
    );
    terms
}

#[test]
fn fifteen_target_window_routes() {
    exercise_window(&five_visible_terms(), 1024);
}

#[test]
#[ignore = "15-target 22 MiB capacity soak; run in --release with --include-ignored"]
fn fifteen_target_capacity_and_residency() {
    exercise_window(&five_visible_terms(), CAPACITY_NOTE_BYTES);
}

// The request clock is read during scope validation, while the directory binding is held.
// After a switch the route validates again with the returned heavy binding still pinned.
struct RequestObservation {
    entered: Option<mpsc::Sender<()>>,
    first_reader: Option<(usize, mpsc::Sender<usize>)>,
    registry: Arc<PreparedServingRegistry>,
    published: u64,
}

thread_local! {
    static REQUEST: RefCell<Option<RequestObservation>> = const { RefCell::new(None) };
}

fn observed_now() -> OffsetDateTime {
    REQUEST.with_borrow_mut(|probe| {
        if let Some(probe) = probe {
            probe.published = probe
                .registry
                .residency_metrics()
                .unwrap()
                .term_builds_published;
            if let Some(entered) = probe.entered.take() {
                entered.send(()).unwrap();
            }
        }
    });
    fixture_now()
}

fn observed_options(
    fixture: &Fixture,
    term: &TermId,
    entered: mpsc::Sender<()>,
    first_reader: Option<(usize, mpsc::Sender<usize>)>,
) -> (FilterOptionsResponseV2, u64) {
    REQUEST.replace(Some(RequestObservation {
        entered: Some(entered),
        first_reader,
        registry: fixture.registry.clone(),
        published: 0,
    }));
    let result = options(&fixture.routes, term, &product_campuses());
    (result, REQUEST.take().unwrap().published)
}

fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for serving admission"
        );
        thread::yield_now();
    }
}

#[test]
fn raw_generation_and_older_open_overlay_block_the_next_heavy_build() {
    let terms = nine_target_terms();
    let [t1, t2, _] = terms.as_slice() else {
        unreachable!()
    };
    let mut fixture = Fixture::new(observed_now, |db| {
        seed_full_window(db, fixture_now(), &terms[..2], CAPACITY_NOTE_BYTES);
        assert!(catalog_wire_bytes(db, &terms[..2]) >= 132 * MIB);
    });
    options(&fixture.routes, t1, &product_campuses());
    assert_eq!(fixture.builds(), (1, 1));
    let original: Arc<PreparedServingSnapshot> =
        fixture.registry.snapshot().unwrap().generation().clone();
    let nb = &product_target_keys(t1)[0];
    let beta = target_descriptor(nb).beta.section;
    publish_target_open_lkg(
        &mut fixture.storage.lock().unwrap(),
        fixture_now(),
        nb,
        Some(&[beta]),
    );
    let overlay = rebuild_prepared_open_from_access(
        &fixture.storage,
        &fixture.runtime,
        &fixture.routes.open_runtime(),
        std::slice::from_ref(nb),
        &fixture.registry,
    )
    .unwrap();
    assert!(!Arc::ptr_eq(&original, &overlay));
    assert_eq!(original.resident_term(), Some(t1));
    assert_eq!(overlay.resident_term(), Some(t1));
    let nb_scope = std::slice::from_ref(nb);
    let old_open = &original.open_vector(nb_scope).unwrap()[0];
    let new_open = &overlay.open_vector(nb_scope).unwrap()[0];
    assert_eq!(
        old_open.catalog_content_version,
        new_open.catalog_content_version
    );
    assert!(old_open.observation_sequence < new_open.observation_sequence);

    fixture.routes = fixture
        .routes
        .with_prepared_admission_wait(Duration::from_millis(50));
    let short_wait = |fixture: &Fixture| {
        assert_error(
            request(
                &fixture.routes,
                PRODUCT_FILTER_OPTIONS_PATH,
                options_request(t2, &product_campuses()),
            ),
            503,
            ApiErrorCode::UpstreamUnavailable,
        );
        fixture.assert_residency(&window_targets(&terms[..2]), None);
        assert_eq!(fixture.builds(), (1, 1));
    };
    short_wait(&fixture);
    drop(overlay);
    // Only the generation predating the overlay now owns T1.
    short_wait(&fixture);
    fixture.routes = fixture
        .routes
        .with_prepared_admission_wait(bcsp_application::PREPARED_REQUEST_ADMISSION_WAIT);
    thread::scope(|scope| {
        let (entered, at_validation) = mpsc::channel();
        let (respond, response) = mpsc::channel();
        let fixture = &fixture;
        scope.spawn(move || {
            respond
                .send(observed_options(fixture, t2, entered, None))
                .unwrap()
        });
        at_validation.recv_timeout(WAIT).unwrap();
        assert!(matches!(
            response.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(fixture.builds(), (1, 1));
        assert!(
            fixture
                .registry
                .snapshot()
                .unwrap()
                .resident_term()
                .is_none()
        );
        drop(original);
        assert_eq!(response.recv_timeout(WAIT).unwrap().1, 2);
    });
    fixture.assert_residency(&window_targets(&terms[..2]), Some(t2));
    assert_eq!(fixture.builds(), (2, 2));
}

fn exercise_cohorts(cohorts: &[(usize, usize)]) {
    let terms = nine_target_terms();
    let fixture = Fixture::new(observed_now, |db| {
        seed_full_window(db, fixture_now(), &terms, 256);
    });
    options(&fixture.routes, &terms[0], &product_campuses());
    let pin = fixture.registry.snapshot().unwrap().generation().clone();
    let before = fixture.builds();
    thread::scope(|scope| {
        let (entered, arrivals) = mpsc::channel();
        let (readers, build_order) = mpsc::channel();
        let mut requests = Vec::new();
        for (index, &(term_index, count)) in cohorts.iter().enumerate() {
            let term = &terms[term_index];
            let mut cohort = Vec::new();
            for _ in 0..count {
                let entered = entered.clone();
                let reader = (index, readers.clone());
                let fixture = &fixture;
                cohort.push(
                    scope.spawn(move || observed_options(fixture, term, entered, Some(reader))),
                );
            }
            for _ in 0..count {
                arrivals.recv_timeout(WAIT).unwrap();
            }
            until(|| {
                fixture
                    .registry
                    .snapshot()
                    .unwrap()
                    .resident_term()
                    .is_none()
            });
            // Wait until this cohort has released its directory bindings at term admission.
            // The registry and this observer are the two remaining directory owners.
            let directory = fixture.registry.snapshot().unwrap().generation().clone();
            until(|| Arc::strong_count(&directory) == 2 && Arc::strong_count(&pin) == 1);
            requests.push(cohort);
        }
        assert_eq!(fixture.builds(), before);
        assert!(build_order.try_recv().is_err());
        drop(pin);
        for (i, cohort) in requests.into_iter().enumerate() {
            let mut first = None;
            for pending in cohort {
                let (result, published) = pending.join().unwrap();
                assert_eq!(published, before.1 + i as u64 + 1);
                assert_eq!(first.get_or_insert_with(|| result.clone()), &result);
            }
        }
        drop(readers);
        assert_eq!(
            build_order.into_iter().collect::<Vec<_>>(),
            (0..cohorts.len()).collect::<Vec<_>>()
        );
    });
    let count = cohorts.len() as u64;
    assert_eq!(fixture.builds(), (before.0 + count, before.1 + count));
    fixture.assert_residency(
        &window_targets(&terms),
        Some(&terms[cohorts.last().unwrap().0]),
    );
}

#[test]
fn six_concurrent_filter_options_requests_share_one_build() {
    exercise_cohorts(&[(1, 6)]);
}

#[test]
fn opposing_term_cohorts_publish_in_fifo_order() {
    exercise_cohorts(&[(1, 2), (2, 2), (1, 2)]);
}

fn partially_ready(terms: &[TermId], selected: &[TermCampusKey]) -> Fixture {
    Fixture::new(fixture_now, |db| {
        seed_full_window(db, fixture_now(), &terms[..1], 256);
        publish_selector_discovery(db, fixture_now(), terms, selected);
    })
}

#[test]
fn invalid_mixed_unselected_and_unready_scopes_preserve_residency() {
    let terms = nine_target_terms();
    let mut offered = product_target_keys(&terms[0]);
    let t2 = product_target_keys(&terms[1]);
    offered.push(t2[1].clone());
    let fixture = partially_ready(&terms[..2], &offered);
    options(&fixture.routes, &terms[0], &product_campuses());
    let original = fixture.registry.snapshot().unwrap().generation().clone();
    let nb = options_request(&terms[1], &product_campuses()[..1]);
    // A typed request has one TermId. Exercise the rejected multi-term wire value.
    let mut mixed = serde_json::to_value(&nb).unwrap();
    mixed["term"] = serde_json::json!([terms[0], terms[1]]);
    for (body, status, code) in [
        (mixed, 400, ApiErrorCode::MalformedRequest),
        (
            serde_json::to_value(nb).unwrap(),
            400,
            ApiErrorCode::InvalidFilter,
        ),
        (
            serde_json::to_value(options_request(&terms[1], &product_campuses()[1..2])).unwrap(),
            503,
            ApiErrorCode::SearchDataNotReady,
        ),
    ] {
        assert_error(
            request(&fixture.routes, PRODUCT_FILTER_OPTIONS_PATH, body),
            status,
            code,
        );
        let current = fixture.registry.snapshot().unwrap();
        assert!(Arc::ptr_eq(current.generation(), &original));
        assert_eq!(current.resident_term(), Some(&terms[0]));
        assert_eq!(fixture.builds(), (1, 1));
    }
}

fn assert_unloaded_receipt(fixture: &Fixture, resident: &TermId, key: &TermCampusKey, ready: bool) {
    let binding = fixture.registry.snapshot_within(WAIT).unwrap();
    assert!(binding.forced_open_unavailable().is_empty());
    assert_eq!(binding.resident_term(), Some(resident));
    assert!(binding.is_discovered(key));
    assert_eq!(binding.is_ready(key), ready, "{key:?}");
    assert!(!binding.is_resident(key));
    if ready {
        let discovery = binding.discovery();
        assert!(
            discovery
                .subjects
                .iter()
                .any(|s| &s.target == key && s.code == target_descriptor(key).beta.subject)
        );
        assert!(
            discovery
                .core_code_dictionaries
                .iter()
                .any(|d| &d.target == key)
        );
    }
    assert_eq!(fixture.builds(), (1, 1));
    assert_eq!(fixture.metrics().budget_rejections, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unloaded_catalog_and_open_tickets_update_the_directory_without_a_rebuild_loop() {
    let terms = nine_target_terms();
    let fixture = partially_ready(&terms[..2], &window_targets(&terms[..2]));
    let t1 = &terms[0];
    let t2 = product_target_keys(&terms[1]);
    options(&fixture.routes, t1, &product_campuses());
    fixture
        .with_worker(|demand| {
            for key in &t2[..2] {
                let catalog = demand.begin_target_publication(key.clone()).unwrap();
                publish_target_catalog(
                    &mut fixture.storage.lock().unwrap(),
                    fixture_now(),
                    key,
                    256,
                    &[],
                );
                catalog.commit();
                assert_unloaded_receipt(&fixture, t1, key, false);
            }

            let failure = demand.begin_open_publication(t2[0].clone()).unwrap();
            record_target_open_failure(&mut fixture.storage.lock().unwrap(), fixture_now(), &t2[0]);
            failure.commit_without_readiness_change();
            assert_unloaded_receipt(&fixture, t1, &t2[0], false);

            for (i, key) in t2[..2].iter().enumerate() {
                let first = demand.begin_open_publication(key.clone()).unwrap();
                publish_target_open_lkg(
                    &mut fixture.storage.lock().unwrap(),
                    fixture_now(),
                    key,
                    None,
                );
                if i == 0 {
                    first.commit();
                } else {
                    first.commit_without_readiness_change();
                }
                assert_unloaded_receipt(&fixture, t1, key, true);
            }

            let key = &t2[0];
            let lkg = demand.begin_open_publication(key.clone()).unwrap();
            publish_target_open_lkg(
                &mut fixture.storage.lock().unwrap(),
                fixture_now(),
                key,
                Some(&[target_descriptor(key).beta.section]),
            );
            lkg.commit();
            assert_unloaded_receipt(&fixture, t1, key, true);
            let failure = demand.begin_open_publication(key.clone()).unwrap();
            record_target_open_failure(&mut fixture.storage.lock().unwrap(), fixture_now(), key);
            failure.commit_without_readiness_change();
            assert_unloaded_receipt(&fixture, t1, key, true);
            let candidate = demand.begin_target_publication(key.clone()).unwrap();
            record_target_open_failure(&mut fixture.storage.lock().unwrap(), fixture_now(), key);
            candidate.commit_as_open(key.clone());
            assert_unloaded_receipt(&fixture, t1, key, true);

            let settled = fixture.registry.snapshot().unwrap().generation().clone();
            let accesses = &fixture.routes.storage_access().accesses;
            let reads = accesses.load(Ordering::Relaxed);
            // Cover the worker's one-second retry interval, including directory-only retries.
            thread::sleep(Duration::from_millis(1250));
            assert_eq!(reads, accesses.load(Ordering::Relaxed));
            assert!(Arc::ptr_eq(
                &settled,
                fixture.registry.snapshot().unwrap().generation()
            ));
            assert_unloaded_receipt(&fixture, t1, key, true);
            let checkpoint = fixture
                .storage
                .lock()
                .unwrap()
                .checkpoint_wal(WalCheckpointMode::Passive)
                .unwrap()
                .unwrap();
            assert!(
                checkpoint.log_frames > 0 && !checkpoint.busy && checkpoint.is_complete(),
                "{checkpoint:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn detached_publication_and_restarted_worker_replay_a_pending_open() {
    let terms = nine_target_terms();
    let fixture = partially_ready(&terms[..2], &window_targets(&terms[..2]));
    let key = product_target_keys(&terms[1]).remove(0);
    publish_target_catalog(
        &mut fixture.storage.lock().unwrap(),
        fixture_now(),
        &key,
        256,
        &[],
    );

    let expected = fixture.registry.snapshot().unwrap().generation().clone();
    let directory = build_prepared_serving_snapshot(
        &mut fixture.storage.lock().unwrap(),
        &fixture.runtime,
        &fixture.routes.open_runtime(),
        ServiceRuntimeV1::Local,
    )
    .unwrap();
    assert!(directory.resident_term().is_none());
    let published = fixture
        .registry
        .publish_if_unchanged(Some(&expected), directory)
        .unwrap();
    assert!(Arc::ptr_eq(
        &published,
        fixture.registry.snapshot().unwrap().generation()
    ));
    drop((expected, published));
    let rebuilt = rebuild_prepared_serving_from_access(
        &fixture.storage,
        &fixture.runtime,
        &fixture.routes.open_runtime(),
        ServiceRuntimeV1::Local,
        &fixture.registry,
    )
    .unwrap();
    assert!(rebuilt.resident_term().is_none());
    assert!(rebuilt.is_discovered(&key) && !rebuilt.is_ready(&key));
    drop(rebuilt);
    assert_eq!(fixture.builds(), (0, 0));
    options(&fixture.routes, &terms[0], &product_campuses());

    // This executor cannot poll the first worker between the synchronous commit and shutdown.
    let worker = fixture.worker();
    let demand = worker.demand();
    let ticket = demand.begin_open_publication(key.clone()).unwrap();
    publish_target_open_lkg(
        &mut fixture.storage.lock().unwrap(),
        fixture_now(),
        &key,
        None,
    );
    ticket.commit();
    let pending = fixture.registry.snapshot().is_err();
    worker.shutdown().await;
    assert!(pending);
    assert!(fixture.registry.snapshot().is_err());
    assert!(demand.begin_open_publication(key.clone()).is_err());

    let replacement = fixture.worker();
    let registry = fixture.registry.clone();
    let replay = tokio::task::spawn_blocking(move || registry.snapshot_within(WAIT)).await;
    replacement.shutdown().await;
    let binding = replay.unwrap().unwrap();
    assert!(binding.forced_open_unavailable().is_empty());
    assert_eq!(binding.resident_term(), Some(&terms[0]));
    assert!(binding.is_ready(&key) && !binding.is_resident(&key));
    assert_eq!(fixture.builds(), (1, 1));
}

fn assert_bm25_order(fixture: &Fixture, key: &TermCampusKey, expected: &[CourseGroupKey]) {
    let storage_order: Vec<_> = {
        let mut db = fixture.storage.lock().unwrap();
        let version = db
            .complete_target_snapshot_state(key)
            .unwrap()
            .catalog_content_version;
        db.search_course_variants(
            key,
            version,
            &CourseTextSearchTokens::try_new(BM25_TOKENS).unwrap(),
        )
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.key.group().clone())
        .collect()
    };
    assert_eq!(storage_order, expected);
    let mut input = FilterValuesInputV1::for_term(key.term().clone());
    input.campuses.push(key.campus().clone());
    input.text = Some(BM25_TOKENS.join(" ").try_into().unwrap());
    let local = course_keys(&fixture.routes, input.clone());
    let public = SharedProductRoutes::new_with_service_status(
        fixture.routes.storage_access().clone(),
        runtime(ServiceRuntimeV1::Public, fixture_now),
        Arc::default(),
        Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Public)),
    );
    assert!(
        public
            .prepared_serving_registry()
            .snapshot()
            .unwrap()
            .is_resident(key)
    );
    assert_eq!(local, storage_order);
    assert_eq!(course_keys(&public, input), local);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unloaded_catalog_changes_global_bm25_in_the_resident_term() {
    let terms = nine_target_terms();
    let fixture = Fixture::seeded(&terms[..2], 256);
    let t1 = product_target_keys(&terms[0]).remove(0);
    let t2 = product_target_keys(&terms[1]).remove(0);
    let d = target_descriptor(&t1);
    fixture
        .with_worker(|demand| {
            assert_bm25_order(
                &fixture,
                &t1,
                &[d.alpha.group.clone(), d.beta.group.clone()],
            );
            assert_eq!(fixture.builds(), (1, 1));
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
            let catalog = demand.begin_target_publication(t2.clone()).unwrap();
            publish_target_catalog(
                &mut fixture.storage.lock().unwrap(),
                fixture_now(),
                &t2,
                256,
                &extras,
            );
            catalog.commit();
            let after_catalog = fixture.registry.snapshot_within(WAIT).unwrap();
            assert!(after_catalog.forced_open_unavailable().is_empty());
            assert_eq!(after_catalog.resident_term(), Some(t1.term()));
            assert!(!after_catalog.is_resident(&t2));
            assert_eq!(fixture.builds(), (1, 1));
            drop(after_catalog);
            let open = demand.begin_open_publication(t2.clone()).unwrap();
            publish_target_open_lkg(
                &mut fixture.storage.lock().unwrap(),
                fixture_now(),
                &t2,
                None,
            );
            open.commit();
            assert_unloaded_receipt(&fixture, t1.term(), &t2, true);
            assert_bm25_order(&fixture, &t1, &[d.beta.group, d.alpha.group]);
            fixture.assert_residency(&window_targets(&terms[..2]), Some(t1.term()));
            assert_eq!(fixture.builds(), (1, 1));
        })
        .await;
}

#[tokio::test]
async fn offline_official_runtime_serves_foreground_term_switches() {
    if std::env::var("BCSP_CI_NO_RUTGERS").as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "offline_official_runtime_serves_foreground_term_switches",
            ])
            .env("BCSP_CI_NO_RUTGERS", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let terms = nine_target_terms();
    let mut fixture = Fixture::seeded(&terms, 256);
    let demand = TargetRefreshDemand::default();
    fixture.routes = fixture.routes.with_target_refresh_demand(demand.clone());
    let status = fixture.routes.service_status_registry();
    let watch = SharedWatchSocket::try_new(
        Arc::new(|_: &SectionKey| WatchStartAdmission::admitted(None)),
        Arc::new(NoopWatchDispatchSink),
    )
    .unwrap();
    let registry_owners = Arc::strong_count(&fixture.registry);
    let official = OfficialRefreshRuntime::spawn_with_target_refresh_demand_and_prepared(
        fixture.routes.storage_access().clone(),
        *fixture.runtime.refresh_policy_provider(),
        run_id(),
        fixture.runtime.counter_audience(),
        Arc::new(watch),
        fixture.routes.open_runtime(),
        status.clone(),
        demand,
        fixture.registry.clone(),
    )
    .unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let activity = status.snapshot().unwrap();
        assert_eq!(activity.operation.phase, ServiceOperationPhaseV1::Stopped);
        assert!(!activity.scheduler_running);
        // A prepared worker retains its registry, including while idle.
        assert_eq!(Arc::strong_count(&fixture.registry), registry_owners);
        assert_eq!(fixture.builds(), (0, 0));
        for (i, term) in terms.iter().enumerate() {
            assert_term_routes(&fixture.routes, term);
            fixture.assert_residency(&window_targets(&terms), Some(term));
            assert_eq!(fixture.builds(), (i as u64 + 1, i as u64 + 1));
        }
    }));
    official.shutdown().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

#[test]
fn public_eager_window_serves_two_large_terms_within_resident_budget() {
    let terms = nine_target_terms();
    let public_terms = &terms[..2];
    let targets = window_targets(public_terms);
    let runtime = runtime(ServiceRuntimeV1::Public, fixture_now);
    let open_runtime = Arc::new(bcsp_application::OpenRuntimeSnapshotRegistry::default());

    let mut storage = OperationalStorage::open_in_memory().unwrap();
    seed_full_window(
        &mut storage,
        fixture_now(),
        public_terms,
        CAPACITY_NOTE_BYTES,
    );
    let shared = Arc::new(Mutex::new(storage));
    let status = Arc::new(ServiceStatusRegistry::new(ServiceRuntimeV1::Public));
    let routes = SharedProductRoutes::new_with_service_status(
        CountedStorage {
            db: shared,
            accesses: Arc::default(),
        },
        runtime,
        open_runtime,
        status,
    );
    let binding = routes.prepared_serving_registry().snapshot().unwrap();
    let estimated = binding.generation().resident_estimated_bytes();
    assert!(
        (132 * MIB..134 * MIB).contains(&estimated),
        "6-target 22 MiB/target eager snapshot must fit within 132..134 MiB: {estimated}"
    );
    assert_discovery(&routes, &targets);
    for term in public_terms {
        assert_term_routes(&routes, term);
    }
}
