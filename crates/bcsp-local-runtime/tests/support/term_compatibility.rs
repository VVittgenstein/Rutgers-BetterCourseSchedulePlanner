use super::*;
use bcsp_application::{
    PRODUCT_COURSE_SEARCH_PATH, PRODUCT_FILTER_OPTIONS_PATH, PRODUCT_SECTION_SEARCH_PATH,
    PreparedServingRebuildDemand, PreparedServingRegistry,
};
use bcsp_contracts::{
    CourseQueryRequestV1, FilterOptionsFieldV2, FilterOptionsRequestV2, QUERY_CONTRACT_VERSION,
    SectionQueryRequestV1,
};
use bcsp_local_runtime::{LOCAL_PREPARED_ADMISSION_WAIT, RunningLocalRuntime};
use bcsp_operational_storage::PublishOutcome;
use serde_json::{Value, json};

const CURRENT: &str = "92026";
const NEXT: &str = "02027";
const THIRD: &str = "12027";
const MANUAL: &str = "72026";
const TERMS: [&str; 5] = ["12026", MANUAL, CURRENT, NEXT, THIRD];
const BOOTSTRAP: &str = "/api/v1/local/bootstrap";
const FILTERS: &str = "/api/v1/local/current-filters";
const VIEWS: &str = "/api/v1/local/saved-views";
const APPLY: &str = "/api/v1/local/saved-views/apply";

fn calendar_now() -> OffsetDateTime {
    time::macros::datetime!(2026-12-05 17:00 UTC)
}

fn target(term: &str) -> TermCampusKey {
    TermCampusKey::try_new(term, support::FIXTURE_CAMPUS).unwrap()
}

struct Fixture {
    http: LocalHttp,
    running: RunningLocalRuntime,
    _directory: TestDirectory,
}

impl Fixture {
    async fn start(label: &str) -> Self {
        let directory = TestDirectory::new(label);
        let (_, executable) = package(&directory);
        let seeded = open_at_calendar_date(&executable, calendar_now);
        let window =
            RutgersTermWindow::at(seeded.core().now(), RutgersTermWindowScope::Local).unwrap();
        assert_eq!(window.current_term().as_str(), CURRENT);
        assert_eq!(window.next_term().as_str(), NEXT);
        assert_eq!(
            window
                .visible_terms()
                .iter()
                .map(|t| t.term().as_str())
                .collect::<Vec<_>>(),
            TERMS
        );
        support::seed_query_scope_with(
            &seeded,
            &TERMS,
            &[],
            &[json!({
                "campusCode": "NB", "courseString": "01:640:344A", "subject": "640",
                "courseNumber": "344", "title": "Topology", "level": "UG", "coreCodes": ["NS"],
                "sections": [{
                    "campusCode": "NB", "index": "10002", "number": "02", "openStatus": false,
                    "instructors": [{"name": "Ada Lovelace"}], "examCode": "Q",
                    "meetingTimes": [{"meetingModeCode": "92", "campusLocation": "BUSCH"}]
                }]
            })],
        );
        drop(seeded);
        let running = open_at_calendar_date(&executable, calendar_now)
            .without_upstream_refresh()
            .start()
            .await
            .unwrap();
        assert!(running.origin().starts_with("http://127.0.0.1:"));
        let http = LocalHttp {
            origin: running.origin().to_owned(),
            nonce: running.nonce().as_str().to_owned(),
        };
        let registry = running.prepared().prepared_serving_registry();
        assert_unloaded(&registry);
        let snapshot = registry.snapshot().unwrap();
        for term in TERMS {
            assert!(
                snapshot.is_ready(&target(term)),
                "{term}/NB must be ready at startup"
            );
        }
        Self {
            http,
            running,
            _directory: directory,
        }
    }

    fn worker(&self) -> PreparedServingRebuildRuntime {
        let prepared = self.running.prepared();
        PreparedServingRebuildRuntime::spawn_with_clock(
            prepared.operational().refresh_storage(),
            prepared.refresh_policy_provider(),
            prepared.core().counter_audience(),
            prepared.open_runtime(),
            prepared.prepared_serving_registry(),
            calendar_now,
        )
    }

