#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::auth_headers::Settings;
use betterlite_prometheus::collector_factory::collector::{Collector as _, MetricValue};
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::collector_registry::metric::{CollectorKind, PrometheusMetric};
use betterlite_prometheus::multiprocess::MultiprocessError;
use betterlite_prometheus::multiprocess::files::{DbEntry, encode_db_file};
use rust_decimal::Decimal;
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::{
    MetricsAuthError, MetricsAuthenticator, PrometheusAuthMiddleware, is_metrics_route,
    metrics_router, prometheus_auth,
};

const BODY_LIMIT: usize = 0x0001_0000;
const REGISTRY_SCRAPE: &str =
    "# HELP requests_total requests\n# TYPE requests_total counter\nrequests_total 3.0\n";

struct DenyingAuth {
    calls: AtomicUsize,
    message: &'static str,
}

impl DenyingAuth {
    fn new(message: &'static str) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            message,
        })
    }
}

#[async_trait]
impl MetricsAuthenticator for DenyingAuth {
    async fn authenticate(
        &self,
        _request: Request<Body>,
    ) -> Result<Request<Body>, MetricsAuthError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Err(MetricsAuthError {
            message: self.message.to_owned(),
        })
    }
}

// reads the body the way user_api_key_auth does, then hands the inner app the replayed request
struct ReplayAuth {
    seen: Mutex<Vec<u8>>,
    saw_authorization: AtomicBool,
}

impl ReplayAuth {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            saw_authorization: AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl MetricsAuthenticator for ReplayAuth {
    async fn authenticate(
        &self,
        request: Request<Body>,
    ) -> Result<Request<Body>, MetricsAuthError> {
        let (parts, body) = request.into_parts();
        self.saw_authorization.store(
            parts.headers.contains_key(header::AUTHORIZATION),
            Ordering::Release,
        );
        let bytes = to_bytes(body, BODY_LIMIT).await.unwrap();
        *self.seen.lock().unwrap() = bytes.to_vec();
        Ok(Request::from_parts(parts, Body::from(bytes)))
    }
}

fn settings(source: &str) -> Settings {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    ConfigLoader { lookup }
        .load(source)
        .unwrap()
        .sections
        .auth_headers
        .clone()
}

fn auth_app(middleware: PrometheusAuthMiddleware) -> Router {
    Router::new()
        .route("/metrics", get(echo_body))
        .route("/metrics/cpu", get(echo_body))
        .route("/other", get(echo_body))
        .layer(from_fn_with_state(middleware, prometheus_auth))
}

async fn echo_body(body: Bytes) -> Vec<u8> {
    body.to_vec()
}

fn get_request(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

async fn body_bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), BODY_LIMIT)
        .await
        .unwrap()
        .to_vec()
}

async fn body_text(response: Response) -> String {
    String::from_utf8(body_bytes(response).await).unwrap()
}

