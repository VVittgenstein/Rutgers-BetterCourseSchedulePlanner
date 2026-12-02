use super::*;
use bcsp_contracts::{SectionSortFieldV1, SortDirectionV1};

pub(super) fn fixed_worker(
    storage: &Arc<Mutex<OperationalStorage>>,
    routes: &Routes,
) -> PreparedServingRebuildRuntime {
    PreparedServingRebuildRuntime::spawn_with_clock(
        storage.clone(),
        fixed_public_policy(),
        OpenCounterAudience::Public,
        routes.open_runtime(),
        routes.prepared_serving_registry(),
        FixedClock(window_now()),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_open_gates_discovery_and_scoped_dictionaries_until_ready() {
    let f = fixture();
    let t = target_key("72026", "NK");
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
            &t,
            "198",
            "Computer Science",
            11,
            STARTED,
            COMPLETED,
        );
    }
    f.routes.rebuild_prepared_serving_snapshot().unwrap();
    let routes = f.routes.with_prepared_admission_wait(SHORT_WAIT);
    let registry = routes.prepared_serving_registry();
    assert!(!registry.snapshot().unwrap().is_ready(&t));
    let worker = fixed_worker(&f.storage, &routes);
    let barrier = worker.demand().begin_open_publication(t.clone()).unwrap();
    publish_open_with_suffix(
        &mut f.storage.lock().unwrap(),
        &t,
        &section_10001(&t),
        1,
        12,
        13,
    );
    let held = HeldMutex::hold(f.storage.clone());
    barrier.commit();
    let discovery = request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    let options = options_request(&t, FilterOptionsFieldV2::Keyword);
    let validation = validation_request(&t);
    for req in [&discovery, &options, &validation] {
        assert_blocked(&routes, req);
    }
    success(
        &routes,
        &options_request(&f.target, FilterOptionsFieldV2::Keyword),
    );
    assert_eq!(registry.snapshot_wait_timeouts(), 3);
    held.release();
    await_rebuild(&registry);
    let data: CatalogDiscoveryResponseV1 =
        success_data(&routes.handle(discovery), "ready discovery");
    assert!(
        data.subjects
            .iter()
            .any(|s| s.target == t && s.code.as_str() == "198")
    );
    assert!(
        data.core_code_dictionaries
            .iter()
            .any(|d| d.target == t && d.options.iter().any(|o| o.code == "CCO"))
    );
    assert!(
        success(&routes, &options)["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["value"] == "computer")
    );
    let result: DynamicFilterValidationResponseV3 =
        success_data(&routes.handle(validation), "ready validation");
    assert_eq!(result.target_versions[0].target, t);
    assert!(
        !result
            .invalid_values
            .iter()
            .any(|v| v.value == "computer" || v.value == "CCO")
    );
    worker.shutdown().await;
}

fn publish_ranked_courses(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
    docs: &[String],
    id: u8,
) {
    let courses: Vec<_> = docs.iter().enumerate().map(|(i, _)| json!({
        "campusCode":target.campus(), "subject":"198", "courseNumber":format!("{}",111+i),
        "courseString":format!("01:198:{}",111+i), "title":format!("Test course {i}"),
        "sections":[{"campusCode":target.campus(), "index": format!("{}",10001+i), "number":"01", "meetingTimes":[]}]
    })).collect();
    let bytes = serde_json::to_vec(&courses).unwrap();
    let normalized = normalize_target(
        target.clone(),
        decode_catalog_payload(&bytes).unwrap(),
        SourceProvenance::from_body("RANK_FIXTURE", STARTED, &bytes),
    )
    .unwrap();
    let mut command =
        to_catalog_refresh_command(&normalized, trace(id), STARTED, COMPLETED).unwrap();
    for variant in &mut command.snapshot.course_variants {
        let number: usize = variant.course_number.as_deref().unwrap().parse().unwrap();
        variant.search_document.clone_from(&docs[number - 111]);
    }
    command.semantic_content_sha256 =
        bcsp_operational_storage::catalog_content_sha256_v1(target, &command.snapshot).unwrap();
    let outcome = storage
        .apply_catalog_refresh(
            command,
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    let PublishOutcome::AppliedChanged {
        content_version, ..
    } = outcome
    else {
        panic!("new ranking corpus")
    };
    publish_open_with_suffix(
        storage,
        target,
        &section_10001(target),
        content_version,
        id + 1,
        id + 2,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_campus_catalog_commit_gates_both_bm25_rankings() {
    let f = fixture();
    let nb = f.target.clone();
    let cm = target_key("72026", "CM");
    {
        let mut db = f.storage.lock().unwrap();
        publish_discovery_targets(
            &mut db,
            &[("72026", true)],
            &[("72026", "NB", true), ("72026", "CM", true)],
            10,
        );
        publish_ranked_courses(
            &mut db,
            &nb,
            &["needle".into(), "needle needle b".into()],
            20,
        );
    }
    f.routes.rebuild_prepared_serving_snapshot().unwrap();
    let routes = f.routes.with_prepared_admission_wait(Duration::ZERO);
    let worker = fixed_worker(&f.storage, &routes);
    let course = search_request(filters(&nb, Some("needle")));
    let section = request(
        PRODUCT_SECTION_SEARCH_PATH,
        SectionQueryRequestV1 {
            filters: filters(&nb, Some("needle")),
            page: Default::default(),
            sort: SectionSortV1 {
                field: SectionSortFieldV1::SectionNumber,
                direction: SortDirectionV1::Ascending,
            },
        },
    );
    let check_order = |routes: &Routes, expected: [&str; 2]| {
        let courses: CourseQueryResponseV1 =
            success_data(&routes.handle(course.clone()), "ranked courses");
        assert_eq!(
            courses
                .items
                .iter()
                .map(|i| i.group.key.course_string().as_str())
                .collect::<Vec<_>>(),
            expected
        );
        let sections: SectionQueryResponseV1 =
            success_data(&routes.handle(section.clone()), "ranked sections");
        assert_eq!(
            sections
                .items
                .iter()
                .map(|i| i.variant.key.group().course_string().as_str())
                .collect::<Vec<_>>(),
            expected
        );
    };
    let barrier = worker
        .demand()
        .begin_target_publication(cm.clone())
        .unwrap();
    check_order(&routes, ["01:198:111", "01:198:112"]);
    publish_ranked_courses(
        &mut f.storage.lock().unwrap(),
        &cm,
        &vec!["x ".repeat(200); 20],
        30,
    );
    let held = HeldMutex::hold(f.storage.clone());
    barrier.commit();
    assert_target_reads_succeed(&routes, &nb);
    let routes = routes.with_prepared_admission_wait(SHORT_WAIT);
    for req in [&course, &section] {
        assert_blocked(&routes, req);
    }
    assert_eq!(
        routes.prepared_serving_registry().snapshot_wait_timeouts(),
        2
    );
    held.release();
    await_rebuild(&routes.prepared_serving_registry());
    check_order(&routes, ["01:198:112", "01:198:111"]);
    worker.shutdown().await;
}

async fn healthy_v2_beside_corruption(dictionary_failure: bool) {
    let (f, [nb, nk, _]) = three_targets();
    let path = fixture_database(&f);
    let routes = f.routes.with_prepared_admission_wait(WAIT);
    let registry = routes.prepared_serving_registry();
    let (started, attempts) = mpsc::channel();
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        f.storage.clone(),
        move || {
            started.send(()).unwrap();
            fixed_public_policy().refresh_policy()
        },
        OpenCounterAudience::Public,
        routes.open_runtime(),
        registry.clone(),
        FixedClock(window_now()),
    );
    let demand = worker.demand();
    let mut bad = Some(demand.begin_target_publication(nk.clone()).unwrap());
    let good_hash = {
        let mut db = f.storage.lock().unwrap();
        replace_ready_catalog(&mut db, &nk);
        db.target_state(&nk)
            .unwrap()
            .unwrap()
            .accepted_semantic_sha256
            .unwrap()
    };
    if dictionary_failure {
        tamper(
            &path,
            "UPDATE catalog_course_variants SET subject_code='111' WHERE target_id='72026/NK'",
        );
    } else {
        forge_catalog_hash(&path, &nk);
    }
    if !dictionary_failure {
        bad.take().unwrap().commit();
        attempts.recv_timeout(WAIT).unwrap();
        attempts
            .recv_timeout(WAIT)
            .expect("NK remains under retry before NB publishes");
        assert_eq!(
            success(&routes, &search_request(filters(&nb, None)))["items"][0]["group"]["key"]["courseString"],
            "01:198:111"
        );
    }
    let good = demand.begin_target_publication(nb.clone()).unwrap();
    {
        let mut db = f.storage.lock().unwrap();
        db.apply_catalog_refresh(
            replacement(&nb, 60),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
        publish_open_with_suffix(&mut db, &nb, &new_section(&nb), 2, 61, 62);
    }
    let held = HeldMutex::hold(f.storage.clone());
    if let Some(bad) = bad {
        bad.commit();
    }
    good.commit();
    held.release();
    let new_queries = four_queries(&nb, "01:640:221", &new_section(&nb));
    for req in &new_queries {
        success(&routes, req);
    }
    let v = success(&routes, &new_queries[0]);
    assert_eq!(v["items"][0]["group"]["key"]["courseString"], "01:640:221");
    let options: FilterOptionsResponseV2 = success_data(
        &routes.handle(options_request(&nb, FilterOptionsFieldV2::Keyword)),
        "NB v2 terms",
    );
    assert_eq!(options.target_versions[0].content_version.get(), 2);
    assert!(options.options.iter().any(|word| word.value == "topaz"));
    assert!(!options.options.iter().any(|word| word.value == "computer"));
    let validation: DynamicFilterValidationResponseV3 =
        success_data(&routes.handle(validation_request(&nb)), "NB v2 validation");
    assert_eq!(validation.target_versions[0].content_version.get(), 2);
    assert_eq!(
        validation
            .invalid_values
            .iter()
            .map(|v| v.value.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["CCO", "computer"])
    );
    let routes = routes.with_prepared_admission_wait(Duration::ZERO);
    let discovery = request(
        PRODUCT_CATALOG_DISCOVERY_PATH,
        CatalogDiscoveryRequestV1::new(),
    );
    for req in [
        discovery.clone(),
        search_request(filters(&nk, None)),
        search_request(filters(&nb, Some("topaz"))),
    ] {
        assert_blocked(&routes, &req);
    }
    assert!(routes.rebuild_prepared_serving_snapshot().is_err());
    if dictionary_failure {
        tamper(
            &path,
            "UPDATE catalog_course_variants SET subject_code='640' WHERE target_id='72026/NK'",
        );
    } else {
        Connection::open(path)
            .unwrap()
            .execute(
                "UPDATE catalog_targets SET accepted_semantic_hash=?1 WHERE target_id='72026/NK'",
                [good_hash],
            )
            .unwrap();
    }
    await_rebuild(&registry);
    success(&routes, &discovery);
    for key in [&nb, &nk] {
        assert_eq!(
            success(&routes, &search_request(filters(key, Some("topaz"))))["page"]["total"],
            1
        );
    }
    worker.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_nk_catalog_allows_healthy_nb_v2_to_publish() {
    healthy_v2_beside_corruption(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_nk_dictionary_projection_allows_healthy_nb_v2_to_publish() {
    healthy_v2_beside_corruption(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_worker_recovery_installs_a_gate_for_an_unqueued_damaged_target() {
    let (f, [nb, nk, _]) = three_targets();
    let path = fixture_database(&f);
    let good_hash = f
        .storage
        .lock()
        .unwrap()
        .target_state(&nk)
        .unwrap()
        .unwrap()
        .accepted_semantic_sha256
        .unwrap();
    forge_catalog_hash(&path, &nk);
    let routes = SharedProductRoutes::new_with_service_status(
        f.storage.clone(),
        fixed_runtime(),
        f.routes.open_runtime(),
        f.status.clone(),
    )
    .with_prepared_admission_wait(Duration::ZERO);
    let registry = routes.prepared_serving_registry();
    assert!(matches!(
        registry.snapshot(),
        Err(PreparedServingError::SnapshotUnavailable)
    ));
    let worker = fixed_worker(&f.storage, &routes);
    worker
        .demand()
        .begin_target_publication(nb.clone())
        .unwrap()
        .commit();
    let healthy = search_request(filters(&nb, None));
    tokio::time::timeout(WAIT, async {
        while routes.handle(healthy.clone()).status() != 200 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first healthy subset is published");
    assert_blocked(&routes, &search_request(filters(&nk, None)));
    assert_blocked(&routes, &search_request(filters(&nb, Some("computer"))));
    assert_blocked(
        &routes,
        &request(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            CatalogDiscoveryRequestV1::new(),
        ),
    );
    Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE catalog_targets SET accepted_semantic_hash=?1 WHERE target_id='72026/NK'",
            [good_hash],
        )
        .unwrap();
    await_rebuild(&registry);
    assert_target_reads_succeed(&routes, &nk);
    worker.shutdown().await;
}

#[tokio::test]
async fn same_content_commit_inside_terminal_fts_scan_rejects_the_build() {
    let (f, targets) = three_targets();
    let registry = f.routes.prepared_serving_registry();
    let pinned = registry.snapshot().unwrap();
    let worker = fixed_worker(&f.storage, &f.routes);
    let affected = targets[1].clone();
    let writer = f.storage.clone();
    let demand = worker.demand();
    let callback = move || {
        let barrier = demand.begin_target_publication(affected.clone()).unwrap();
        assert_eq!(
            publish_catalog_subject(
                &mut writer.try_lock().unwrap(),
                &affected,
                "198",
                "Computer Science",
                92,
                STARTED,
                COMPLETED
            ),
            1
        );
        barrier.commit();
    };
    AT_VERIFICATION_ROW.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));
    let recorded = performance_trace(|| {
        let result = f.routes.rebuild_prepared_serving_snapshot();
        assert!(matches!(
            result,
            Err(PreparedServingError::PublicationChanged)
        ));
    });
    assert_eq!(
        recorded.counts.get("prepared_fts_verification_scan"),
        Some(&1)
    );
    assert_eq!(
        pinned.catalogs(&targets[1..2]).unwrap()[0]
            .provenance
            .observation_id,
        trace(21)
    );
    let waiting = registry.clone();
    tokio::task::spawn_blocking(move || await_rebuild(&waiting))
        .await
        .unwrap();
    assert_eq!(
        registry
            .snapshot()
            .unwrap()
            .catalogs(&targets[1..2])
            .unwrap()[0]
            .provenance
            .observation_id,
        trace(92)
    );
    worker.shutdown().await;
}

#[test]
fn derivation_stamp_invalidates_same_version_catalog_and_dictionary() {
    let f = fixture();
    let path = fixture_database(&f);
    tamper(
        &path,
        "UPDATE catalog_derivation_state SET derivation_version=1 WHERE target_id='72026/NB'",
    );
    let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
    let scope = std::slice::from_ref(&f.target);
    let first = old.catalogs(scope).unwrap()[0];
    let old_stamp = f
        .storage
        .lock()
        .unwrap()
        .catalog_derivation_version(&f.target)
        .unwrap();
    let old_state = f
        .storage
        .lock()
        .unwrap()
        .target_state(&f.target)
        .unwrap()
        .unwrap();
    bcsp_application::rederive_stored_delivery_now(&mut f.storage.lock().unwrap()).unwrap();
    let new_state = f
        .storage
        .lock()
        .unwrap()
        .target_state(&f.target)
        .unwrap()
        .unwrap();
    let new_stamp = f
        .storage
        .lock()
        .unwrap()
        .catalog_derivation_version(&f.target)
        .unwrap();
    assert_eq!(new_stamp, bcsp_application::CATALOG_DERIVATION_VERSION);
    assert_ne!(old_stamp, new_stamp);
    assert_eq!(
        old_state.last_published_observation_id,
        new_state.last_published_observation_id
    );
    assert_eq!(
        old_state.current_content_version,
        new_state.current_content_version
    );
    let events = performance_trace(|| {
        let new = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!std::ptr::eq(first, new.catalogs(scope).unwrap()[0]));
    });
    assert_eq!(
        events.catalog_loads,
        BTreeMap::from([(format!("{:?}", f.target), 1)])
    );
    let req = options_request(&f.target, FilterOptionsFieldV2::Keyword);
    assert_eq!(
        f.routes.handle(req.clone()).body(),
        cold_routes(&f).handle(req).body()
    );
}

#[test]
fn target_fts_only_repair_refreshes_keywords_and_keeps_catalog_arcs() {
    let (f, targets) = three_targets();
    let t = &targets[1];
    let before = f.routes.prepared_serving_registry().snapshot().unwrap();
    let captured = before.catalogs(&targets).unwrap();
    tamper(
        &fixture_database(&f),
        "UPDATE catalog_course_fts SET document='repairedtoken' WHERE target_id='72026/NK'",
    );
    let trace = performance_trace(|| {
        let replacement = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        for (old, new) in captured.iter().zip(replacement.catalogs(&targets).unwrap()) {
            assert!(std::ptr::eq(*old, new));
        }
    });
    assert!(trace.catalog_loads.is_empty());
    assert_eq!(trace.counts.get("prepared_fts_initial_scan"), Some(&1));
    assert_eq!(trace.counts.get("prepared_fts_verification_scan"), Some(&1));
    let filter = options_request(t, FilterOptionsFieldV2::Keyword);
    let options = success(&f.routes, &filter);
    let words = options["options"].as_array().unwrap();
    assert!(words.iter().any(|o| o["value"] == "repairedtoken"));
    assert!(!words.iter().any(|o| o["value"] == "computer"));
    let req = search_request(filters(t, Some("repairedtoken")));
    assert_eq!(success(&f.routes, &req)["page"]["total"], 1);
    let cold = cold_routes(&f);
    for target in &targets {
        let req = options_request(target, FilterOptionsFieldV2::Keyword);
        assert_eq!(f.routes.handle(req.clone()).body(), cold.handle(req).body());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_target_fallback_uses_the_injected_clock_across_term_windows() {
    let (f, targets) = three_targets();
    let target = &targets[2]; // Fall remains visible in both the July and September windows.
    let later = OffsetDateTime::from_unix_timestamp(1_789_473_600).unwrap();
    let visible = |now| {
        RutgersTermWindow::at(now, RutgersTermWindowScope::Public)
            .unwrap()
            .visible_terms()
            .iter()
            .map(|entry| entry.term().clone())
            .collect::<BTreeSet<_>>()
    };
    assert_ne!(visible(window_now()), visible(later));
    assert!(visible(later).contains(target.term()));
    let calls = Arc::new(AtomicUsize::new(0));
    let clock_calls = calls.clone();
    let registry = f.routes.prepared_serving_registry();
    let pinned = registry.snapshot().unwrap();
    let worker = PreparedServingRebuildRuntime::spawn_with_clock(
        f.storage.clone(),
        || Err(RefreshPolicyReadError),
        OpenCounterAudience::Public,
        f.routes.open_runtime(),
        registry.clone(),
        move || {
            clock_calls.fetch_add(1, Ordering::Relaxed);
            later
        },
    );
    worker
        .demand()
        .begin_target_publication(target.clone())
        .unwrap()
        .commit();
    await_rebuild(&registry);
    assert!(
        calls.load(Ordering::Relaxed) >= 2,
        "build and recovery share the injected clock"
    );
    assert!(Arc::ptr_eq(
        pinned.generation(),
        registry.snapshot().unwrap().generation()
    ));
    assert_target_reads_succeed(&f.routes, target);
    worker.shutdown().await;
}