    async fn checkpoint_after_settings_write(&self) {
        let path = "/api/v1/local/settings";
        let revision = self.http.get(path)["revision"].as_u64().unwrap();
        let updated = self.http.ok(
            "PUT",
            path,
            json!({
                "expectedUserStateRevision": 1, "expectedRevision": revision,
                "value": LocalSettings::default(),
            }),
        );
        assert_eq!(updated["revision"], revision + 1);
        assert_passive_wal_backfill(self.running.prepared().paths().database()).await;
    }
}

fn assert_unloaded(registry: &PreparedServingRegistry) {
    assert!(registry.snapshot().unwrap().resident_term().is_none());
    assert_eq!(registry.residency_metrics().unwrap().term_builds_started, 0);
}

#[derive(Clone)]
struct LocalHttp {
    origin: String,
    nonce: String,
}

impl LocalHttp {
    fn authority(&self) -> &str {
        self.origin.strip_prefix("http://").unwrap()
    }

    fn get(&self, path: &str) -> Value {
        let response = request(
            self.authority(),
            &format!("GET {path}"),
            &self.origin,
            &self.nonce,
            "",
        );
        assert_eq!(status(&response), 200, "{path}: {response}");
        success_payload(&response)
    }

    fn ok(&self, method: &str, path: &str, payload: Value) -> Value {
        post_api(
            self.authority(),
            method,
            path,
            &self.origin,
            &self.nonce,
            payload,
        )
    }

    fn assert_apply_error(&self, command: Value, expected_status: u16, code: &str) -> Value {
        let response = raw_api(
            self.authority(),
            "POST",
            APPLY,
            &self.origin,
            &self.nonce,
            command,
        );
        assert_eq!(status(&response), expected_status, "{response}");
        let error = &response_json(&response)["error"];
        assert_eq!(error["code"], code, "{error}");
        error.clone()
    }

    fn put_filters(&self, revision: &mut u64, filters: &Value) {
        let current = self.ok(
            "PUT",
            FILTERS,
            json!({
                "expectedUserStateRevision": 1, "expectedCurrentFiltersRevision": *revision,
                "filters": filters,
            }),
        );
        *revision += 1;
        assert_eq!(current["revision"], *revision);
        assert_compatible(&current["value"]["content"], filters);
    }

    fn create_view(&self, revision: &mut u64, name: &str, filters: &Value) -> Value {
        let created = self.ok(
            "POST",
            VIEWS,
            json!({
                "expectedUserStateRevision": 1, "expectedCurrentFiltersRevision": *revision,
                "name": name, "filters": filters,
            }),
        );
        *revision += 1;
        assert_eq!(created["currentFilters"]["revision"], *revision);
        let view = &created["definition"];
        assert_eq!(view["revision"], 1);
        assert_eq!(view["schemaVersion"], 3);
        view.clone()
    }

    fn apply(&self, view: &Value, revision: &mut u64) {
        let applied = self.ok("POST", APPLY, apply_command(view, *revision));
        *revision += 1;
        assert_eq!(applied["revision"], *revision);
        assert_eq!(applied["value"]["association"]["viewId"], view["id"]);
        assert_compatible(&applied["value"]["content"], &view["content"]["filters"]);
    }

    fn assert_clean(&self, view: &Value) {
        let library = self.get(VIEWS);
        let item = library_item(&library, view);
        assert_eq!(item["matchState"], "CLEAN", "{item}");
        assert_compatible(&item["definition"]["content"], &view["content"]["filters"]);
    }
}

fn apply_command(view: &Value, revision: u64) -> Value {
    json!({
        "expectedUserStateRevision": 1, "expectedCurrentFiltersRevision": revision,
        "id": view["id"], "expectedViewRevision": view["revision"],
    })
}

fn library_item<'a>(library: &'a Value, view: &Value) -> &'a Value {
    library["views"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["definition"]["id"] == view["id"])
        .unwrap()
}

fn bootstrap_view<'a>(bootstrap: &'a Value, view: &Value) -> &'a Value {
    bootstrap["state"]["savedViews"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == view["id"])
        .unwrap()
}

fn assert_compatible(content: &Value, filters: &Value) {
    assert_eq!(content["status"], "COMPATIBLE", "{content}");
    assert_eq!(&content["filters"], filters);
}

