use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::otlp_response::encode_otlp_response;
use betterlite_logging::trace_types::{SpanDetail, SpanErrorPage, Trace, TracePage, TraceScope};
use betterlite_tracing::storage::trace_store::SpanErrorTarget;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::routes::router;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use crate::tracing_routes::access::{AccessError, Tenant};
use crate::tracing_routes::query::{QueryRunError, QueryScope, TraceQueryStore};
use crate::tracing_routes::receiver::{IngestError, TraceReadError, TraceRuntime};

const MASTER_CONFIG: &str = "general_settings:\n  master_key: sk-master\n";
const QUERY_ANSWER: &str = r#"{"rows":[]}"#;

#[derive(Default)]
struct RecordedQueries {
    sql: Mutex<Vec<String>>,
}

#[async_trait]
impl TraceQueryStore for RecordedQueries {
    async fn query_sql(
        &self,
        sql: &str,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        let mut seen = self.sql.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(sql.to_owned());
        Ok(QUERY_ANSWER.to_owned())
    }

    async fn query_help(
        &self,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        Ok(QUERY_ANSWER.to_owned())
    }
}

// a working receiver the lifespan would start, so the test sees what the routes hand it
#[derive(Default)]
struct CountingReceiver {
    ingests: AtomicUsize,
    traces: Mutex<Vec<String>>,
    queries: Arc<RecordedQueries>,
}

#[async_trait]
impl TraceRuntime for CountingReceiver {
    async fn ingest(
        &self,
        _body: Body,
        _content_type: Option<&str>,
        _content_encoding: Option<&str>,
        _tenant: &Tenant,
    ) -> Result<usize, IngestError> {
        self.ingests.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn list_traces(
        &self,
        _scope: &TraceScope,
        _window: (i64, i64),
        _cursor: Option<&str>,
    ) -> Result<TracePage, TraceReadError> {
        Ok(TracePage {
            data: Vec::new(),
            next_cursor: None,
        })
    }

    async fn get_trace(
        &self,
        trace_id: &str,
        _scope: &TraceScope,
        _trace_ref: &str,
    ) -> Result<Option<Trace>, TraceReadError> {
        let mut seen = self.traces.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(trace_id.to_owned());
        Ok(None)
    }

    async fn get_span(
        &self,
        _: &str,
        _: &str,
        _: &TraceScope,
        _: &str,
    ) -> Result<Option<SpanDetail>, TraceReadError> {
        Ok(None)
    }

    async fn get_span_error(
        &self,
        _target: SpanErrorTarget<'_>,
        _scope: &TraceScope,
        _cursor: Option<&str>,
    ) -> Result<Option<SpanErrorPage>, TraceReadError> {
        Ok(None)
    }

    fn query_store(&self) -> Arc<dyn TraceQueryStore> {
        Arc::<RecordedQueries>::clone(&self.queries)
    }
}

struct Reply {
    status: StatusCode,
    content_type: Option<HeaderValue>,
    body: Vec<u8>,
}

// the whole proxy router over a Shared that carries the receiver, as the lifespan hands it over
fn application(source: &str, receiver: Option<Arc<dyn TraceRuntime>>) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let (executor, mut values) = executor_and_shared(&config);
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
    let missing = send(app, Method::GET, "/v1/traces/trace-1", json, "").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let traces = receiver.traces.lock().unwrap().clone();
    assert_eq!(traces, ["trace-1"]);
}

#[rstest]
#[case::list(Method::GET)]
#[case::ingest(Method::POST)]
#[tokio::test]
async fn the_unversioned_trace_path_is_not_found(#[case] method: Method) {
    let reply = send(
        application(MASTER_CONFIG, None),
        method,
        "/traces",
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
