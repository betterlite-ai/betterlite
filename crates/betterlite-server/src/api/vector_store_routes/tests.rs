#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::Operation;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::tests::support::context;
use crate::api::vector_search_routes::{registry::Stores, routes};
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};

const STORE: &str = r#"{"id":"vs_a","object":"vector_store"}"#;
const DELETED: &str = r#"{"id":"vs_a","object":"vector_store.deleted","deleted":true}"#;
const PAGE: &str = r#"{"object":"list","data":[{"id":"vs_a"}],"has_more":true,"first_id":"vs_a","last_id":"vs_a"}"#;
const RENAME: &str = r#"{"vector_store_id":"vs_body","name":"renamed","metadata":{"tag":"x"}}"#;
const PATH: &str = "/v1/vector_stores/vs_path";
const KEY: &str = "Bearer sk-master";

fn gateway(status: &str, body: &str) -> (Router, Serving) {
    let answer = reply(
        status,
        &[("content-type", "application/json"), ("retry-after", "17")],
        body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let config=ConfigLoader{lookup:BTreeMap::<String,String>::new()}.load(&format!(
        "general_settings: {{master_key: sk-master}}
litellm_settings: {{api_base: 'http://{address}/v1', api_key: sk-provider}}
vector_store_registry:
  - vector_store_name: managed
    litellm_params: {{vector_store_id: registered, custom_llm_provider: openai, api_base: 'http://{address}/managed', api_key: sk-registered}}",address=server.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    (app, server)
}

async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

fn request(method: Method, path: &str, payload: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", KEY)
        .header("x-litellm-call-id", "stores-call")
        .body(Body::from(payload.to_owned()))
        .unwrap()
}

async fn send(app: Router, request: Request<Body>, status: StatusCode) -> (HeaderMap, JsonValue) {
    let (parts, stream) = app.oneshot(request).await.unwrap().into_parts();
    let body = to_bytes(stream, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, status, "{body:?}");
    assert_eq!(
        parts.headers.get("content-type").unwrap(),
        "application/json"
    );
    (parts.headers, serde_json::from_slice(&body).unwrap())
}

async fn success(call: Request<Body>, answer: &str, expected: &str) -> Captured {
    let (app, server) = gateway("200 OK", answer);
    let (headers, body) = send(app, call, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(answer).unwrap());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    assert_eq!(
        headers.get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, format!("{expected} HTTP/1.1"));
    let provider = if expected.contains("/managed/") {
        "sk-registered"
    } else {
        "sk-provider"
    };
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {provider}"))
    );
    assert!(!wire.head.contains("sk-master"));
    wire
}

#[rstest]
#[case::short(Method::GET, "/vector_stores/vs_a", STORE)]
#[case::versioned(Method::GET, "/v1/vector_stores/vs_a", STORE)]
#[case::delete(Method::DELETE, "/vector_stores/vs_a", DELETED)]
#[case::delete_versioned(Method::DELETE, "/v1/vector_stores/vs_a", DELETED)]
#[tokio::test]
async fn retrieve_and_delete_use_path(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
) {
    let target = format!("{method} /v1/vector_stores/vs_a");
    let call = request(
        method,
        &format!("{path}?extra_query=ignored&limit=bad"),
        r#"{"vector_store_id":"vs_body","custom_llm_provider":"other"}"#,
    );
    assert!(success(call, answer, &target).await.body.is_empty());
}

#[rstest]
#[case::short("/vector_stores", "limit=20&order=desc")]
#[case::versioned("/v1/vector_stores", "limit=20&order=desc")]
#[case::explicit(
    "/vector_stores?after=&before=vs_z&limit=0&order=sideways&unknown=skip",
    "after=&before=vs_z&limit=0&order=sideways"
)]
#[case::last(
    "/v1/vector_stores?limit=bad&limit=-1&after=a%20b&order=&vector_store_id=registered",
    "after=a+b&limit=-1&order="
)]
#[tokio::test]
async fn list_query_defaults(#[case] path: &str, #[case] query: &str) {
    let call = request(Method::GET, path, r#"{"limit":99}"#);
    let target = format!("GET /v1/vector_stores?{query}");
    assert!(success(call, PAGE, &target).await.body.is_empty());
}

#[tokio::test]
async fn invalid_limit_names_query() {
    let (app, server) = gateway("200 OK", PAGE);
    let call = request(Method::GET, "/v1/vector_stores?limit=bad", "");
    let (_, body) = send(app, call, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(body,serde_json::from_str::<JsonValue>(r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#).unwrap());
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::versioned(PATH, RENAME, "v1", "vs_body")]
#[case::short("/vector_stores/vs_path", RENAME, "v1", "vs_body")]
#[case::absent(PATH, r#"{"name":"renamed","metadata":{"tag":"x"}}"#, "v1", "vs_path")]
#[case::overlay("/vector_stores/registered", RENAME, "managed", "registered")]
#[tokio::test]
async fn update_body_id_is_not_overwritten(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] base: &str,
    #[case] id: &str,
) {
    let answer = format!(r#"{{"id":"{id}","object":"vector_store","name":"renamed"}}"#);
    let target = format!("POST /{base}/vector_stores/{id}");
    let wire = success(request(Method::POST, path, payload), &answer, &target).await;
    let sent: JsonValue = serde_json::from_str(&wire.body).unwrap();
    assert_eq!(sent.get("name"), Some(&JsonValue::from("renamed")));
    assert_eq!(sent.pointer("/metadata/tag"), Some(&JsonValue::from("x")));
    assert!(sent.get("vector_store_id").is_none());
}

#[rstest]
#[case::get(Method::GET)]
#[case::delete(Method::DELETE)]
#[tokio::test]
async fn registered_key_ignores_body(#[case] method: Method) {
    let target = format!("{method} /managed/vector_stores/registered");
    let call = request(method, "/vector_stores/registered", "{");
    success(call, STORE, &target).await;
}

fn assert_error(body: &JsonValue, kind: &str, code: &str, param: JsonValue) {
    assert_eq!(body.pointer("/error/type"), Some(&JsonValue::from(kind)));
    assert_eq!(body.pointer("/error/code"), Some(&JsonValue::from(code)));
    assert_eq!(body.pointer("/error/param"), Some(&param));
}

#[rstest]
#[case::retrieve(Method::GET, "/vector_stores/vs_a")]
#[case::retrieve_v1(Method::GET, "/v1/vector_stores/vs_a")]
#[case::list(Method::GET, "/vector_stores")]
#[case::list_v1(Method::GET, "/v1/vector_stores")]
#[case::update(Method::POST, "/vector_stores/vs_a")]
#[case::update_v1(Method::POST, PATH)]
#[case::delete(Method::DELETE, "/vector_stores/vs_a")]
#[case::delete_v1(Method::DELETE, "/v1/vector_stores/vs_a")]
#[tokio::test]
async fn store_route_auth_and_errors(#[case] method: Method, #[case] path: &str) {
    let (app, server) = gateway("200 OK", STORE);
    let mut call = request(method.clone(), path, "{}");
    call.headers_mut().remove("authorization");
    let (_, missing) = send(app.clone(), call, StatusCode::UNAUTHORIZED).await;
    assert_error(&missing, "authentication_error", "401", JsonValue::Null);
    let mut wrong = request(method, path, "{}");
    wrong
        .headers_mut()
        .insert("authorization", "Bearer sk-invalid".parse().unwrap());
    let (_, invalid) = send(app, wrong, StatusCode::UNAUTHORIZED).await;
    assert_error(&invalid, "authentication_error", "401", JsonValue::Null);
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::missing(
    Method::POST,
    "404 Not Found",
    StatusCode::NOT_FOUND,
    "invalid_request_error"
)]
#[case::limited(
    Method::DELETE,
    "429 Too Many Requests",
    StatusCode::TOO_MANY_REQUESTS,
    "throttling_error"
)]
#[tokio::test]
async fn provider_failure_headers(
    #[case] method: Method,
    #[case] answer: &str,
    #[case] status: StatusCode,
    #[case] kind: &str,
) {
    let (app, server) = gateway(answer, r#"{"error":{"message":"provider failed"}}"#);
    let (headers, body) = send(app, request(method, PATH, "{}"), status).await;
    assert_error(&body, kind, status.as_str(), JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    assert_eq!(headers.get("x-litellm-response-cost").unwrap(), "0");
    assert!(finish(server).await.unwrap().line.contains("vs_path"));
}

#[rstest]
#[case::encoded(Method::GET, "/vector_stores/a%2Fb")]
#[case::plain(Method::DELETE, "/v1/vector_stores/a/b")]
#[case::update(Method::POST, "/vector_stores/a%2Fb")]
#[tokio::test]
async fn rejects_path_separators(#[case] method: Method, #[case] path: &str) {
    let (app, server) = gateway("200 OK", STORE);
    let (_, body) = send(app, request(method, path, "{}"), StatusCode::NOT_FOUND).await;
    assert_eq!(body.get("detail"), Some(&JsonValue::from("Not Found")));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn null_and_malformed_updates() {
    let (app, server) = gateway("200 OK", STORE);
    let null = request(Method::POST, PATH, r#"{"vector_store_id":null}"#);
    let (_, invalid) = send(app.clone(), null, StatusCode::BAD_REQUEST).await;
    assert!(invalid.to_string().contains("vector_store_id"));
    let (_, malformed) = send(
        app,
        request(Method::POST, PATH, "{"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_error(
        &malformed,
        "invalid_request_error",
        "400",
        JsonValue::from("request_body"),
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn denied_path_precedes_body_id() {
    let mut stores = Stores::new(&state_for(&empty_config()), None).unwrap();
    stores.registry.add_store(
        serde_json::from_str(r#"{"vector_store_id":"vs_path","team_id":"owner"}"#).unwrap(),
    );
    let key = context(r#"{"user_role":"internal_user"}"#)
        .principal
        .source_key
        .0
        .unwrap();
    let (parts, _) = request(Method::POST, PATH, RENAME).into_parts();
    let response = Operation::Update("vs_path")
        .data(&stores, &key, &parts, RENAME.as_bytes())
        .await
        .unwrap_err();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes((*response).into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&bytes)
            .unwrap()
            .get("detail"),
        Some(&JsonValue::from(
            "Access denied: You do not have permission to access this vector store"
        ))
    );
}

#[tokio::test]
async fn injected_settings_reach_list() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], PAGE),
        Duration::ZERO,
    )
    .unwrap();
    let options = ProcessorSettings {
        user_model: None,
        user_temperature: Some(0.5_f64),
        user_request_timeout: Some(15.0_f64),
        user_max_tokens: Some(40),
        user_api_base: Some(format!("http://{}/custom", server.address)),
        version: Some("injected".to_owned()),
    };
    let app = routes(&state_for(&empty_config()), options);
    let mut call = request(Method::GET, "/vector_stores", "");
    call.extensions_mut().insert(master_caller());
    let (headers, _) = send(app, call, StatusCode::OK).await;
    assert_eq!(headers.get("x-litellm-version").unwrap(), "injected");
    assert_eq!(
        finish(server).await.unwrap().line,
        "GET /custom/vector_stores?limit=20&order=desc HTTP/1.1"
    );
}