// The wire IDs are literal expectations, independent of the implementation's field mapping.
fn dynamic_fields() -> [(&'static str, &'static str, Value); 8] {
    [
        ("subjects", "FLT-C03", json!(["640"])),
        ("courseNumberBands", "FLT-C05", json!([300])),
        ("levels", "FLT-C06", json!(["UG"])),
        ("core", "FLT-C08", json!({"codes": ["NS"], "mode": "ANY"})),
        (
            "keywords",
            "FLT-C04",
            json!(["01:198:111", "01:640:344a", "topology"]),
        ),
        ("instructors", "FLT-S05", json!(["Ada Lovelace"])),
        ("examCodes", "FLT-S09", json!(["Q"])),
        (
            "meetingLocations",
            "FLT-S07",
            json!({"locations": ["BUSCH"], "mode": "ANY_MEETING"}),
        ),
    ]
}

fn all_filters(term: &str) -> Value {
    let mut filters = json!(filter_request_with_nb(term));
    for (field, _, value) in dynamic_fields() {
        filters["values"][field] = value;
    }
    filters
}

// V1 stored keyword text as a string. V2 stored the selected tokens as an array.
fn check_legacy_current(fixture: &Fixture, term: &str, revision: u64, schema: u8) {
    let (keyword, stored) = match schema {
        1 => ("topology", json!("topology")),
        2 => ("01:640:344a", json!(["01:640:344a"])),
        _ => unreachable!(),
    };
    let mut expected = all_filters(term);
    // FLT-C05 represented exact course numbers before V3. Only its neutral value migrates.
    expected["values"]["courseNumberBands"] = json!([]);
    expected["values"]["keywords"] = json!([keyword]);
    let values = &expected["values"];
    let raw = json!({
        "codecVersion": 1, "schemaVersion": schema,
        "fields": {
            "FLT-C01": term, "FLT-C02": ["NB"], "FLT-C03": values["subjects"], "FLT-C04": stored,
            "FLT-C06": values["levels"], "FLT-C08": values["core"],
            "FLT-S05": values["instructors"], "FLT-S09": values["examCodes"],
            "FLT-S07": if schema == 1 { &values["meetingLocations"]["locations"] } else { &values["meetingLocations"] },
        }
    });
    assert_eq!(
        Connection::open(fixture.running.prepared().paths().database())
            .unwrap()
            .execute(
                "UPDATE personal_current_filters_v1 SET schema_version = ?1, snapshot_json = ?2
         WHERE singleton_id = 1 AND revision = ?3 AND has_value = 1",
                rusqlite::params![schema, raw.to_string(), i64::try_from(revision).unwrap()],
            )
            .unwrap(),
        1
    );
    let current = fixture.http.get(FILTERS);
    assert_eq!(current["revision"], revision);
    assert_compatible(&current["value"]["content"], &expected);
    assert_eq!(
        fixture.http.get(BOOTSTRAP)["state"]["currentFilters"],
        current
    );
    assert_eq!(fixture.http.get(VIEWS)["currentFilters"], current);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_ready_terms_validate_current_filters_and_saved_views_without_loading() {
    let fixture = Fixture::start("five-term-personal").await;
    let http = &fixture.http;
    let registry = fixture.running.prepared().prepared_serving_registry();
    let mut revision = 0;
    let mut views = Vec::new();
    for term in TERMS {
        let filters = all_filters(term);
        http.put_filters(&mut revision, &filters);
        let current = http.get(FILTERS);
        assert_compatible(&current["value"]["content"], &filters);
        assert_eq!(http.get(BOOTSTRAP)["state"]["currentFilters"], current);
        for schema in [1, 2] {
            check_legacy_current(&fixture, term, revision, schema);
        }
        let view = http.create_view(&mut revision, term, &filters);
        assert_compatible(&view["content"], &filters);
        views.push(view);
        assert_unloaded(&registry);
    }

    let library = http.get(VIEWS);
    let bootstrap = http.get(BOOTSTRAP);
    assert_eq!(library["views"].as_array().unwrap().len(), TERMS.len());
    assert_eq!(
        bootstrap["state"]["savedViews"].as_array().unwrap().len(),
        TERMS.len()
    );
    for view in &views {
        assert_eq!(library_item(&library, view)["definition"], *view);
        assert_eq!(bootstrap_view(&bootstrap, view), view);
        // Applying in creation order changes the association on every request.
        assert_eq!(
            library_item(&http.get(VIEWS), view)["matchState"],
            "NOT_APPLIED"
        );
        http.apply(view, &mut revision);
        http.assert_clean(view);
        assert_unloaded(&registry);
    }
    let view = &views[0];
    for (field, stale, code, authoritative) in [
        (
            "expectedUserStateRevision",
            2,
            "USER_STATE_REVISION_CONFLICT",
            1,
        ),
        (
            "expectedCurrentFiltersRevision",
            revision - 1,
            "CURRENT_FILTERS_REVISION_CONFLICT",
            revision,
        ),
        ("expectedViewRevision", 2, "SAVED_VIEW_REVISION_CONFLICT", 1),
    ] {
        let mut command = apply_command(view, revision);
        command[field] = json!(stale);
        let error = http.assert_apply_error(command, 409, code);
        assert_eq!(error["details"][0]["revision"], authoritative);
    }
    assert_eq!(http.get(FILTERS)["revision"], revision);
    http.assert_clean(views.last().unwrap());

    assert_unloaded(&registry);
    fixture.running.shutdown().await.unwrap();
}

fn replace_catalog(writer: &mut OperationalStorage, key: &TermCampusKey) {
    let body = serde_json::to_vec(&[json!({
        "campusCode": "NB", "courseString": "01:750:212", "subject": "750",
        "courseNumber": "212", "title": "Physics", "level": "GR", "coreCodes": ["QQ"],
        "sections": [{
            "campusCode": "NB", "index": "10001", "number": "01", "openStatus": false,
            "instructors": [{"name": "Max Planck"}], "examCode": "F",
            "meetingTimes": [{"meetingModeCode": "92", "campusLocation": "LIVINGSTON"}]
        }]
    })])
    .unwrap();
    let started = "2026-12-05T16:59:59Z";
    let completed = "2026-12-05T17:00:00Z";
    let catalog = normalize_target(
        key.clone(),
        decode_catalog_payload(&body).unwrap(),
        SourceProvenance::from_body("LOCAL_REPLACEMENT_CATALOG", started, &body),
    )
    .unwrap();
    let outcome = writer
        .apply_catalog_refresh(
            to_catalog_refresh_command(&catalog, trace(0xa01), started, completed).unwrap(),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        PublishOutcome::AppliedChanged {
            content_version: 2,
            ..
        }
    ));
}

