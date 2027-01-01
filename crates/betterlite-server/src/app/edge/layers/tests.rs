#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header, request::Builder};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, options, post};
use axum::{Extension, Router};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::otel::langfuse_root::RootSpanSource as _;
use betterlite_logging::otel::logger::v2::RequestTraceSource as _;
use betterlite_logging::otel::proxy_runtime::slot::request_slot_scope;
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_prometheus::collector_factory::collector::{Collector as _, MetricValue};
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::collector_registry::metric::{CollectorKind, PrometheusMetric};
use betterlite_prometheus::multiprocess::writer::MultiProcessWriter;
use betterlite_prometheus::scrape_endpoint::RESPONSE_CHUNK_SIZE_BYTES;
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_ops::app_setup::cors::LITELLM_UI_ALLOW_HEADERS;
use futures_util::stream;
use http_body::Body as _;
use opentelemetry::Context;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{
    InMemorySpanExporter, SdkTracerProvider, Span, SpanData, SpanProcessor,
};
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::{NamedTempFile, TempDir};
use tokio::task::yield_now;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::with_default;

use super::error_map::ProxyFailure;
use super::server_span;
use crate::admin_settings_views::denial::ModelAccessError;
use crate::app::edge::{mount_public, wrap, wrap_with_provider};
use crate::list_api::problem::{ManagementProblem, invalid_query_parameter};
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::state::ServerState;

const CLIENT: &str = "http://client.example";
const LISTED: &str = "http://other.example, http://client.example";
const SCRAPE: &str =
    "general_settings: {master_key: sk-master}\nlitellm_settings: {callbacks: [prometheus]}";
const METRICS: &str = "/metrics";
const CALL_ID: &str = "x-litellm-call-id";
const TRACE_PATH: &str = "/openai/v1/models";
const OTLP: &str = "/v1/traces";

fn configured(yaml: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    state_for(&config)
}

async fn with_startup(yaml: &str, startup: StartupOutputs) -> Arc<ServerState> {
    let state = configured(yaml);
    let services = shared_from_startup(
        &state.config,
        &state.executor,
        startup,
        &TaskTracker::new(),
        false,
    )
    .await
    .unwrap();
    Arc::new(ServerState::new(
        &state.config,
        Arc::clone(&state.executor),
        services,
    ))
}

