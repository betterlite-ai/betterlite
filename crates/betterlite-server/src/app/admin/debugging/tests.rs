#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_models::decisions::Json;
use betterlite_server_management::management_effects::fixtures::harness::parent_span;
use betterlite_server_management::management_payload::otel_span::ManagementSpanTransport as _;
use indexmap::IndexMap;
use opentelemetry::trace::Span as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use tower::ServiceExt as _;

use super::mount;
use crate::debug_routes::cache_memory::CacheSource as _;
use crate::routes::{self, key_auth::with_key_auth};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER: &str = "Bearer oracle-master";
const COUNTS: &str = "/memory-usage-in-mem-cache";
const ITEMS: &str = "/memory-usage-in-mem-cache-items";

fn state(environment: BTreeMap<String, String>) -> Arc<ServerState> {
    configured_state(environment, "")
}

fn configured_state(environment: BTreeMap<String, String>, settings: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!(
        "general_settings:\n  master_key: oracle-master\n{settings}"
    ))
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn protected(server: &Arc<ServerState>) -> Router {
    with_key_auth(mount(Router::new(), server), server)
}

async fn send(app: Router, method: Method, path: &str, key: Option<&str>) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    app.oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[rstest]
#[case::asyncio(Method::GET, "/debug/asyncio-tasks")]
#[case::gc(Method::POST, "/debug/memory/gc/configure")]
#[case::summary(Method::GET, "/debug/memory/summary")]
#[case::details(Method::GET, "/debug/memory/details")]
#[case::counts(Method::GET, COUNTS)]
#[case::items(Method::GET, ITEMS)]
#[case::spans(Method::GET, "/otel-spans")]
#[tokio::test]
async fn requires_key(#[case] method: Method, #[case] path: &str) {
    let server = state(BTreeMap::new());
    let response = send(protected(&server), method, path, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "auth_error");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(body["error"]["code"], "401");
}