fn header_text(response: &Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn empty_registry() -> Arc<CollectorRegistry> {
    Arc::new(CollectorRegistry::default())
}

fn counter_registry() -> Arc<CollectorRegistry> {
    let registry = CollectorRegistry::default();
    let metric = PrometheusMetric::new(
        CollectorKind::Counter,
        "requests",
        "requests",
        &[],
        Vec::new(),
    );
    registry.register(metric.clone()).unwrap();
    metric.inc(MetricValue::Finite(Decimal::new(3, 0)));
    Arc::new(registry)
}

fn counter_key(metric: &str, sample: &str) -> String {
    let labels: BTreeMap<&str, &str> = BTreeMap::new();
    serde_json::to_string(&(metric, sample, labels, metric)).unwrap()
}

#[rstest::rstest]
#[case::mount("/metrics", true)]
#[case::mount_with_slash("/metrics/", true)]
#[case::child("/metrics/cpu", true)]
#[case::deep_child("/metrics/a/b", true)]
#[case::lookalike("/metricsfoo", false)]
#[case::prefixed("/v1/metrics", false)]
#[case::root("/", false)]
fn is_metrics_route_matches_the_mount_and_its_children(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(is_metrics_route(path), expected);
}

#[tokio::test]
async fn prometheus_auth_runs_auth_when_the_setting_is_unset() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware::new(&settings(""), port);
    let response = auth_app(middleware)
        .oneshot(get_request("/metrics"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(denying.calls.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn prometheus_auth_runs_auth_when_the_setting_is_true() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware::new(
        &settings("litellm_settings:\n  require_auth_for_metrics_endpoint: true"),
        port,
    );
    let response = auth_app(middleware)
        .oneshot(get_request("/metrics"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(denying.calls.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn prometheus_auth_skips_auth_when_the_setting_is_false() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware::new(
        &settings("litellm_settings:\n  require_auth_for_metrics_endpoint: false"),
        port,
    );
    let response = auth_app(middleware)
        .oneshot(get_request("/metrics"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(denying.calls.load(Ordering::Acquire), 0);
}

#[rstest::rstest]
#[case::mount("/metrics")]
#[case::child("/metrics/cpu")]
#[tokio::test]
async fn prometheus_auth_answers_401_with_the_error_and_the_hint(#[case] path: &str) {
    let port: Arc<dyn MetricsAuthenticator> = DenyingAuth::new("the API key is not valid");
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let response = auth_app(middleware)
        .oneshot(get_request(path))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header_text(&response, "content-type"), "application/json");
    let message: String = serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(
        message,
        "Unauthorized access to metrics endpoint: the API key is not valid To allow unauthenticated access, set `litellm_settings.require_auth_for_metrics_endpoint: false` in your proxy_config.yaml."
    );
}

#[tokio::test]
async fn prometheus_auth_leaves_other_routes_alone() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let response = auth_app(middleware)
        .oneshot(get_request("/other"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(denying.calls.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn prometheus_auth_leaves_a_lookalike_path_alone() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let response = auth_app(middleware)
        .oneshot(get_request("/metricsfoo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(denying.calls.load(Ordering::Acquire), 0);
}

// a raw path keeps its %2F, so the route check skips auth and the router answers no scrape either
#[tokio::test]
async fn prometheus_auth_treats_a_percent_encoded_path_as_unmatched() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let response = auth_app(middleware)
        .oneshot(get_request("/metrics%2Fcpu"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(denying.calls.load(Ordering::Acquire), 0);
    let router = metrics_router(counter_registry(), None).unwrap();
    let scrape = router.oneshot(get_request("/metrics%2Fcpu")).await.unwrap();
    assert_eq!(scrape.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn prometheus_auth_authenticates_a_request_with_a_query() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let response = auth_app(middleware)
        .oneshot(get_request("/metrics?name[]=requests_total"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(denying.calls.load(Ordering::Acquire), 1);
}

// the ASGI scope type is not client-controlled; the Upgrade headers are, and the scrape still answers
#[tokio::test]
async fn prometheus_auth_authenticates_a_websocket_upgrade_request() {
    let denying = DenyingAuth::new("the API key is not valid");
    let port: Arc<dyn MetricsAuthenticator> = Arc::<DenyingAuth>::clone(&denying);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let request = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .body(Body::empty())
        .unwrap();
    let response = auth_app(middleware).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(denying.calls.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn prometheus_auth_replays_the_body_the_authenticator_read() {
    let replay = ReplayAuth::new();
    let port: Arc<dyn MetricsAuthenticator> = Arc::<ReplayAuth>::clone(&replay);
    let middleware = PrometheusAuthMiddleware {
        require_auth: true,
        authenticator: port,
    };
    let request = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .header(header::AUTHORIZATION, "Bearer sk-test")
        .body(Body::from("scrape=1"))
        .unwrap();
    let response = auth_app(middleware).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "scrape=1");
    assert_eq!(replay.seen.lock().unwrap().as_slice(), b"scrape=1");
    assert!(replay.saw_authorization.load(Ordering::Acquire));
}

#[tokio::test]
async fn metrics_router_serves_the_registry() {
    let router = metrics_router(counter_registry(), None).unwrap();
    let response = router
        .oneshot(get_request("/metrics?name[]=requests_total"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(&response, "content-type"),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert_eq!(body_text(response).await, REGISTRY_SCRAPE);
}

#[tokio::test]
async fn metrics_router_serves_every_path_under_the_mount() {
    let router = metrics_router(counter_registry(), None).unwrap();
    let child = router
        .clone()
        .oneshot(get_request("/metrics/cpu?name[]=requests_total"))
        .await
        .unwrap();
    assert_eq!(child.status(), StatusCode::OK);
    assert_eq!(body_text(child).await, REGISTRY_SCRAPE);
    let trailing = router
        .clone()
        .oneshot(get_request("/metrics/?name[]=requests_total"))
        .await
        .unwrap();
    assert_eq!(trailing.status(), StatusCode::OK);
    assert_eq!(body_text(trailing).await, REGISTRY_SCRAPE);
}

#[tokio::test]
async fn metrics_router_does_not_serve_a_lookalike_path() {
    let router = metrics_router(counter_registry(), None).unwrap();
    let response = router.oneshot(get_request("/metricsfoo")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn metrics_router_keeps_the_scrape_negotiation() {
    let router = metrics_router(counter_registry(), None).unwrap();
    let request = Request::builder()
        .method(Method::GET)
        .uri("/metrics?name[]=requests_total")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "content-encoding"), "gzip");
}

#[tokio::test]
async fn metrics_router_renders_the_multiprocess_folder() {
    let directory = TempDir::new().unwrap();
    let entry = DbEntry {
        key: counter_key("requests", "requests_total"),
        value: 7.0,
        timestamp: 0.0,
    };
    fs::write(
        directory.path().join("counter_1001.db"),
        encode_db_file(&[entry]),
    )
    .unwrap();
    let router = metrics_router(counter_registry(), Some(directory.path())).unwrap();
    let response = router
        .oneshot(get_request("/metrics?name[]=requests_total"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_text(response).await,
        "# HELP requests_total requests\n# TYPE requests_total counter\nrequests_total 7.0\n"
    );
}

#[test]
fn metrics_router_refuses_an_empty_folder() {
    let result = metrics_router(empty_registry(), Some(Path::new("")));
    assert!(matches!(result, Err(MultiprocessError::MissingDirectory)));
}

#[test]
fn metrics_router_refuses_a_folder_that_is_a_file() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("counter_1001.db");
    fs::write(&path, b"not a folder").unwrap();
    let result = metrics_router(empty_registry(), Some(path.as_path()));
    assert!(matches!(result, Err(MultiprocessError::MissingDirectory)));
}