async fn send(router: &Router, builder: Builder) -> Response {
    let request = builder.body(Body::empty()).unwrap();
    Router::clone(router).oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn failure(code: ExceptionCode) -> ProxyFailure {
    ProxyFailure(ProxyException::new(ProxyExceptionInit {
        message: "overloaded".to_owned(),
        error_type: "busy".to_owned(),
        param: None,
        code,
        headers: BTreeMap::from([(CALL_ID.to_owned(), "call-1".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

#[rstest]
#[case::status(ExceptionCode::Status(429), 429, "429")]
#[case::absent(ExceptionCode::Absent, 500, "None")]
#[case::invalid(ExceptionCode::Text("bad".to_owned()),500,"bad")]
#[tokio::test]
async fn layers_standalone_failure(
    #[case] code: ExceptionCode,
    #[case] status: u16,
    #[case] stored: &str,
) {
    let response = failure(code).into_response();
    assert_eq!(response.status(), status);
    assert_eq!(
        response.extensions().get::<ProxyFailure>().unwrap().0.code,
        stored
    );
    assert_eq!(
        text(response).await,
        format!(
            r#"{{"error":{{"message":"overloaded","type":"busy","param":null,"code":"{stored}"}}}}"#
        )
    );
}

#[rstest]
#[case::on(true)]
#[case::off(false)]
#[tokio::test]
async fn layers_proxy_error(#[case] enabled: bool) {
    let state = configured(&format!(
        "general_settings: {{include_call_id_in_error_body: {enabled}}}"
    ));
    let router = wrap(
        Router::new().route("/", get(|| async { failure(ExceptionCode::Status(429)) })),
        &state,
    );
    let response = send(&router, Request::get("/").header(header::ORIGIN, CLIENT)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get(CALL_ID).unwrap(), "call-1");
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "*"
    );
    assert_eq!(
        text(response)
            .await
            .contains(r#""litellm_call_id":"call-1""#),
        enabled
    );
}

#[tokio::test]
async fn layers_model_denial() {
    let denied: Arc<dyn ModelAccessError + Send + Sync> =
        Arc::new(ModelAccessDeniedProxyException::new(
            "refused".to_owned(),
            "private detail".to_owned(),
            "denied".to_owned(),
            None,
            ExceptionCode::Status(403),
        ));
    let router = Router::new().route("/", get(move || async move { Extension(denied) }));
    let response = send(
        &wrap(router, &state_for(&empty_config())),
        Request::get("/"),
    )
    .await;
    assert_eq!(response.status(), 403);
    let body = text(response).await;
    assert!(body.contains("refused"));
    assert!(!body.contains("private detail"));
}

#[tokio::test]
async fn layers_otlp_errors() {
    let router = wrap(
        Router::new().route(OTLP, post(|| async { failure(ExceptionCode::Status(429)) })),
        &state_for(&empty_config()),
    );
    let response = send(
        &router,
        Request::post(OTLP).header(header::CONTENT_TYPE, "application/json"),
    )
    .await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers().get(CALL_ID).unwrap(), "call-1");
    assert_eq!(text(response).await, r#"{"message": "Too Many Requests"}"#);
    let binary = send(&router, Request::post(OTLP)).await;
    assert_eq!(
        binary.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/x-protobuf"
    );
}

#[rstest]
#[case::problem(false)]
#[case::wrapped(true)]
#[tokio::test]
async fn layers_management_problem(#[case] wrapped: bool) {
    let router = Router::new().route(
        "/",
        get(move || async move {
            let problem = invalid_query_parameter("bad sort".to_owned());
            let mut response = Response::new(Body::empty());
            if wrapped {
                response
                    .extensions_mut()
                    .insert(Arc::new(ManagementProblem(problem)));
            } else {
                response.extensions_mut().insert(problem);
            }
            response
        }),
    );
    let response = send(
        &wrap(router, &state_for(&empty_config())),
        Request::get("/"),
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    assert!(text(response).await.contains("bad sort"));
}

#[tokio::test]
async fn layers_method_not_allowed() {
    let router = wrap(
        Router::new().route("/", post(|| async { "created" })),
        &state_for(&empty_config()),
    );
    let response = send(&router, Request::get("/")).await;
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), "POST");
    assert_eq!(text(response).await, r#"{"detail":"Method Not Allowed"}"#);
}

#[rstest]
#[case::bare(405, None, None, "", "")]
#[case::typed(405, Some("POST"), Some("text/plain"), "", "")]
#[case::body(405, Some("POST"), None, "own", "own")]
#[case::other(409, Some("POST"), None, "", "")]
#[case::empty_allow(405, Some("GET"), None, "", r#"{"detail":"Method Not Allowed"}"#)]
#[case::ok(200, None, None, "exact\0bytes", "exact\0bytes")]
#[tokio::test]
async fn layers_preserve_response(
    #[case] code: u16,
    #[case] allow: Option<&'static str>,
    #[case] media: Option<&'static str>,
    #[case] body: &'static str,
    #[case] expected: &str,
) {
    let router = Router::new().route(
        "/",
        get(move || async move {
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::from_u16(code).unwrap();
            if let Some(methods) = allow {
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(methods));
            }
            if let Some(content) = media {
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(content));
            }
            response
        }),
    );
    let response = send(
        &wrap(router, &state_for(&empty_config())),
        Request::get("/"),
    )
    .await;
    assert_eq!(response.status(), code);
    assert_eq!(
        response
            .headers()
            .get(header::ALLOW)
            .map(|value| value.to_str().unwrap()),
        allow
    );
    assert_eq!(text(response).await, expected);
}

fn cors(origins: Option<&str>, credentials: Option<&str>) -> Router {
    let state = state_for(&empty_config());
    let router = Router::new().route(
        "/",
        options(|| async { "actual options" })
            .get(|| async { (StatusCode::UNAUTHORIZED, "denied") }),
    );
    temp_env::with_vars(
        [
            ("LITELLM_CORS_ORIGINS", origins),
            ("LITELLM_CORS_ALLOW_CREDENTIALS", credentials),
        ],
        || wrap(router, &state),
    )
}

fn preflight(method: &str) -> Builder {
    Request::builder()
        .method(Method::OPTIONS)
        .uri("/")
        .header(header::ORIGIN, CLIENT)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization,content-type",
        )
}

fn cors_headers(headers: &HeaderMap, origin: Option<&str>, credentials: bool) {
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|value| value.to_str().unwrap()),
        origin
    );
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .map(|value| value.to_str().unwrap()),
        credentials.then_some("true")
    );
}

fn assert_preflight(headers: &HeaderMap) {
    assert_eq!(
        headers.get(header::ACCESS_CONTROL_ALLOW_METHODS).unwrap(),
        "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY"
    );
    assert_eq!(
        headers.get(header::ACCESS_CONTROL_ALLOW_HEADERS).unwrap(),
        "authorization,content-type"
    );
    assert_eq!(headers.get(header::ACCESS_CONTROL_MAX_AGE).unwrap(), "600");
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::VARY).unwrap(),
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"
    );
    assert!(!headers.contains_key(header::ACCESS_CONTROL_EXPOSE_HEADERS));
}