#[rstest]
#[case::counts(COUNTS)]
#[case::items(ITEMS)]
#[tokio::test]
async fn cache_refuses_nonmaster(#[case] path: &str) {
    let server = state(BTreeMap::new());
    let app = routes::tests::router(server, Router::new(), Router::new());
    let response = send(app, Method::GET, path, Some("Bearer sk-other")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

fn populate(server: &ServerState) {
    let options = CacheOptions {
        ttl: Some(600.0_f64),
        local_only: true,
        refresh_ttl: false,
    };
    let auth = &server.shared.auth_cache;
    auth.tier("user")
        .set_cache("user", &Json::Bool(true), options);
    let digest = "a".repeat(64);
    auth.tier(&digest)
        .set_cache(&digest, &Json::Bool(false), options);
    let logging = server.shared.proxy_logging.internal_usage_cache();
    logging.set_cache("usage", &Json::Text("sample".to_owned()), options);
    server
        .shared
        .cache
        .set_cache("rpm", &Json::Text("17".to_owned()), options);
}

#[test]
fn expired_entries_leave_no_ttl() {
    let memory = LocalMemoryOps::new(1024, Arc::new(|| 10.0_f64)).unwrap();
    memory
        .set_cache("stale", CacheValue::Integer(1), Some(-1.0_f64))
        .unwrap();
    assert_eq!(memory.ttl_entries().unwrap().len(), 1);
    let snapshot = memory.snapshot();
    assert!(snapshot.cache_dict.is_empty());
    assert!(snapshot.ttl_dict.is_empty());
}

#[tokio::test]
async fn router_installed_after_mount() {
    let server = state(BTreeMap::new());
    let app = protected(&server);
    populate(&server);
    assert!(
        server
            .shared
            .router
            .install_from_config(&server.config, false, RouterConstruction::default())
            .unwrap()
    );
    let response = send(app, Method::GET, ITEMS, Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let maps: BTreeMap<String, BTreeMap<String, Json>> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        maps["llm_router_cache"]["rpm"],
        Json::Number(Number::from(17_i64))
    );
    assert!(maps["llm_router_ttl"].contains_key("rpm"));
}

#[tokio::test]
async fn master_sees_live_counts() {
    let server = state(BTreeMap::new());
    let app = protected(&server);
    populate(&server);
    let response = send(app, Method::GET, COUNTS, Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let counts: BTreeMap<String, usize> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        counts,
        BTreeMap::from([
            ("num_items_in_user_api_key_cache".to_owned(), 4),
            ("num_items_in_llm_router_cache".to_owned(), 0),
            ("num_items_in_proxy_logging_obj_cache".to_owned(), 2),
        ])
    );
}

#[tokio::test]
async fn master_sees_partitioned_items() {
    let server = state(BTreeMap::new());
    let app = routes::tests::router(Arc::clone(&server), Router::new(), Router::new());
    populate(&server);
    let response = send(app, Method::GET, ITEMS, Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let maps: BTreeMap<String, BTreeMap<String, Json>> = serde_json::from_slice(&bytes).unwrap();
    let digest = "a".repeat(64);
    assert_eq!(maps["user_api_key_cache"]["user"], Json::Bool(true));
    assert_eq!(maps["user_key_object_cache"][&digest], Json::Bool(false));
    assert_eq!(
        maps["proxy_logging_obj_cache"]["usage"],
        Json::Text("sample".to_owned())
    );
    assert!(maps["user_api_key_ttl"].contains_key("user"));
    assert!(maps["user_key_object_ttl"].contains_key(&digest));
    assert!(maps["proxy_logging_obj_ttl"].contains_key("usage"));
    assert!(maps["llm_router_cache"].is_empty());
    assert!(maps["llm_router_ttl"].is_empty());
}

#[tokio::test]
async fn no_profile_is_not_found() {
    let server = state(BTreeMap::new());
    let response = send(
        protected(&server),
        Method::GET,
        "/memory-usage",
        Some(MASTER),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::disabled("/memory-usage")]
#[case::unregistered("/debug/memory/unknown")]
#[tokio::test]
async fn absent_paths_skip_auth(#[case] path: &str) {
    let server = state(BTreeMap::new());
    let response = send(protected(&server), Method::GET, path, None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn other_debug_paths_stay_blocked() {
    let server = state(BTreeMap::new());
    let path = "/debug/memory/unlisted";
    let unrelated = Router::new().route(path, get(|| async { "other" }));
    let app = with_key_auth(mount(unrelated, &server), &server);
    let response = send(app, Method::GET, path, Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(&*bytes, br#"{"detail":"Not Found"}"#);
}

#[rstest]
#[case::asyncio(Method::GET, "/debug/asyncio-tasks")]
#[case::summary(Method::GET, "/debug/memory/summary")]
#[case::details(Method::GET, "/debug/memory/details")]
#[case::gc(Method::POST, "/debug/memory/gc/configure")]
#[tokio::test]
async fn master_reaches_runtime_routes(#[case] method: Method, #[case] path: &str) {
    let server = state(BTreeMap::new());
    let response = send(protected(&server), method, path, Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
}

#[rstest]
#[case::missing_key(None, StatusCode::UNAUTHORIZED)]
#[case::master(Some(MASTER), StatusCode::NOT_IMPLEMENTED)]
#[tokio::test]
async fn profile_enables_keyed_route(#[case] key: Option<&str>, #[case] status: StatusCode) {
    let server = state(BTreeMap::from([(
        "LITELLM_PROFILE".to_owned(),
        "TRUE".to_owned(),
    )]));
    let response = send(protected(&server), Method::GET, "/memory-usage", key).await;
    assert_eq!(response.status(), status);
}

#[tokio::test]
async fn master_sees_empty_spans() {
    let server = state(BTreeMap::new());
    assert!(server.callback_loggers.management.is_none());
    assert_empty_spans(protected(&server)).await;
}

#[tokio::test]
async fn private_exporter_hides_spans() {
    let server = configured_state(
        BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]),
        "litellm_settings:\n  callbacks: [\"otel\"]\n",
    );
    let app = protected(&server);
    let telemetry = server.callback_loggers.management.as_ref().unwrap();
    let parent = parent_span();
    let payload = ManagementPayload {
        route: "/user/info".to_owned(),
        request_data: BTreeMap::new(),
        response: None,
        exception: None,
        start_time: SpanTime::Missing,
        end_time: SpanTime::Missing,
    };
    assert!(parent.lock().is_recording());
    telemetry
        .success_hook(&payload, Some(&parent))
        .await
        .unwrap();
    assert!(!parent.lock().is_recording());
    assert_empty_spans(app).await;
}

async fn assert_empty_spans(app: Router) {
    let response = send(app, Method::GET, "/otel-spans", Some(MASTER)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: BTreeMap<String, Json> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["otel_spans"], Json::List(Vec::new()));
    assert_eq!(
        body["spans_grouped_by_parent"],
        Json::Object(IndexMap::new())
    );
    assert_eq!(body["most_recent_parent"], Json::Null);
}
