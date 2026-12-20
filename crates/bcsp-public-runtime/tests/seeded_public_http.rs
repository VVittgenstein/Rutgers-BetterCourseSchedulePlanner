mod support;

use bcsp_application::{
    PRODUCT_CATALOG_DISCOVERY_PATH, PRODUCT_COURSE_DETAIL_PATH, PRODUCT_COURSE_SEARCH_PATH,
    PRODUCT_FILTER_OPTIONS_PATH, PRODUCT_OPEN_BATCH_STATUS_PATH, PRODUCT_SECTION_DETAIL_PATH,
    PRODUCT_SECTION_SEARCH_PATH, PRODUCT_SERVICE_STATUS_PATH,
};
use bcsp_contracts::{
    CatalogDiscoveryRequestV1, CourseDetailRequestV1, CourseGroupKey, CourseQueryRequestV1,
    FilterOptionsFieldV2, FilterOptionsRequestV2, FilterRequestV1, HttpRequestEnvelope,
    NormalizedFilterValuesV1, OpenBatchStatusRequestV1, QUERY_CONTRACT_VERSION,
    SectionDetailRequestV1, SectionQueryRequestV1, TermCampusKey,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_public_operations::PublicOperationalStore;
use bcsp_public_runtime::{
    PUBLIC_WATCH_PATH, PUBLIC_WS_SUBPROTOCOL, PublicHostConfig, build_runtime_for,
};
use bcsp_watch::WatchStartAdmission;
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

async fn post(request: RequestBuilder, payload: impl Serialize) -> Value {
    let response = request
        .json(&HttpRequestEnvelope::new(payload))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{}", response.url());
    assert_eq!(response.headers()["cache-control"], "no-store");
    response.json::<Value>().await.unwrap()["data"].take()
}

#[tokio::test]
async fn production_composition_serves_seeded_catalog_and_section_data() {
    // The production composition starts the official refresh worker. Isolate its
    // environment even when this test is run directly without the CI settings.
    if std::env::var("BCSP_CI_NO_RUTGERS").as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("BCSP_CI_NO_RUTGERS", "1")
            .env("RBCSP_SKIP_BROWSER_LAUNCH", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let now = OffsetDateTime::now_utc();
    let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Public).unwrap();
    let third = &window.visible_terms()[2];
    assert_eq!(third.relative_offset(), 2);
    let target = TermCampusKey::try_new(third.term().as_str(), "NB").unwrap();
    let section = {
        let mut store = PublicOperationalStore::open_for_state_root(dir.path()).unwrap();
        support::seed(store.storage_mut(), &target, now)
    };
    const HOST: &str = "planner.example.test";
    const ORIGIN: &str = "https://planner.example.test";
    let config =
        PublicHostConfig::try_new("127.0.0.1:0".parse().unwrap(), ORIGIN, "seeded").unwrap();
    let runtime = build_runtime_for(config, dir.path()).await.unwrap();
    assert!(matches!(
        runtime.watch_socket().admission_for(&section),
        WatchStartAdmission::Admitted { .. }
    ));
    assert!(matches!(
        runtime
            .watch_socket()
            .admissions_for(std::slice::from_ref(&section))
            .as_slice(),
        [WatchStartAdmission::Admitted { .. }]
    ));
    let client = Client::builder().no_proxy().build().unwrap();
    let url = |path: &str| format!("http://{}{path}", runtime.address());
    let doc = client
        .get(url("/"))
        .header("host", HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(doc.status(), StatusCode::OK);
    assert_eq!(doc.headers()["cache-control"], "no-store");
    let html = doc.text().await.unwrap();
    let asset = support::module_asset(&html);
    assert!(asset.starts_with("/assets/"));
    let module = client
        .get(url(asset))
        .header("host", HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(module.status(), StatusCode::OK);
    let expected_cache = if asset == "/assets/public-debug-fallback.js" {
        "no-store"
    } else {
        "public, max-age=31536000, immutable"
    };
    assert_eq!(module.headers()["cache-control"], expected_cache);
    assert!(!module.bytes().await.unwrap().is_empty());

    let status: Value = client
        .get(url(PRODUCT_SERVICE_STATUS_PATH))
        .header("host", HOST)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let visible = &status["data"]["termWindow"]["visibleTerms"][2];
    assert_eq!(visible["term"], json!(third.term()));
    assert_eq!(visible["watchable"], true);
    assert_eq!(visible["autoManaged"], true);
    assert_eq!(visible["manualPullAllowed"], false);
    assert_eq!(
        status["data"]["automaticTermSummaries"][2]["readyTargetCount"],
        1
    );
    assert!(
        status["data"]["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["target"] == json!(target) && entry["usable"] == true)
    );

    let bootstrap = support::document_bootstrap(&html);
    let nonce = bootstrap["data"]["sessionNonce"].as_str().unwrap();
    let request = |path| client.post(url(path)).header("host", HOST);
    let authorized = |path| {
        request(path)
            .header("origin", ORIGIN)
            .header("x-bcsp-session", nonce)
    };
    let discovery = post(
        authorized(PRODUCT_CATALOG_DISCOVERY_PATH),
        CatalogDiscoveryRequestV1::new(),
    )
    .await;
    assert_eq!(discovery["targets"][0]["key"], json!(target));

    let options = post(
        authorized(PRODUCT_FILTER_OPTIONS_PATH),
        FilterOptionsRequestV2 {
            contract_version: QUERY_CONTRACT_VERSION,
            term: target.term().clone(),
            campuses: vec![target.campus().clone()],
            field: FilterOptionsFieldV2::Keyword,
            query: Some("algorithms".into()),
            limit: Some(10),
        },
    )
    .await;
    assert_eq!(options["targetVersions"][0]["target"], json!(target));
    assert!(options["options"].as_array().unwrap().iter().any(|option| {
        option["value"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("algorithms")
    }));

    let group = CourseGroupKey::try_new(target.term().as_str(), "NB", support::COURSE).unwrap();
    let filters = FilterRequestV1::new(NormalizedFilterValuesV1::for_term(target.term().clone()));
    let courses = post(
        authorized(PRODUCT_COURSE_SEARCH_PATH),
        CourseQueryRequestV1 {
            filters: filters.clone(),
            page: Default::default(),
            sort: Default::default(),
        },
    )
    .await;
    assert_eq!(courses["page"]["total"], 1);
    assert_eq!(courses["items"][0]["group"]["key"], json!(group));

    let sections = post(
        authorized(PRODUCT_SECTION_SEARCH_PATH),
        SectionQueryRequestV1 {
            filters,
            page: Default::default(),
            sort: Default::default(),
        },
    )
    .await;
    assert_eq!(sections["page"]["total"], 1);
    assert_eq!(
        sections["items"][0]["section"]["section"]["key"],
        json!(section)
    );
    let course = post(
        authorized(PRODUCT_COURSE_DETAIL_PATH),
        CourseDetailRequestV1::new(group.clone()),
    )
    .await;
    assert_eq!(course["course"]["group"]["key"], json!(group));
    let detail = post(
        authorized(PRODUCT_SECTION_DETAIL_PATH),
        SectionDetailRequestV1::new(section.clone()),
    )
    .await;
    assert_eq!(detail["section"]["section"]["key"], json!(section));
    assert_eq!(detail["section"]["open"]["state"], "OPEN");

    let open = post(
        authorized(PRODUCT_OPEN_BATCH_STATUS_PATH),
        OpenBatchStatusRequestV1::new(target.into(), vec![section.clone()]),
    )
    .await;
    let rows = open["sections"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sectionKey"], json!(section));
    assert_eq!(rows[0]["state"], "OPEN");

    for denied in [
        request(PRODUCT_CATALOG_DISCOVERY_PATH).header("x-bcsp-session", nonce),
        request(PRODUCT_CATALOG_DISCOVERY_PATH)
            .header("origin", ORIGIN)
            .header("x-bcsp-session", "unknown"),
    ] {
        assert_eq!(
            denied
                .json(&HttpRequestEnvelope::new(CatalogDiscoveryRequestV1::new()))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        client
            .get(url("/api/v1/local/bootstrap"))
            .header("host", HOST)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let upgrade = client
        .get(url(&format!("{PUBLIC_WATCH_PATH}?session={nonce}")))
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-protocol", PUBLIC_WS_SUBPROTOCOL)
        .send()
        .await
        .unwrap();
    assert_eq!(upgrade.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        upgrade.headers()["sec-websocket-protocol"],
        PUBLIC_WS_SUBPROTOCOL
    );
    drop(upgrade.upgrade().await.unwrap());
    runtime.shutdown().await.unwrap();
    dir.close().expect("production database handles are closed");
}