#[rstest]
#[case::wildcard(None, None, Some("*"), false)]
#[case::listed(Some(LISTED), None, Some(CLIENT), true)]
#[case::refused(Some("http://other.example"), None, None, true)]
#[case::disabled(Some(LISTED), Some("false"), Some(CLIENT), false)]
#[case::enabled(None, Some("true"), Some(CLIENT), true)]
#[case::empty(Some(""), Some(""), Some("*"), false)]
#[tokio::test]
async fn layers_cors(
    #[case] origins: Option<&str>,
    #[case] credentials: Option<&str>,
    #[case] allowed: Option<&str>,
    #[case] with_credentials: bool,
) {
    let router = cors(origins, credentials);
    let response = send(&router, preflight("POST")).await;
    let headers = response.headers();
    cors_headers(headers, allowed, with_credentials);
    assert_preflight(headers);
    if allowed.is_some() {
        assert_eq!(response.status(), 200);
        assert_eq!(text(response).await, "OK");
    } else {
        assert_eq!(response.status(), 400);
        assert_eq!(text(response).await, "Disallowed CORS origin");
    }
    let simple = send(&router, Request::get("/").header(header::ORIGIN, CLIENT)).await;
    assert_eq!(simple.status(), 401);
    cors_headers(simple.headers(), allowed, with_credentials);
    assert_eq!(simple.headers().get(header::VARY).unwrap(), "Origin");
    assert_eq!(
        simple
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .unwrap(),
        LITELLM_UI_ALLOW_HEADERS.join(", ").as_str()
    );
    assert_eq!(text(simple).await, "denied");
}

#[tokio::test]
async fn layers_options() {
    let router = cors(Some(LISTED), None);
    let no_origin = send(
        &router,
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET"),
    )
    .await;
    cors_headers(no_origin.headers(), None, false);
    assert!(
        !no_origin
            .headers()
            .contains_key(header::ACCESS_CONTROL_EXPOSE_HEADERS)
    );
    assert_eq!(no_origin.headers().get(header::VARY).unwrap(), "Origin");
    assert_eq!(text(no_origin).await, "actual options");
    let plain = send(
        &router,
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/")
            .header(header::ORIGIN, CLIENT),
    )
    .await;
    cors_headers(plain.headers(), Some(CLIENT), true);
    assert_eq!(text(plain).await, "actual options");
}

#[tokio::test]
async fn layers_preflight_methods() {
    let router = cors(Some(LISTED), None);
    let query = send(&router, preflight("QUERY")).await;
    assert_eq!(query.status(), 200);
    let refused = send(&router, preflight("TRACE")).await;
    assert_eq!(refused.status(), 400);
    assert_eq!(text(refused).await, "Disallowed CORS method");
    let both = send(
        &cors(Some("https://elsewhere"), None),
        preflight("BAD").header("access-control-request-private-network", "true"),
    )
    .await;
    assert_eq!(
        text(both).await,
        "Disallowed CORS origin, method, private-network"
    );
}

async fn fail_route() -> StatusCode {
    yield_now().await;
    panic!("test panic")
}

#[tokio::test]
async fn layers_vary() {
    let inner = Router::new().route(
        "/",
        get(|| async { ([(header::VARY, "Accept-Encoding")], "hello") }),
    );
    let router = wrap(inner, &state_for(&empty_config()));
    let response = send(&router, Request::get("/").header(header::ORIGIN, CLIENT)).await;
    assert_eq!(
        response.headers().get(header::VARY).unwrap(),
        "Accept-Encoding, Origin"
    );
}

