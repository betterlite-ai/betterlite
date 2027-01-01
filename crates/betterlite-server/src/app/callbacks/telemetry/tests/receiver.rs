use super::super::fixtures::{CountingReceiver, QUERY_ANSWER};
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;
use crate::tracing_routes::access::AccessError;
use crate::tracing_routes::receiver::TraceRuntime;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::otlp_response::encode_otlp_response;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tower::ServiceExt as _;
const MASTER_CONFIG: &str = "general_settings:\n  master_key: sk-master\n";
struct Reply {
    status: StatusCode,
    content_type: Option<HeaderValue>,
    body: Vec<u8>,
}

// the whole proxy router over a Shared that carries the given receiver
fn application(source: &str, receiver: Option<Arc<dyn TraceRuntime>>) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let (executor, mut values) = executor_and_shared(&config, BTreeMap::new(), None);
    values.trace_receiver = receiver;
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(values));
    router(Arc::new(state), Router::new(), Router::new())
}

async fn send(
    app: Router,
    method: Method,
    path: &str,
    request_type: &str,
    body: &'static str,
) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, request_type)
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        content_type,
        body: bytes.to_vec(),
    }
}

#[rstest]
#[case::list(Method::GET, "/v1/traces", "")]
#[case::query(Method::POST, "/v1/traces/query", r#"{"sql":"select 1"}"#)]
#[case::query_help(Method::GET, "/v1/traces/query/help", "")]
#[case::trace(Method::GET, "/v1/traces/trace-1", "")]
#[case::span(Method::GET, "/v1/traces/trace-1/spans/span-1", "")]
#[case::span_error(Method::GET, "/v1/traces/trace-1/spans/span-1/error", "")]
#[tokio::test]
async fn reads_without_a_receiver_answer_not_implemented(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let reply = send(
        application(MASTER_CONFIG, None),
        method,
        path,
        "application/json",
        body,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        reply.content_type,
        Some(HeaderValue::from_static("application/json"))
    );
    let detail = format!(r#"{{"detail":"{}"}}"#, AccessError::Unavailable);
    assert_eq!(reply.body, detail.into_bytes());
}

// the oracle reads only UTF-8 bodies, so the protobuf error bytes are checked here
#[rstest]
#[case::json("application/json", "{}")]
#[case::protobuf("application/x-protobuf", "")]
#[tokio::test]
async fn ingest_without_a_receiver_answers_an_otlp_not_implemented(
    #[case] content_type: &str,
    #[case] body: &'static str,
) {
    let app = application(MASTER_CONFIG, None);
    let reply = send(app, Method::POST, "/v1/traces", content_type, body).await;
    let message = AccessError::Unavailable.to_string();
    let (expected, media_type) = encode_otlp_response(Some(content_type), Some(&message));
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        reply.content_type,
        Some(HeaderValue::from_static(media_type))
    );
    assert_eq!(reply.body, expected);
}

#[tokio::test]
async fn an_injected_receiver_serves_ingest_reads_and_queries() {
    let receiver = Arc::new(CountingReceiver::default());
    let runtime: Arc<dyn TraceRuntime> = Arc::<CountingReceiver>::clone(&receiver);
    let app = application(MASTER_CONFIG, Some(runtime));
    let json = "application/json";
    let ingested = send(app.clone(), Method::POST, "/v1/traces", json, "{}").await;
    assert_eq!(ingested.status, StatusCode::OK);
    assert_eq!(receiver.ingests.load(Ordering::SeqCst), 1);
    let sql = r#"{"sql":"select 1"}"#;
    let queried = send(app.clone(), Method::POST, "/v1/traces/query", json, sql).await;
    assert_eq!(queried.status, StatusCode::OK);
    assert_eq!(queried.body, QUERY_ANSWER.as_bytes());
    let seen = receiver.queries.sql.lock().unwrap().clone();
    assert_eq!(seen, ["select 1"]);
    let help = send(app.clone(), Method::GET, "/v1/traces/query/help", json, "").await;
    assert_eq!(help.body, QUERY_ANSWER.as_bytes());
    let listed = send(app.clone(), Method::GET, "/v1/traces", json, "").await;
    assert_eq!(listed.status, StatusCode::OK);
    let missing = send(app, Method::GET, "/v1/traces/trace-1", json, "").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let traces = receiver.traces.lock().unwrap().clone();
    assert_eq!(traces, ["trace-1"]);
}

#[rstest]
#[case::span("/v1/traces/trace-1/spans/span-1", "Span span-1 not found")]
#[case::span_error(
    "/v1/traces/trace-1/spans/span-1/error",
    "Span diagnostic not found or no longer available"
)]
#[tokio::test]
async fn receiver_missing_span(#[case] path: &str, #[case] detail: &str) {
    let receiver = Arc::new(CountingReceiver::default());
    let app = application(MASTER_CONFIG, Some(receiver));
    let read = send(app, Method::GET, path, "application/json", "").await;
    assert_eq!(read.status, StatusCode::NOT_FOUND);
    assert_eq!(
        read.body,
        format!(r#"{{"detail":"{detail}"}}"#).into_bytes()
    );
}

#[rstest]
#[case::list(Method::GET, "/traces")]
#[case::openai(Method::GET, "/openai/v1/traces")]
#[case::vendor(Method::POST, "/anthropic/v1/traces")]
#[case::ingest(Method::POST, "/traces")]
#[tokio::test]
async fn trace_aliases_are_absent(#[case] method: Method, #[case] path: &str) {
    let reply = send(
        application(MASTER_CONFIG, None),
        method,
        path,
        "application/json",
        "{}",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, br#"{"detail":"Not Found"}"#);
}

#[tokio::test]
async fn trace_reads_sit_behind_key_auth() {
    let request = Request::get("/v1/traces").body(Body::empty()).unwrap();
    let response = application(MASTER_CONFIG, None)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn query_secret_precedes_receiver() {
    let reply = send(
        application("model_list: []", None),
        Method::POST,
        "/v1/traces/query",
        "application/json",
        r#"{"sql":"select 1"}"#,
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.body,
        br#"{"detail":"Trace SQL queries require a configured proxy master key"}"#
    );
}
