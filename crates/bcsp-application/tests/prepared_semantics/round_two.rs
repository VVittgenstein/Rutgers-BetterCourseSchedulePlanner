use super::review::fixed_worker;
use super::*;

fn discovery_request() -> ExtensionRequest {
    request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    )
}

fn non_keyword_validation(target: &TermCampusKey) -> ExtensionRequest {
    request(
        PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
        DynamicFilterValidationRequestV3::new(filters(target, None)),
    )
}

fn check_nb_v2(routes: &Routes, nb: &TermCampusKey) {
    let queries = four_queries(nb, "01:640:221", &new_section(nb));
    assert_eq!(
        success(routes, &queries[0])["items"][0]["group"]["key"]["courseString"],
        "01:640:221"
    );
    for req in &queries[1..] {
        success(routes, req);
    }
    for req in [
        options_request(nb, FilterOptionsFieldV2::CourseLevel),
        non_keyword_validation(nb),
    ] {
        assert_eq!(
            success(routes, &req)["targetVersions"][0]["contentVersion"],
            2
        );
    }
}

#[tokio::test]
async fn verified_global_selector_releases_nb_v2_while_damaged_nk_recovers() {
    let (f, [nb, nk, fall]) = three_targets();
    let path = fixture_database(&f);
    let routes = f.routes.with_prepared_admission_wait(WAIT);
    let registry = routes.prepared_serving_registry();
    // A single-thread executor queues all three commits before the worker starts.
    // Keep its second build paused until every first-generation result is checked.
    let (resume, paused) = mpsc::channel();
    let paused = Arc::new(Mutex::new(paused));
    let cycles = Arc::new(AtomicUsize::new(0));
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        f.storage.clone(),
        move || {
            if cycles.fetch_add(1, Ordering::Relaxed) == 1 {
                paused.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            fixed_public_policy().refresh_policy()
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
        FixedClock(window_now()),
    );
    let demand = worker.demand();
    let global = demand.begin_publication().unwrap();
    let bad = demand.begin_target_publication(nk.clone()).unwrap();
    let good = demand.begin_target_publication(nb.clone()).unwrap();
    let hash = {
        let mut db = f.storage.lock().unwrap();
        replace_ready_catalog(&mut db, &nb);
        db.apply_catalog_refresh(
            replacement(&nk, 60),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
        publish_open_with_suffix(&mut db, &nk, &new_section(&nk), 2, 61, 62);
        publish_discovery_targets(
            &mut db,
            &[("72026", true), ("92026", true)],
            &[
                ("72026", "NB", true),
                ("72026", "NK", true),
                ("92026", "NB", false),
            ],
            70,
        );
        db.target_state(&nk)
            .unwrap()
            .unwrap()
            .accepted_semantic_sha256
            .unwrap()
    };
    forge_catalog_hash(&path, &nk);
    good.commit();
    bad.commit();
    global.commit();
    let healthy = nb.clone();
    let routes = tokio::task::spawn_blocking(move || {
        check_nb_v2(&routes, &healthy);
        routes.with_prepared_admission_wait(Duration::ZERO)
    })
    .await
    .unwrap();
    for req in [
        discovery_request(),
        search_request(filters(&nk, None)),
        search_request(filters(&nb, Some("topaz"))),
    ] {
        assert_blocked(&routes, &req);
    }
    let terms = success(
        &routes,
        &options_request(&nb, FilterOptionsFieldV2::Keyword),
    );
    assert!(
        terms["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["value"] == "topaz")
    );
    success(&routes, &validation_request(&nb));
    Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE catalog_targets SET accepted_semantic_hash=? WHERE target_id='72026/NK'",
            [hash],
        )
        .unwrap();
    resume.send(()).unwrap();
    tokio::task::spawn_blocking(move || await_rebuild(&registry))
        .await
        .unwrap();
    let selector: CatalogDiscoveryResponseV1 =
        success_data(&routes.handle(discovery_request()), "recovered selector");
    assert!(!selector.targets.iter().any(|t| t.key == fall));
    for key in [&nb, &nk] {
        assert_eq!(
            success(&routes, &search_request(filters(key, Some("topaz"))))["page"]["total"],
            1
        );
    }
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_selector_keeps_the_global_receipt_until_repair() {
    let (f, [nb, _, _]) = three_targets();
    let path = fixture_database(&f);
    let raw = Connection::open(path).unwrap();
    let (id, stamp): (String, String) = raw
        .query_row(
            "SELECT source_version_id,observed_at FROM catalog_discovery_source_versions
        JOIN catalog_discovery_observation_sources USING(source_version_id)
        WHERE observation_id=(SELECT last_success_observation_id FROM catalog_discovery_state)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let (attempt, observed) = mpsc::channel();
    let routes = f.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        f.storage.clone(),
        move || {
            attempt.send(()).unwrap();
            fixed_public_policy().refresh_policy()
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
        FixedClock(window_now()),
    );
    let ticket = worker.demand().begin_publication().unwrap();
    raw.execute("UPDATE catalog_discovery_source_versions SET observed_at='invalid-time' WHERE source_version_id=?",[&id]).unwrap();
    ticket.commit();
    observed.recv_timeout(WAIT).unwrap();
    observed
        .recv_timeout(WAIT)
        .expect("global receipt is retried after failed selector verification");
    assert_blocked(&routes, &search_request(filters(&nb, None)));
    assert_blocked(&routes, &discovery_request());
    raw.execute(
        "UPDATE catalog_discovery_source_versions SET observed_at=?1 WHERE source_version_id=?2",
        rusqlite::params![stamp, id],
    )
    .unwrap();
    drop(raw);
    await_rebuild(&registry);
    success(&routes, &search_request(filters(&nb, None)));
    success(&routes, &discovery_request());
    worker.shutdown().await;
}

#[derive(Clone, Copy)]
enum FtsFault {
    Fingerprint,
    Owner,
    Table,
}

fn fts_row(raw: &Connection, target_id: &str) -> (i64, String) {
    raw.query_row(
        "SELECT rowid,fingerprint FROM catalog_course_fts WHERE target_id=?",
        [target_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

async fn check_fts_recovery(fault: FtsFault) {
    let (f, [nb, nk, _]) = three_targets();
    let path = fixture_database(&f);
    let routes = f.routes.with_prepared_admission_wait(WAIT);
    let registry = routes.prepared_serving_registry();
    let worker = fixed_worker(&f.storage, &routes);
    let good = worker
        .demand()
        .begin_target_publication(nb.clone())
        .unwrap();
    replace_ready_catalog(&mut f.storage.lock().unwrap(), &nb);
    let raw = Connection::open(path).unwrap();
    let (row, fingerprint) = fts_row(&raw, "72026/NK");
    match fault {
        FtsFault::Fingerprint => {
            raw.execute(
                "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE rowid=?",
                [row],
            )
            .unwrap();
        }
        FtsFault::Owner => {
            raw.execute(
                "UPDATE catalog_course_fts SET target_id='unassigned' WHERE rowid=?",
                [row],
            )
            .unwrap();
        }
        FtsFault::Table => {
            raw.execute_batch("ALTER TABLE catalog_course_fts RENAME TO saved_course_fts")
                .unwrap();
        }
    }
    assert!(routes.rebuild_prepared_serving_snapshot().is_err());
    good.commit();
    check_nb_v2(&routes, &nb);
    let routes = routes.with_prepared_admission_wait(Duration::ZERO);
    assert_blocked(&routes, &search_request(filters(&nb, Some("topaz"))));
    match fault {
        FtsFault::Fingerprint => {
            assert_blocked(&routes, &discovery_request());
            assert_blocked(&routes, &search_request(filters(&nk, None)));
            let words = success(
                &routes,
                &options_request(&nb, FilterOptionsFieldV2::Keyword),
            );
            assert!(
                words["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["value"] == "topaz")
            );
            success(&routes, &validation_request(&nb));
            raw.execute(
                "UPDATE catalog_course_fts SET fingerprint=?1 WHERE rowid=?2",
                rusqlite::params![fingerprint, row],
            )
            .unwrap();
        }
        FtsFault::Owner | FtsFault::Table => {
            assert_blocked(
                &routes,
                &options_request(&nb, FilterOptionsFieldV2::Keyword),
            );
            assert_blocked(&routes, &validation_request(&nb));
            success(&routes, &search_request(filters(&nk, None)));
            success(&routes, &discovery_request());
            if matches!(fault, FtsFault::Owner) {
                raw.execute(
                    "UPDATE catalog_course_fts SET target_id='72026/NK' WHERE rowid=?",
                    [row],
                )
                .unwrap();
            } else {
                raw.execute_batch("ALTER TABLE saved_course_fts RENAME TO catalog_course_fts")
                    .unwrap();
            }
        }
    }
    drop(raw);
    await_rebuild(&registry);
    for (key, term) in [(&nb, "topaz"), (&nk, "computer")] {
        assert_eq!(
            success(&routes, &search_request(filters(key, Some(term))))["page"]["total"],
            1
        );
        success(
            &routes,
            &options_request(key, FilterOptionsFieldV2::Keyword),
        );
        success(&routes, &validation_request(key));
    }
    success(&routes, &discovery_request());
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_fts_fingerprint_gates_only_its_owner_and_global_rankings() {
    check_fts_recovery(FtsFault::Fingerprint).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unassigned_fts_row_publishes_catalog_and_retries_keyword_capabilities() {
    check_fts_recovery(FtsFault::Owner).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_fts_table_publishes_catalog_and_recovers_after_repair() {
    check_fts_recovery(FtsFault::Table).await;
}

fn paused_scan_worker(
    storage: &Arc<Mutex<OperationalStorage>>,
    routes: &Routes,
) -> (PreparedServingRebuildRuntime, impl Fn() -> mpsc::Sender<()>) {
    // Pause immediately before each scan. Reaching the next retry proves the
    // previous publication has processed its tickets before the routes are read.
    let (started, scans) = mpsc::channel();
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        storage.clone(),
        move || {
            let (resume, wait) = mpsc::channel::<()>();
            started.send(resume).unwrap();
            wait.recv_timeout(WAIT).unwrap();
            fixed_public_policy().refresh_policy()
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        routes.prepared_serving_registry(),
        FixedClock(window_now()),
    );
    (worker, move || {
        scans.recv_timeout(WAIT).expect("expected a worker scan")
    })
}

async fn check_known_fts_damage_during_incomplete_scan(interrupt_scan: &str, restore_scan: &str) {
    let (f, [nb, nk, _]) = three_targets();
    let raw = Connection::open(fixture_database(&f)).unwrap();
    let (row, fingerprint) = fts_row(&raw, "72026/NK");
    let routes = f.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let (worker, next_scan) = paused_scan_worker(&f.storage, &routes);
    let ticket = worker
        .demand()
        .begin_target_publication(nb.clone())
        .unwrap();
    replace_ready_catalog(&mut f.storage.lock().unwrap(), &nb);
    raw.execute(
        "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE rowid=?",
        [row],
    )
    .unwrap();
    ticket.commit();
    next_scan().send(()).unwrap();

    let nk_courses = search_request(filters(&nk, None));
    let discovery = discovery_request();
    let ranked = search_request(filters(&nb, Some("topaz")));
    let words = options_request(&nb, FilterOptionsFieldV2::Keyword);
    let check_isolation = || {
        assert_blocked(&routes, &nk_courses);
        assert_blocked(&routes, &discovery);
        assert_blocked(&routes, &ranked);
        check_nb_v2(&routes, &nb);
    };
    let retry = next_scan();
    check_isolation();
    success(&routes, &words);

    raw.execute_batch(interrupt_scan).unwrap();
    retry.send(()).unwrap();
    let retry = next_scan();
    check_isolation();
    assert_blocked(&routes, &words);
    assert_blocked(&routes, &validation_request(&nb));

    raw.execute_batch(restore_scan).unwrap();
    retry.send(()).unwrap();
    let retry = next_scan();
    check_isolation();
    let terms = success(&routes, &words);
    assert!(
        terms["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["value"] == "topaz")
    );
    success(&routes, &validation_request(&nb));

    raw.execute(
        "UPDATE catalog_course_fts SET fingerprint=?1 WHERE rowid=?2",
        rusqlite::params![fingerprint, row],
    )
    .unwrap();
    retry.send(()).unwrap();
    await_rebuild(&registry);
    success(&routes, &nk_courses);
    success(&routes, &discovery);
    assert_eq!(success(&routes, &ranked)["page"]["total"], 1);
    assert_eq!(
        success(&routes, &search_request(filters(&nk, Some("computer"))))["page"]["total"],
        1
    );
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_fts_table_keeps_the_damaged_targets_recovery_ticket() {
    check_known_fts_damage_during_incomplete_scan(
        "ALTER TABLE catalog_course_fts RENAME TO saved_course_fts",
        "ALTER TABLE saved_course_fts RENAME TO catalog_course_fts",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unassigned_fts_row_keeps_the_damaged_targets_recovery_ticket() {
    check_known_fts_damage_during_incomplete_scan(
        "UPDATE catalog_course_fts SET target_id='unassigned' WHERE target_id='72026/NK' AND fingerprint='invalid'",
        "UPDATE catalog_course_fts SET target_id='72026/NK' WHERE target_id='unassigned'",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_fts_keeps_a_damaged_targets_ticket_across_term_windows() {
    let f = fixture();
    let nb = target_key("92026", "NB");
    // Spring 2027 enters the three-term Public window in September (offset +3 to +2).
    let nk = target_key("12027", "NK");
    publish_discovery_targets(
        &mut f.storage.lock().unwrap(),
        &[("92026", true), ("12027", true)],
        &[("92026", "NB", true), ("12027", "NK", true)],
        20,
    );
    publish_ready_target(&f.storage, &nb, 21);
    publish_ready_target(&f.storage, &nk, 24);
    let raw = Connection::open(fixture_database(&f)).unwrap();
    let (row, fingerprint) = fts_row(&raw, "12027/NK");
    let now = Arc::new(Mutex::new(window_now()));
    let clock = {
        let now = now.clone();
        move || *now.lock().unwrap()
    };
    let routes = SharedProductRoutes::new_with_service_status(
        f.storage.clone(),
        SharedRuntimeContext::new(
            OpenCounterAudience::Public,
            clock.clone(),
            fixed_public_policy(),
        ),
        f.routes.open_runtime(),
        f.status.clone(),
    )
    .with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        f.storage.clone(),
        fixed_public_policy(),
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
        clock,
    );
    let demand = worker.demand();
    let discovery = discovery_request();
    let nb_courses = search_request(filters(&nb, None));
    let nk_courses = search_request(filters(&nk, None));
    let nb_words = options_request(&nb, FilterOptionsFieldV2::Keyword);
    let status = |req: &ExtensionRequest| routes.handle(req.clone()).status();
    let wait_for = async |req: &ExtensionRequest, expected: u16| {
        tokio::time::timeout(WAIT, async {
            while status(req) != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} did not return {expected}", req.path()));
    };
    let discovered = || {
        let data: CatalogDiscoveryResponseV1 =
            success_data(&routes.handle(discovery.clone()), "discovery");
        data.targets
            .into_iter()
            .map(|target| target.key)
            .collect::<BTreeSet<_>>()
    };
    let unavailable = |req: &ExtensionRequest| {
        assert_api_error(
            &routes.handle(req.clone()),
            503,
            ApiErrorCode::UpstreamUnavailable,
            &[],
            req.path(),
        );
    };
    assert_eq!(discovered(), BTreeSet::from([nb.clone()]));

    let first = demand.begin_publication().unwrap();
    raw.execute(
        "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE rowid=?",
        [row],
    )
    .unwrap();
    first.commit();
    wait_for(&nb_courses, 200).await;
    unavailable(&discovery);
    assert_eq!(status(&nb_words), 200);

    raw.execute_batch("ALTER TABLE catalog_course_fts RENAME TO saved_course_fts")
        .unwrap();
    // NB's dictionary becomes unavailable only after the July retry publishes the table failure.
    wait_for(&nb_words, 503).await;
    assert_eq!(status(&nb_courses), 200);
    unavailable(&discovery);
    let window_change = demand.begin_publication().unwrap();
    *now.lock().unwrap() = time::macros::datetime!(2026-09-15 12:00 UTC);
    window_change.commit();
    // The global ticket holds NB until a build in the September window publishes.
    wait_for(&nb_courses, 200).await;
    unavailable(&nk_courses);
    unavailable(&discovery);
    unavailable(&nb_words);

    raw.execute_batch("ALTER TABLE saved_course_fts RENAME TO catalog_course_fts")
        .unwrap();
    wait_for(&nb_words, 200).await;
    unavailable(&nk_courses);
    unavailable(&discovery);
    assert_eq!(status(&nb_courses), 200);

    raw.execute(
        "UPDATE catalog_course_fts SET fingerprint=?1 WHERE rowid=?2",
        rusqlite::params![fingerprint, row],
    )
    .unwrap();
    await_rebuild(&registry);
    for key in [&nb, &nk] {
        assert_eq!(status(&search_request(filters(key, None))), 200);
        assert_eq!(status(&search_request(filters(key, Some("computer")))), 200);
    }
    assert_eq!(discovered(), BTreeSet::from([nb, nk]));
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repaired_catalog_recovers_while_the_fts_table_is_unreadable() {
    let (f, [nb, nk, _]) = three_targets();
    let path = fixture_database(&f);
    let raw = Connection::open(&path).unwrap();
    let hash: String = raw
        .query_row(
            "SELECT accepted_semantic_hash FROM catalog_targets WHERE target_id='72026/NK'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let routes = f.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let (worker, next_scan) = paused_scan_worker(&f.storage, &routes);
    let ticket = worker
        .demand()
        .begin_target_publication(nb.clone())
        .unwrap();
    replace_ready_catalog(&mut f.storage.lock().unwrap(), &nb);
    forge_catalog_hash(&path, &nk);
    ticket.commit();
    next_scan().send(()).unwrap();

    let nk_courses = search_request(filters(&nk, None));
    let discovery = discovery_request();
    let retry = next_scan();
    assert_blocked(&routes, &nk_courses);
    assert_blocked(&routes, &discovery);
    check_nb_v2(&routes, &nb);
    success(
        &routes,
        &options_request(&nb, FilterOptionsFieldV2::Keyword),
    );

    assert_eq!(
        raw.execute(
            "UPDATE catalog_targets SET accepted_semantic_hash=? WHERE target_id='72026/NK'",
            [hash],
        )
        .unwrap(),
        1
    );
    raw.execute_batch("ALTER TABLE catalog_course_fts RENAME TO saved_course_fts")
        .unwrap();
    retry.send(()).unwrap();
    let retry = next_scan();
    success(&routes, &nk_courses);
    success(&routes, &discovery);
    check_nb_v2(&routes, &nb);
    for (key, word) in [(&nk, "computer"), (&nb, "topaz")] {
        assert_blocked(&routes, &search_request(filters(key, Some(word))));
        assert_blocked(
            &routes,
            &options_request(key, FilterOptionsFieldV2::Keyword),
        );
    }

    raw.execute_batch("ALTER TABLE saved_course_fts RENAME TO catalog_course_fts")
        .unwrap();
    retry.send(()).unwrap();
    await_rebuild(&registry);
    success(&routes, &nk_courses);
    success(&routes, &discovery);
    check_nb_v2(&routes, &nb);
    for (key, word) in [(&nk, "computer"), (&nb, "topaz")] {
        assert_eq!(
            success(&routes, &search_request(filters(key, Some(word))))["page"]["total"],
            1
        );
        success(
            &routes,
            &options_request(key, FilterOptionsFieldV2::Keyword),
        );
    }
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_freshness_overflow_isolates_nk_while_nb_v2_publishes() {
    let (f, [nb, nk, fall]) = three_targets();
    let raw = Connection::open(fixture_database(&f)).unwrap();
    let set_completion = |stamp: &str| {
        assert_eq!(
            raw.execute(
                "UPDATE open_pull_attempts SET completed_at=? WHERE attempt_id=(
                 SELECT lkg_attempt_id FROM open_batch_state WHERE target_id='72026/NK')",
                [stamp],
            )
            .unwrap(),
            1
        );
    };
    let routes = f.routes.with_prepared_admission_wait(WAIT);
    let registry = routes.prepared_serving_registry();
    let worker = fixed_worker(&f.storage, &routes);
    let ticket = worker
        .demand()
        .begin_target_publication(nb.clone())
        .unwrap();
    replace_ready_catalog(&mut f.storage.lock().unwrap(), &nb);
    set_completion("9999-12-31T23:59:58Z");
    assert!(matches!(
        routes.rebuild_prepared_serving_snapshot(),
        Err(PreparedServingError::Runtime(bcsp_application::SharedRuntimeError::OpenProjection {
            target,
            source: bcsp_open::OpenProjectionError::Freshness(bcsp_open::OpenFreshnessError::TimestampOverflow),
        })) if target == nk
    ));
    ticket.commit();
    check_nb_v2(&routes, &nb);
    let routes = routes.with_prepared_admission_wait(Duration::ZERO);
    let nk_courses = search_request(filters(&nk, None));
    assert_blocked(&routes, &nk_courses);
    success(&routes, &search_request(filters(&fall, None)));

    set_completion(COMPLETED);
    await_rebuild(&registry);
    success(&routes, &nk_courses);
    worker.shutdown().await;
}

#[tokio::test]
async fn failed_first_open_leaves_discovery_available_without_a_catalog_promotion() {
    let f = fixture();
    let nk = target_key("72026", "NK");
    {
        let mut db = f.storage.lock().unwrap();
        publish_discovery_targets(
            &mut db,
            &[("72026", true)],
            &[("72026", "NB", true), ("72026", "NK", true)],
            10,
        );
        publish_catalog_subject(
            &mut db,
            &nk,
            "198",
            "Computer Science",
            11,
            STARTED,
            COMPLETED,
        );
    }
    let initial = f.routes.rebuild_prepared_serving_snapshot().unwrap();
    let routes = f.routes.with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    let worker = fixed_worker(&f.storage, &routes);
    let barrier = worker.demand().begin_open_publication(nk.clone()).unwrap();
    {
        let mut db = f.storage.lock().unwrap();
        db.begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            attempt_id: trace(30),
            run_id: trace(31),
            target: nk.clone(),
            captured_catalog_content_version: 1,
            rutgers_day: "2026-07-17".into(),
            started_at: STARTED.into(),
            lane: OpenRequestLane::ActiveWatch,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(10),
            schedule_lag_ms: None,
        })
        .unwrap();
        db.finish_open_pull_failure(&FinishOpenPullFailureCommand {
            attempt_id: trace(30),
            completed_at: COMPLETED.into(),
            http: OpenHttpAuditMetadata::default(),
            error_code: "OPEN_UPSTREAM_TRANSPORT".into(),
            diagnostic_token: None,
        })
        .unwrap();
    }
    let expected = success(&routes, &discovery_request());
    // Until this test yields, the committed receipt is still queued in the worker.
    barrier.commit_without_readiness_change();
    assert_blocked(&routes, &search_request(filters(&nk, None)));
    assert_eq!(success(&routes, &discovery_request()), expected);
    let waiting = registry.clone();
    tokio::task::spawn_blocking(move || await_rebuild(&waiting))
        .await
        .unwrap();
    let current = registry.snapshot().unwrap();
    assert!(!current.is_ready(&nk));
    assert!(
        Arc::ptr_eq(&initial, current.generation()),
        "no foundation rebuild for a failed first Open"
    );
    assert_eq!(success(&routes, &discovery_request()), expected);
    worker.shutdown().await;
}

#[test]
fn new_dictionary_reads_the_sealed_index_across_a_transient_source_change() {
    let (f, [nb, _, _]) = three_targets();
    replace_ready_catalog(&mut f.storage.lock().unwrap(), &nb);
    let path = fixture_database(&f);
    let writer = Connection::open(&path).unwrap();
    let original: String = writer
        .query_row(
            "SELECT document FROM catalog_course_fts WHERE target_id='72026/NB'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let transient = path.clone();
    AT_INDEX_READY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            tamper(
                &transient,
                "UPDATE catalog_course_fts SET document='ephemeral' WHERE target_id='72026/NB'",
            );
        }))
    });
    let calls = AtomicUsize::new(0);
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        || {
            // Open projection follows dictionary construction and precedes final verification.
            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                Connection::open(&path)
                    .unwrap()
                    .execute(
                        "UPDATE catalog_course_fts SET document=? WHERE target_id='72026/NB'",
                        [&original],
                    )
                    .unwrap();
            }
            window_now()
        },
        fixed_public_policy(),
    );
    let registry = f.routes.prepared_serving_registry();
    let phases = performance_trace(|| {
        bcsp_application::rebuild_prepared_serving_from_access(
            &f.storage,
            &runtime,
            &f.routes.open_runtime(),
            ServiceRuntimeV1::Public,
            &registry,
        )
        .unwrap();
    });
    assert_eq!(phases.counts["prepared_fts_index_ready"], 1);
    let binding = registry.snapshot().unwrap();
    let words = binding
        .prepared_filter_options(
            std::slice::from_ref(&nb),
            FilterOptionsFieldV2::Keyword,
            None,
        )
        .unwrap();
    assert!(words.iter().any(|w| w.value == "topaz"));
    assert!(!words.iter().any(|w| w.value == "ephemeral"));
    assert!(binding.keyword_exists(&nb, 2, "topaz").unwrap());
    assert!(!binding.keyword_exists(&nb, 2, "ephemeral").unwrap());
    assert_eq!(
        success(&f.routes, &search_request(filters(&nb, Some("topaz"))))["page"]["total"],
        1
    );
}

#[test]
fn same_content_republication_projects_open_without_reading_catalog_entity_tables() {
    let (f, targets) = three_targets();
    let target = &targets[0];
    assert_eq!(
        publish_catalog_subject(
            &mut f.storage.lock().unwrap(),
            target,
            "198",
            "Computer Science",
            90,
            "2026-07-17T12:00:03Z",
            "2026-07-17T12:00:04Z"
        ),
        1
    );
    let connection = Connection::open(fixture_database(&f)).unwrap();
    let tables = [
        "catalog_course_groups",
        "catalog_course_variants",
        "catalog_sections",
        "catalog_occurrences",
        "catalog_provenance",
    ];
    for table in tables {
        connection
            .execute_batch(&format!("ALTER TABLE {table} RENAME TO held_{table}"))
            .unwrap();
    }
    let updated = f.routes.rebuild_prepared_serving_snapshot().unwrap();
    assert_eq!(
        updated.catalogs(std::slice::from_ref(target)).unwrap()[0]
            .provenance
            .observation_id,
        trace(90)
    );
    let queries = four_queries(target, "01:198:111", &section_10001(target));
    assert!(
        query_evidence(&f.routes, &queries)
            .iter()
            .all(|e| e.state == LiveOpenStateV1::Open)
    );
    for table in tables {
        connection
            .execute_batch(&format!("ALTER TABLE held_{table} RENAME TO {table}"))
            .unwrap();
    }
    drop(connection);
    assert_cold_parity(&f, &targets, false);
}