fn panicking() -> Router {
    Router::new()
        .route("/", get(|| async { "still alive" }))
        .route("/panic", get(fail_route))
        .route(OTLP, post(fail_route))
}

#[tokio::test]
async fn layers_panic() {
    let router = wrap(panicking(), &state_for(&empty_config()));
    let response = send(
        &router,
        Request::get("/panic").header(header::ORIGIN, CLIENT),
    )
    .await;
    assert_eq!(response.status(), 500);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    assert_eq!(
        text(response).await,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
    let ingest = send(&router, Request::post(OTLP)).await;
    assert_eq!(
        ingest.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/x-protobuf"
    );
    assert_eq!(
        text(send(&router, Request::get("/")).await).await,
        "still alive"
    );
}

fn metrics(state: &Arc<ServerState>) -> Router {
    let router = Router::new().route("/v1/models", get(|| async { "models" }));
    wrap(mount_public(router, state), state)
}

fn authorized(path: &str) -> Builder {
    Request::get(path).header(header::AUTHORIZATION, "Bearer sk-master")
}

#[rstest]
#[case::exact(METRICS)]
#[case::nested("/metrics/sub/path")]
#[tokio::test]
async fn layers_metrics_auth(#[case] path: &str) {
    let router = metrics(&configured(SCRAPE));
    let denied = send(&router, Request::get(path).header(header::ORIGIN, CLIENT)).await;
    assert_eq!(denied.status(), 401);
    assert!(
        !denied
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    let message = serde_json::from_str::<String>(&text(denied).await).unwrap();
    assert!(message.contains("Malformed API Key passed in. Ensure Key has `Bearer ` prefix."));
    assert!(message.contains("require_auth_for_metrics_endpoint: false"));
    let wrong = send(
        &router,
        Request::get(path).header(
            header::AUTHORIZATION,
            "Bearer sk-wrong-example-credential-for-redaction",
        ),
    )
    .await;
    assert_eq!(wrong.status(), 401);
    let explanation = serde_json::from_str::<String>(&text(wrong).await).unwrap();
    assert!(explanation.contains("Unauthorized access to metrics endpoint"));
    assert!(!explanation.contains("sk-wrong-example-credential-for-redaction"));
    let response = send(&router, authorized(path)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert_eq!(
        text(send(&router, Request::get("/v1/models")).await).await,
        "models"
    );
}

#[rstest]
#[case::azure("api-key", "sk-master", StatusCode::OK)]
#[case::litellm("x-litellm-api-key", "sk-master", StatusCode::OK)]
#[case::bearer("authorization", "Bearer sk-master", StatusCode::OK)]
#[case::anthropic("x-api-key", "sk-master", StatusCode::UNAUTHORIZED)]
#[case::google("x-goog-api-key", "sk-master", StatusCode::UNAUTHORIZED)]
#[case::apim("ocp-apim-subscription-key", "sk-master", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn layers_metrics_headers(
    #[case] name: &str,
    #[case] value: &str,
    #[case] expected: StatusCode,
) {
    let inner = Router::new().route(
        METRICS,
        get(|headers: HeaderMap| async move { headers.contains_key("api-key").to_string() }),
    );
    let router = wrap(inner, &configured(SCRAPE));
    let response = send(&router, Request::get(METRICS).header(name, value)).await;
    assert_eq!(response.status(), expected);
    let body = text(response).await;
    if expected == StatusCode::OK {
        assert_eq!(body, (name == "api-key").to_string());
    } else {
        assert!(body.contains("Malformed API Key passed in."));
        assert!(body.contains("require_auth_for_metrics_endpoint: false"));
    }
}

#[tokio::test]
async fn layers_metrics_custom_header() {
    let state = configured(
        "general_settings: {master_key: sk-master, litellm_key_header_name: x-api-key}\nlitellm_settings: {callbacks: [prometheus]}",
    );
    let request = Request::get(METRICS).header("x-api-key", "Bearer sk-master");
    let response = send(&metrics(&state), request).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn layers_optional_metrics() {
    let disabled = metrics(&configured(
        "litellm_settings: {callbacks: [prometheus], require_auth_for_metrics_endpoint: false}\ngeneral_settings: {master_key: sk-master}",
    ));
    let response = send(
        &disabled,
        Request::get(METRICS).header(header::ACCEPT_ENCODING, "gzip"),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let plain = metrics(&configured("general_settings: {master_key: sk-master}"));
    assert_eq!(send(&plain, authorized(METRICS)).await.status(), 404);
}

async fn multiprocess(folder: &TempDir) -> Arc<ServerState> {
    let writer = MultiProcessWriter::new(folder.path().to_path_buf(), 15).unwrap();
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    startup.prometheus_registry = Arc::new(CollectorRegistry::multiprocess(writer));
    with_startup(SCRAPE, startup).await
}

#[tokio::test]
async fn layers_streamed_metrics() {
    let state = configured(SCRAPE);
    let help = "x".repeat(RESPONSE_CHUNK_SIZE_BYTES.saturating_add(1024));
    let metric = PrometheusMetric::new(CollectorKind::Gauge, "big", &help, &[], Vec::new());
    state
        .shared
        .prometheus_registry
        .register(metric.clone())
        .unwrap();
    metric.labels(&[]).inc(MetricValue::Finite(Decimal::ONE));
    let response = send(&metrics(&state), authorized("/metrics/?name[]=big")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
    let mut body = response.into_body();
    let first = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.into_data().unwrap().len(), RESPONSE_CHUNK_SIZE_BYTES);
    let rest = to_bytes(body, RESPONSE_CHUNK_SIZE_BYTES).await.unwrap();
    assert!(rest.ends_with(b"big 1.0\n"));
}

#[tokio::test]
async fn layers_shared_metrics_folder() {
    let folder = TempDir::new().unwrap();
    let state = multiprocess(&folder).await;
    let router = metrics(&state);
    let metric =
        PrometheusMetric::new(CollectorKind::Counter, "requests", "calls", &[], Vec::new());
    state
        .shared
        .prometheus_registry
        .register(metric.clone())
        .unwrap();
    metric.labels(&[]).inc(MetricValue::Finite(Decimal::ONE));
    let response = send(&router, authorized(METRICS)).await;
    assert_eq!(response.status(), 200);
    let body = text(response).await;
    assert!(body.contains("requests_total 1.0"));
    assert!(!body.contains("_created"));
}

#[tokio::test]
async fn layers_missing_metrics_folder() {
    let folder = TempDir::new().unwrap();
    let state = multiprocess(&folder).await;
    folder.close().unwrap();
    let router = metrics(&state);
    assert_eq!(send(&router, authorized(METRICS)).await.status(), 404);
    assert_eq!(
        send(&router, Request::get("/v1/models")).await.status(),
        200
    );
}

#[rstest]
#[case::success(true, StatusCode::CREATED, 1, 0)]
#[case::failure(true, StatusCode::BAD_REQUEST, 0, 1)]
#[case::no_database(false, StatusCode::OK, 0, 0)]
#[tokio::test]
async fn layers_shared_counts(
    #[case] database: bool,
    #[case] status: StatusCode,
    #[case] successes: i64,
    #[case] failures: i64,
) {
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    if database {
        startup.db = Some(Arc::new(PostgresStore { pool: None }));
    }
    let state = with_startup("", startup).await;
    let path = "/v1/chat/completions";
    let router = wrap(
        Router::new().route(path, post(move || async move { status })),
        &state,
    );
    let response = send(&router, Request::post(path)).await;
    assert_eq!(response.status(), status);
    let counts = state.shared.gateway_requests.drain();
    if database {
        assert_eq!(counts.len(), 1);
        let (key, total) = counts.first_key_value().unwrap();
        assert_eq!(key.category, "llm");
        assert_eq!(key.route, "/chat/completions");
        assert_eq!(total.successful_requests, successes);
        assert_eq!(total.failed_requests, failures);
    } else {
        assert!(counts.is_empty());
    }
}

#[rstest]
#[case::edge(false)]
#[case::outer_layer(true)]
#[tokio::test]
async fn layers_release_reservation(#[case] preinstalled: bool) {
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    startup.db = Some(Arc::new(PostgresStore { pool: None }));
    let state = with_startup("", startup).await;
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let reserved = handle.clone();
    let router = Router::new().route(
        "/",
        post(
            move |Extension(slot): Extension<ReservationSlot<ReservationHandle>>| async move {
                slot.set(reserved);
                StatusCode::NO_CONTENT
            },
        ),
    );
    let application = if preinstalled {
        // Only the outer layer has a settlement backend, so replacing its slot loses the release.
        wrap(router, &state_for(&empty_config())).layer(BudgetReleaseLayer {
            releaser: state.shared.budget.releaser(),
            tasks: TaskTracker::new(),
        })
    } else {
        wrap(router, &state)
    };
    let response = send(
        &application,
        Request::post("/").extension(TaskTracker::new()),
    )
    .await;
    assert_eq!(response.status(), 204);
    assert!(handle.0.lock().unwrap().finalized);
}

fn instrumented(gate: &str, excluded: Option<&str>) -> (Router, InMemorySpanExporter) {
    let sink = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(sink.clone())
        .build();
    let mut environment = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), gate.to_owned())]);
    if let Some(pattern) = excluded {
        environment.insert(
            "OTEL_PYTHON_FASTAPI_EXCLUDED_URLS".to_owned(),
            pattern.to_owned(),
        );
    }
    let state = state_in(&empty_config(), environment);
    let routes = panicking()
        .route("/health/readiness", get(|| async { "ready" }))
        .route(
            TRACE_PATH,
            get(|| async {
                let sources = ProxyTraceSources::new(&BTreeMap::<String, String>::new());
                if let Some(root) = sources.request_root_span() {
                    root.set_attribute("root.stamp", "recorded".to_owned());
                }
                "models"
            }),
        );
    let router = wrap_with_provider(routes, &state, Some(&provider));
    (router, sink)
}