async fn check_catalog_removal(with_worker: bool) {
    let fixture = Fixture::start("unloaded-catalog-removal").await;
    let http = &fixture.http;
    let prepared = fixture.running.prepared();
    let registry = prepared.prepared_serving_registry();
    let mut revision = 0;
    let mut affected = Vec::new();
    for (field, stable_id, value) in dynamic_fields() {
        // A keyword and each identifier get separate views so that the FTS vocabulary
        // and course-string comparisons each have their own positive and negative apply.
        let cases = if field == "keywords" {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|token| json!([token]))
                .collect()
        } else {
            vec![value]
        };
        for (i, value) in cases.into_iter().enumerate() {
            let mut filters = json!(filter_request_with_nb(MANUAL));
            filters["values"][field] = value;
            let view = http.create_view(&mut revision, &format!("{field} {i}"), &filters);
            http.apply(&view, &mut revision);
            http.assert_clean(&view);
            affected.push((view, stable_id));
        }
    }
    let controls: Vec<_> = TERMS
        .into_iter()
        .filter(|&t| t != MANUAL)
        .map(|term| http.create_view(&mut revision, term, &all_filters(term)))
        .collect();
    assert_unloaded(&registry);

    let key = target(MANUAL);
    let worker = with_worker.then(|| fixture.worker());
    let demand = worker.as_ref().map(PreparedServingRebuildRuntime::demand);
    let mut writer = OperationalStorage::open(prepared.paths().database()).unwrap();
    let ticket = demand
        .as_ref()
        .map(|d| d.begin_target_publication(key.clone()).unwrap());
    replace_catalog(&mut writer, &key);
    let hold = worker
        .as_ref()
        .map(|_| HeldMutex::hold(prepared.operational().refresh_storage()));
    if let Some(ticket) = ticket {
        ticket.commit();
    }

    // The Catalog commit advances the version before the matching Open success.
    // Observe both SQLite commits while the worker cannot publish a new generation.
    for ready in [false, true] {
        if ready {
            let ticket = demand
                .as_ref()
                .map(|d| d.begin_open_publication(key.clone()).unwrap());
            publish_fixture_open_attempt(
                &mut writer,
                &key,
                2,
                2,
                calendar_now() + time::Duration::seconds(2),
            );
            if let Some(ticket) = ticket {
                ticket.commit();
            }
        }
        let state = writer.complete_target_snapshot_state(&key).unwrap();
        assert_eq!(state.catalog_content_version, 2);
        assert_eq!(
            state.open_catalog_content_version,
            if ready { 2 } else { 1 }
        );
        assert_eq!(state.ready, ready);
        if with_worker {
            assert!(matches!(
                registry.snapshot(),
                Err(PreparedServingError::SnapshotRebuilding)
            ));
        }
        let before = http.get(FILTERS);
        let library = http.get(VIEWS);
        let bootstrap = http.get(BOOTSTRAP);
        for (view, id) in &affected {
            http.assert_apply_error(
                apply_command(view, revision),
                422,
                "SAVED_VIEW_INCOMPATIBLE",
            );
            let (id, code) = if ready {
                (*id, "DYNAMIC_VALUE_UNAVAILABLE")
            } else {
                ("FLT-C02", "SCOPE_UNAVAILABLE")
            };
            let item = library_item(&library, view);
            let content = &item["definition"]["content"];
            assert_eq!(item["matchState"], "REVIEW_REQUIRED");
            assert_eq!(content["status"], "REVIEW_REQUIRED");
            assert_eq!(
                content["reasons"],
                json!([{"stableId": id, "code": code}]),
                "{view}"
            );
            assert_eq!(&bootstrap_view(&bootstrap, view)["content"], content);
        }
        assert_eq!(http.get(FILTERS), before);
        for view in &controls {
            assert_eq!(library_item(&library, view)["definition"], *view);
            assert_eq!(bootstrap_view(&bootstrap, view), view);
            http.apply(view, &mut revision);
            http.assert_clean(view);
        }
        assert_eq!(registry.residency_metrics().unwrap().term_builds_started, 0);
    }
    drop(writer);
    if let Some(hold) = hold {
        hold.release();
    }
    registry
        .snapshot_within(LOCAL_PREPARED_ADMISSION_WAIT)
        .unwrap();
    assert_unloaded(&registry);
    if let Some(worker) = worker {
        worker.shutdown().await;
    }
    fixture.running.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unloaded_catalog_removal_rejects_each_field_without_a_rebuild_worker() {
    check_catalog_removal(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unloaded_catalog_removal_rejects_each_field_with_the_rebuild_worker_paused() {
    check_catalog_removal(true).await;
}

fn query_term(http: &LocalHttp, term: &str, path: &str) {
    let filters = filter_request_with_nb(term);
    match path {
        PRODUCT_COURSE_SEARCH_PATH => {
            let data = http.ok(
                "POST",
                path,
                json!(CourseQueryRequestV1 {
                    filters,
                    page: Default::default(),
                    sort: Default::default(),
                }),
            );
            assert_eq!(data["items"][0]["group"]["key"]["term"], term, "{data}");
        }
        PRODUCT_SECTION_SEARCH_PATH => {
            let data = http.ok(
                "POST",
                path,
                json!(SectionQueryRequestV1 {
                    filters,
                    page: Default::default(),
                    sort: Default::default(),
                }),
            );
            assert_eq!(
                data["items"][0]["section"]["section"]["key"]["term"], term,
                "{data}"
            );
        }
        PRODUCT_FILTER_OPTIONS_PATH => {
            let key = target(term);
            let data = http.ok(
                "POST",
                path,
                json!(FilterOptionsRequestV2 {
                    contract_version: QUERY_CONTRACT_VERSION,
                    term: key.term().clone(),
                    campuses: vec![key.campus().clone()],
                    field: FilterOptionsFieldV2::Instructor,
                    query: Some("Ada".into()),
                    limit: Some(10),
                }),
            );
            assert_eq!(data["targetVersions"][0]["target"], json!(key), "{data}");
            assert_eq!(data["options"][0]["value"], "Ada Lovelace", "{data}");
        }
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy, Debug)]
enum Publication {
    Catalog,
    Open,
}

impl Publication {
    fn commit(self, demand: &PreparedServingRebuildDemand, key: &TermCampusKey) {
        match self {
            Self::Catalog => demand
                .begin_target_publication(key.clone())
                .unwrap()
                .commit(),
            Self::Open => demand.begin_open_publication(key.clone()).unwrap().commit(),
        }
    }
}

fn promptly<T>(path: &str, operation: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = operation();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "{path} took {elapsed:?}"
    );
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_catalog_and_open_tickets_allow_personal_http_before_and_after_switch() {
    let fixture = Fixture::start("inactive-term-tickets").await;
    let prepared = fixture.running.prepared();
    let registry = prepared.prepared_serving_registry();
    let worker = fixture.worker();
    let http = &fixture.http;
    let mut revision = 0;
    let healthy = http.create_view(&mut revision, "Winter", &all_filters(NEXT));
    for inactive in [MANUAL, CURRENT] {
        if inactive == CURRENT {
            query_term(http, MANUAL, PRODUCT_COURSE_SEARCH_PATH);
        }
        let expected_resident = (inactive == CURRENT).then(|| target(MANUAL).term().clone());
        assert_eq!(
            registry.snapshot().unwrap().resident_term(),
            expected_resident.as_ref()
        );
        let builds = registry.residency_metrics().unwrap().term_builds_started;
        assert_eq!(builds, u64::from(expected_resident.is_some()));
        for kind in [Publication::Catalog, Publication::Open] {
            let hold = HeldMutex::hold(prepared.operational().refresh_storage());
            kind.commit(&worker.demand(), &target(inactive));
            assert!(matches!(
                registry.snapshot(),
                Err(PreparedServingError::SnapshotRebuilding)
            ));
            let bootstrap = promptly(BOOTSTRAP, || http.get(BOOTSTRAP));
            let current = promptly(FILTERS, || http.get(FILTERS));
            let library = promptly(VIEWS, || http.get(VIEWS));
            assert_eq!(bootstrap_view(&bootstrap, &healthy), &healthy);
            assert_eq!(library_item(&library, &healthy)["definition"], healthy);
            assert_eq!(bootstrap["state"]["currentFilters"], current);
            promptly(APPLY, || http.apply(&healthy, &mut revision));
            http.assert_clean(&healthy);
            assert_eq!(registry.snapshot_wait_timeouts(), 0);
            assert_eq!(
                registry.residency_metrics().unwrap().term_builds_started,
                builds
            );
            hold.release();
            let snapshot = registry
                .snapshot_within(LOCAL_PREPARED_ADMISSION_WAIT)
                .unwrap();
            assert_eq!(snapshot.resident_term(), expected_resident.as_ref());
        }
    }
    worker.shutdown().await;
    fixture.running.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_catalog_and_open_tickets_park_bootstrap_and_time_out_before_the_primary_lock() {
    let fixture = Fixture::start("active-term-tickets").await;
    let http = &fixture.http;
    let prepared = fixture.running.prepared();
    let registry = prepared.prepared_serving_registry();
    let worker = fixture.worker();
    let mut timeouts = 0;
    for active in [CURRENT, MANUAL] {
        if active == MANUAL {
            query_term(http, MANUAL, PRODUCT_COURSE_SEARCH_PATH);
            assert_eq!(
                registry.snapshot().unwrap().resident_term(),
                Some(target(MANUAL).term())
            );
        }
        for kind in [Publication::Open, Publication::Catalog] {
            let hold = HeldMutex::hold(prepared.operational().refresh_storage());
            kind.commit(&worker.demand(), &target(active));
            let client = http.clone();
            let mut bootstrap = tokio::task::spawn_blocking(move || client.get(BOOTSTRAP));
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut bootstrap)
                    .await
                    .is_err(),
                "{active} {kind:?}: bootstrap returned while the ticket was held"
            );
            let primary = HeldMutex::hold(prepared.operational().database());
            assert!(primary.acquired_after < Duration::from_millis(500));
            hold.release();
            registry
                .snapshot_within(LOCAL_PREPARED_ADMISSION_WAIT)
                .unwrap();
            assert!(!bootstrap.is_finished());
            primary.release();
            assert_eq!(bootstrap.await.unwrap()["mode"], "LOCAL");
            assert_eq!(registry.snapshot_wait_timeouts(), timeouts);

            let hold = HeldMutex::hold(prepared.operational().refresh_storage());
            kind.commit(&worker.demand(), &target(active));
            // The request can return its admission timeout even when the primary database
            // is locked for the entire request. Allow the client to outlive that timeout.
            let primary = HeldMutex::hold(prepared.operational().database());
            let start = Instant::now();
            let response = request_with_timeout(
                http.authority(),
                &format!("GET {BOOTSTRAP}"),
                &http.origin,
                &http.nonce,
                "",
                LOCAL_PREPARED_ADMISSION_WAIT + Duration::from_secs(3),
            );
            assert_eq!(status(&response), 503, "{active} {kind:?}: {response}");
            assert_eq!(response_json(&response)["error"]["code"], "STORAGE_BUSY");
            assert!(start.elapsed() >= LOCAL_PREPARED_ADMISSION_WAIT);
            timeouts += 1;
            assert_eq!(registry.snapshot_wait_timeouts(), timeouts);
            primary.release();
            hold.release();
            registry
                .snapshot_within(LOCAL_PREPARED_ADMISSION_WAIT)
                .unwrap();
        }
        if active == CURRENT {
            assert_unloaded(&registry);
        }
    }
    worker.shutdown().await;
    fixture.running.shutdown().await.unwrap();
}

#[derive(Debug, Eq, PartialEq)]
struct WatchStamp {
    id: String,
    revision: u64,
    epoch: u64,
}

fn watch_stamps(state: &Value, sections: &[SectionKey; 3]) -> [WatchStamp; 3] {
    assert_eq!(state["entries"].as_array().unwrap().len(), 3);
    sections.each_ref().map(|section| {
        let entry = desired_entry(state, section).unwrap();
        assert!(is_armed(state, entry), "{entry}");
        WatchStamp {
            id: entry["materialized"]["activeWatchId"]
                .as_str()
                .unwrap()
                .to_owned(),
            revision: entry["revision"].as_u64().unwrap(),
            epoch: entry["materializationEpoch"].as_u64().unwrap(),
        }
    })
}

fn assert_watches_unchanged(
    http: &LocalHttp,
    watch: &SharedWatchSocket,
    sections: &[SectionKey; 3],
    stamps: &[WatchStamp; 3],
) {
    assert_eq!(watch.total_active_watch_count(), 3);
    assert_eq!(http.get(BOOTSTRAP)["state"]["activeWatchCount"], 3);
    assert_eq!(
        &watch_stamps(&http.get(LOCAL_DESIRED_WATCH_PATH), sections),
        stamps
    );
}

fn publish_and_read_all(
    watch: &SharedWatchSocket,
    socket: &mut TcpStream,
    sections: &[SectionKey; 3],
    stamps: &[WatchStamp; 3],
    sequence: u64,
) {
    for (i, (section, stamp)) in sections.iter().zip(stamps).enumerate() {
        let mut observation = open_observation_for(section);
        let ordinal = sequence * u64::try_from(sections.len()).unwrap() + u64::try_from(i).unwrap();
        observation.observation_id = trace(0xb00 + ordinal);
        observation.refresh_observation_id = trace(0xc00 + ordinal);
        observation.pull_sequence = sequence.try_into().unwrap();
        observation.catalog_content_version = 1.try_into().unwrap();
        observation.observed_at =
            calendar_now() + time::Duration::seconds(sequence.try_into().unwrap());
        observation.counter_snapshot.rutgers_day = "2026-12-05".to_owned().try_into().unwrap();
        let expected = json!(observation);
        assert!(
            !watch.publish(observation).unwrap(),
            "new observation reported as a replay"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "missing observation {expected}");
            let frame: Value = serde_json::from_str(&read_websocket_text(socket)).unwrap();
            let event = &frame["payload"];
            assert_ne!(event["type"], "WATCH_STOPPED", "{event}");
            let fanout = &event["fanout"];
            if fanout["observation"]["observationId"] == expected["observationId"] {
                assert_eq!(event["type"], "OPEN_OBSERVATION");
                assert_eq!(fanout["activeWatchId"], stamp.id);
                assert_eq!(fanout["observation"], expected);
                break;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_term_watches_keep_their_identity_and_delivery_across_switches_with_full_wal_backfill()
 {
    let fixture = Fixture::start("three-term-watches-wal").await;
    let http = &fixture.http;
    let registry = fixture.running.prepared().prepared_serving_registry();
    let mut revision = 0;
    let filters = all_filters(MANUAL);
    http.put_filters(&mut revision, &filters);
    assert_compatible(&http.get(FILTERS)["value"]["content"], &filters);
    for schema in [1, 2] {
        check_legacy_current(&fixture, MANUAL, revision, schema);
    }
    let valid = http.create_view(&mut revision, "Topology", &filters);
    let mut missing = filters;
    missing["values"]["keywords"] = json!(["absentkeyword"]);
    let invalid = http.create_view(&mut revision, "Missing keyword", &missing);
    http.apply(&valid, &mut revision);
    http.assert_clean(&valid);
    http.assert_apply_error(
        apply_command(&invalid, revision),
        422,
        "SAVED_VIEW_INCOMPATIBLE",
    );
    fixture.checkpoint_after_settings_write().await;
    assert_unloaded(&registry);

    let watch = fixture.running.prepared().watch_socket();
    let mut socket = open_watch_socket(http.authority(), &http.origin, &http.nonce);
    let sections = [CURRENT, NEXT, THIRD].map(|term| {
        SectionKey::try_new(
            term,
            support::FIXTURE_CAMPUS,
            support::FIXTURE_SECTION_INDEX,
        )
        .unwrap()
    });
    let generation = http.get(LOCAL_DESIRED_WATCH_PATH)["authorityGeneration"]
        .as_u64()
        .unwrap();
    for (i, section) in sections.iter().enumerate() {
        let (status, receipt) = put_desired_watch(
            http.authority(),
            &http.origin,
            &http.nonce,
            section,
            Some(watch_policy()),
            0,
            generation,
            trace(0xd00 + u64::try_from(i).unwrap()),
        );
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["outcome"], "COMMITTED");
    }
    let armed = desired_watch_until(http.authority(), &http.origin, &http.nonce, |state| {
        sections
            .iter()
            .all(|section| desired_entry(state, section).is_some_and(|e| is_armed(state, e)))
    })
    .await;
    let stamps = watch_stamps(&armed, &sections);
    assert_eq!(
        stamps
            .iter()
            .map(|stamp| &stamp.id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    assert_watches_unchanged(http, &watch, &sections, &stamps);
    publish_and_read_all(&watch, &mut socket, &sections, &stamps, 2);
    assert_unloaded(&registry);

    // A different real query endpoint selects each successive resident term.
    let paths = [
        PRODUCT_COURSE_SEARCH_PATH,
        PRODUCT_SECTION_SEARCH_PATH,
        PRODUCT_FILTER_OPTIONS_PATH,
    ];
    for (i, term) in [CURRENT, NEXT, THIRD, MANUAL].into_iter().enumerate() {
        for j in 0..paths.len() {
            query_term(http, term, paths[(i + j) % paths.len()]);
            assert_eq!(
                registry.snapshot().unwrap().resident_term(),
                Some(target(term).term())
            );
            assert_watches_unchanged(http, &watch, &sections, &stamps);
        }
    }
    publish_and_read_all(&watch, &mut socket, &sections, &stamps, 3);
    assert_watches_unchanged(http, &watch, &sections, &stamps);
    {
        let snapshot = registry.snapshot().unwrap();
        assert_eq!(snapshot.resident_term(), Some(target(MANUAL).term()));
        assert!(!snapshot.is_resident(&target(CURRENT)));
        assert!(!snapshot.is_resident(&target(NEXT)));
        assert!(!snapshot.is_resident(&target(THIRD)));
    }
    assert_eq!(registry.residency_metrics().unwrap().term_builds_started, 4);
    fixture.checkpoint_after_settings_write().await;
    drop(socket);
    drop(watch);
    fixture.running.shutdown().await.unwrap();
}
