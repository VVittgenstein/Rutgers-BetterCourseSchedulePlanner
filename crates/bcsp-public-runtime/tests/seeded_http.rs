mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bcsp_application::{
    OpenRuntimeSnapshotRegistry, PRODUCT_COURSE_SEARCH_PATH, PRODUCT_OPEN_BATCH_STATUS_PATH,
    PRODUCT_SERVICE_STATUS_PATH,
};
use bcsp_contracts::{
    CourseQueryRequestV1, FilterRequestV1, FilterSearchTextV1, FilterValuesInputV1,
    HttpRequestEnvelope, NormalizedFilterValuesV1, OpenBatchStatusRequestV1, ServiceRuntimeV1,
    TermCampusKey,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_operational_storage::OperationalStorage;
use bcsp_public_runtime::{PublicHostConfig, PublicRuntime, create_public_product_routes};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use time::OffsetDateTime;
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