#[tokio::test]
async fn later_provider_selection_cannot_redirect_an_existing_router() {
    let (router, first) = instrumented("true", None);
    let (other, second) = instrumented("true", None);
    let response = send(&router, Request::get(TRACE_PATH)).await;
    assert_eq!(text(response).await, "models");
    assert_eq!(first.get_finished_spans().unwrap().len(), 1);
    assert!(second.get_finished_spans().unwrap().is_empty());
    let reply = send(&other, Request::get(TRACE_PATH)).await;
    assert_eq!(text(reply).await, "models");
    assert_eq!(second.get_finished_spans().unwrap().len(), 1);
    assert_eq!(first.get_finished_spans().unwrap().len(), 1);
}

#[tokio::test]
async fn layers_server_span() {
    let (router, sink) = instrumented("true", None);
    let request = Request::get(TRACE_PATH)
        .header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0012345678901234-01",
        )
        .header("tracestate", "vendor=value");
    let response = send(&router, request).await;
    assert!(sink.get_finished_spans().unwrap().is_empty());
    assert_eq!(response.body().size_hint().exact(), Some(6));
    assert!(!response.body().is_end_stream());
    assert_eq!(text(response).await, "models");
    let spans = sink.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    let span = spans.first().unwrap();
    assert_eq!(span.span_kind, SpanKind::Server);
    assert_eq!(span.name, "GET /openai/v1/models");
    assert_eq!(span.status, Status::Unset);
    assert!(span.parent_span_is_remote);
    assert_eq!(span.parent_span_id.to_string(), "0012345678901234");
    assert_eq!(span.span_context.trace_state().get("vendor"), Some("value"));
    let attributes = span
        .attributes
        .iter()
        .map(|attribute| (attribute.key.as_str(), attribute.value.to_string()))
        .collect::<BTreeMap<_, _>>();
    let value = |key: &str| attributes.get(key).map(String::as_str);
    assert_eq!(value("http.request.method"), Some("GET"));
    assert_eq!(value("url.path"), Some(TRACE_PATH));
    assert_eq!(value("http.route"), Some(TRACE_PATH));
    assert_eq!(value("http.response.status_code"), Some("200"));
    assert_eq!(value("root.stamp"), Some("recorded"));
}

#[tokio::test]
async fn layers_span_body_completion() {
    let (router, sink) = instrumented("true", None);
    let mut body = send(&router, Request::get(TRACE_PATH)).await.into_body();
    let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.into_data().unwrap(), "models");
    assert!(body.is_end_stream());
    assert!(
        poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .is_none()
    );
    assert_eq!(sink.get_finished_spans().unwrap().len(), 1);
}

#[derive(Debug)]
struct EndSlot(Arc<AtomicUsize>);

impl SpanProcessor for EndSlot {
    fn on_start(&self, _span: &mut Span, _parent: &Context) {}

    fn on_end(&self, span: SpanData) {
        let sources = ProxyTraceSources::new(&BTreeMap::<String, String>::new());
        if let Some(root) = sources.trace_context().root
            && root.context == span.span_context
        {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
}

#[tokio::test]
async fn http_end_uses_the_captured_slot_on_eof_error_and_drop() {
    let ended = Arc::new(AtomicUsize::new(0));
    let provider = SdkTracerProvider::builder()
        .with_span_processor(EndSlot(Arc::clone(&ended)))
        .build();
    let env = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), "true".to_owned())]);
    let state = state_in(&empty_config(), env);
    let routes = Router::new()
        .route("/empty", get(|| async { Body::empty() }))
        .route(
            "/broken",
            get(|| async {
                let failure = Err::<String, _>(io::Error::other("broken body"));
                Body::from_stream(stream::iter([failure]))
            }),
        );
    let app = wrap_with_provider(routes, &state, Some(&provider));
    let mut empty = send(&app, Request::get("/empty")).await.into_body();
    assert!(
        poll_fn(|cx| Pin::new(&mut empty).poll_frame(cx))
            .await
            .is_none()
    );
    assert_eq!(ended.load(Ordering::Relaxed), 1);
    let mut broken = send(&app, Request::get("/broken")).await.into_body();
    assert!(matches!(
        poll_fn(|cx| Pin::new(&mut broken).poll_frame(cx)).await,
        Some(Err(_))
    ));
    assert_eq!(ended.load(Ordering::Relaxed), 2);
    drop(send(&app, Request::get("/broken")).await);
    assert_eq!(ended.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn layers_span_on_panic_drop() {
    let (router, sink) = instrumented("true", None);
    let (slot, response) = request_slot_scope(send(&router, Request::get("/panic"))).await;
    assert_eq!(response.status(), 500);
    assert!(sink.get_finished_spans().unwrap().is_empty());
    drop(response);
    let spans = sink.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    let span = spans.first().unwrap();
    drop(slot);
    assert_eq!(span.name, "GET /panic");
    assert!(matches!(span.status, Status::Error { .. }));
    assert!(span.attributes.iter().any(
        |pair| pair.key.as_str() == "http.response.status_code" && pair.value.as_str() == "500"
    ));
}

#[rstest]
#[case::invalid_gate(
    "bad",
    "",
    "WARN",
    "LITELLM_OTEL_V2 is not a boolean; treating OTEL V2 as off"
)]
#[case::invalid_pattern("true", "[", "DEBUG", "skipping OpenTelemetry server spans")]
fn layers_span_policy_diagnostics(
    #[case] gate: &str,
    #[case] excluded: &str,
    #[case] level: &str,
    #[case] message: &str,
) {
    let environment = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), gate.to_owned()),
        (
            "OTEL_PYTHON_FASTAPI_EXCLUDED_URLS".to_owned(),
            excluded.to_owned(),
        ),
    ]);
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let policy = with_default(subscriber, || server_span::policy(&environment, None));
    assert!(policy.is_none());
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(
        output
            .lines()
            .any(|line| line.contains(level) && line.contains(message))
    );
}

#[rstest]
#[case::off("false", None, TRACE_PATH, 0)]
#[case::invalid_gate("bad", None, TRACE_PATH, 0)]
#[case::excluded("true", None, "/health/readiness", 0)]
#[case::invalid_pattern("true", Some("["), TRACE_PATH, 0)]
#[case::override_default("true", Some(""), "/health/readiness", 1)]
#[case::custom("true", Some("models"), TRACE_PATH, 0)]
#[tokio::test]
async fn layers_span_policy(
    #[case] gate: &str,
    #[case] excluded: Option<&str>,
    #[case] path: &str,
    #[case] expected: usize,
) {
    let (router, sink) = instrumented(gate, excluded);
    let response = send(&router, Request::get(path)).await;
    assert_eq!(response.status(), 200);
    drop(response);
    assert_eq!(sink.get_finished_spans().unwrap().len(), expected);
}
