#![cfg(test)]

mod read_router;
mod update_router;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_error::envelope::WireField;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::Operation;
use super::projection::{response_cost, wire_text};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::tests::support::context;
use crate::api::vector_search_routes::{registry::Stores, routes};
use crate::auth::route_match::admit;
use crate::pre_call::route_type::RouteType;
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;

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
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&format!(
        "general_settings: {{master_key: sk-master}}
litellm_settings: {{api_base: 'http://{address}/v1', api_key: sk-provider}}
vector_store_registry:
  - vector_store_name: managed
    litellm_params: {{vector_store_id: registered, custom_llm_provider: openai, api_base: 'http://{address}/managed', api_key: sk-registered}}
  - vector_store_name: unsupported
    litellm_params: {{vector_store_id: vs_azure, custom_llm_provider: azure, api_base: 'http://{address}/azure'}}",
        address = server.address
    )).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    (app, server)
}

pub(crate) async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

// ConfigLoader::load joins its own thread, so it runs off the Tokio worker
async fn loaded(source: String, lookup: BTreeMap<String, String>) -> Config {
    let mut loading = JoinSet::new();
    loading.spawn_blocking(move || ConfigLoader { lookup }.load(&source));
    loading.join_next().await.unwrap().unwrap().unwrap()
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
    let detail = r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#;
    assert_eq!(body, serde_json::from_str::<JsonValue>(detail).unwrap());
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

fn assert_error(body: &JsonValue, kind: &str, code: &str, param: &JsonValue) {
    assert_eq!(body.pointer("/error/type"), Some(&JsonValue::from(kind)));
    assert_eq!(body.pointer("/error/code"), Some(&JsonValue::from(code)));
    assert_eq!(body.pointer("/error/param"), Some(param));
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
    assert_error(&missing, "authentication_error", "401", &JsonValue::Null);
    let mut wrong = request(method, path, "{}");
    wrong
        .headers_mut()
        .insert("authorization", "Bearer sk-invalid".parse().unwrap());
    let (_, invalid) = send(app, wrong, StatusCode::UNAUTHORIZED).await;
    assert_error(&invalid, "authentication_error", "401", &JsonValue::Null);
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
    assert_error(&body, kind, status.as_str(), &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert_eq!(headers.get("llm_provider-retry-after").unwrap(), "17");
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
        &JsonValue::from("request_body"),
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

#[test]
fn segment_and_method_boundaries() {
    assert_eq!(
        Operation::resolve("/vector_stores", "GET"),
        Some(Operation::List)
    );
    assert_eq!(
        Operation::resolve("/v1/vector_stores/id", "DELETE"),
        Some(Operation::Delete("id"))
    );
    assert_eq!(Operation::resolve("/vector_stores/", "GET"), None);
    assert_eq!(Operation::resolve("/v1/vector_stores/id", "PATCH"), None);
    assert_eq!(Operation::resolve("/vector_stores", "POST"), None);
    assert_eq!(Operation::resolve("/vector_stores/a/b", "GET"), None);
    assert_eq!(
        Operation::resolve("/v1/vector_stores/a/files", "POST"),
        None
    );
    assert_eq!(
        Operation::resolve("/v1/vector_stores/a/b/search", "POST"),
        None
    );
    assert_eq!(
        Operation::resolve("/vector_stores/search", "POST"),
        Some(Operation::Update("search"))
    );
    assert_eq!(
        Operation::resolve("/v1/vector_stores/item", "GET"),
        Some(Operation::Retrieve("item"))
    );
}

#[rstest]
#[case::base("api_base")]
#[case::alias("base_url")]
#[case::override_headers("extra_headers")]
#[case::mock("mock_response")]
#[tokio::test]
async fn blocks_update_redirects(#[case] field: &str) {
    let (app, server) = gateway("200 OK", STORE);
    let mut call = request(Method::POST, PATH, &format!(r#"{{"{field}":"reserved"}}"#));
    call.extensions_mut().insert(master_caller());
    let (_, body) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(format!(
            "{field} is reserved for server configuration"
        )))
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::caller_key(r#""api_key":"sk-custom""#)]
#[case::user_config(r#""user_config":{}"#)]
#[tokio::test]
async fn direct_call_skips_overrides(#[case] field: &str) {
    let (app, server) = gateway("200 OK", STORE);
    let payload = format!(r#"{{{field},"router_settings_override":{{"timeout":"invalid"}}}}"#);
    let mut call = request(Method::POST, PATH, &payload);
    call.extensions_mut().insert(master_caller());
    send(app, call, StatusCode::OK).await;
    assert!(finish(server).await.unwrap().line.contains("/vs_path"));
}

#[tokio::test]
async fn timeout_override_is_validated() {
    let (app, server) = gateway("200 OK", STORE);
    let call = request(
        Method::POST,
        PATH,
        r#"{"router_settings_override":{"timeout":"invalid"}}"#,
    );
    let (_, body) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert!(body.to_string().contains("timeout"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn registered_tls_policy_is_used() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], STORE),
        Duration::ZERO,
    )
    .unwrap();
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&format!(
        "litellm_settings: {{ssl_verify: false}}
credential_list:
  - credential_name: verified
    credential_info: {{}}
    credential_values: {{ssl_verify: true}}
vector_store_registry:
  - vector_store_name: managed
    litellm_params: {{vector_store_id: registered, custom_llm_provider: openai, api_base: 'http://{}/v1', litellm_credential_name: verified}}",
        server.address
    )).unwrap();
    let state = state_for(&config);
    let env = BTreeMap::from([(
        "SSL_CERT_FILE".to_owned(),
        "/nonexistent/ca-for-vector-stores".to_owned(),
    )]);
    let injected = shared(
        Arc::clone(&state.executor.model_cost),
        state.shared.client.clone(),
        env,
    )
    .unwrap();
    let configured = Arc::new(ServerState::new(
        &config,
        Arc::clone(&state.executor),
        Arc::new(injected),
    ));
    let app = routes(&configured, ProcessorSettings::default());
    let mut call = request(Method::GET, "/vector_stores/registered", "");
    call.extensions_mut().insert(master_caller());
    send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn hidden_fields_become_headers() {
    let response = r#"{"object":"list","data":[],"_hidden_params":{"model_id":"model-1","response_cost":0.25,"additional_headers":{"x-region":"west"}}}"#;
    let (app, server) = gateway("200 OK", response);
    let (headers, body) = send(
        app,
        request(Method::GET, "/vector_stores", ""),
        StatusCode::OK,
    )
    .await;
    assert!(body.get("_hidden_params").is_none());
    assert_eq!(headers.get("x-region").unwrap(), "west");
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "model-1");
    assert_eq!(headers.get("x-litellm-response-cost").unwrap(), "0.25");
    finish(server).await.unwrap();
}

#[test]
fn absent_error_fields_stay_null() {
    assert_eq!(wire_text(&WireField::Text("None".to_owned())), None);
    assert_eq!(wire_text(&WireField::Null), None);
    assert_eq!(wire_text(&WireField::MISSING), None);
    assert_eq!(
        wire_text(&WireField::Text("field".to_owned())).as_deref(),
        Some("field")
    );
}

#[test]
fn vector_response_cost_preserves_route_defaults() {
    let data = Object::new();
    let hidden = serde_json::from_str(r#"{"response_cost":0.25}"#).unwrap();
    let cost = |route, params| response_cost(route, params, &data);
    assert_eq!(cost(RouteType::VectorStoreSearch, &data), None);
    assert_eq!(
        cost(RouteType::VectorStoreSearch, &hidden),
        Some(JsonValue::from(0.25_f64))
    );
    assert_eq!(
        cost(RouteType::VectorStoreCreate, &hidden),
        Some(JsonValue::from("0.0"))
    );
    assert_eq!(
        cost(RouteType::VectorStoreList, &data),
        Some(JsonValue::from("0.0"))
    );
    assert_eq!(
        cost(RouteType::VectorStoreUpdate, &hidden),
        Some(JsonValue::from(0.25_f64))
    );
}

#[rstest]
#[case::list(
    Operation::List,
    RouteType::VectorStoreList,
    r#"{"limit":20,"order":"desc"}"#
)]
#[case::retrieve(
    Operation::Retrieve("vs_path"),
    RouteType::VectorStoreRetrieve,
    r#"{"vector_store_id":"vs_path"}"#
)]
#[case::delete(
    Operation::Delete("vs_path"),
    RouteType::VectorStoreDelete,
    r#"{"vector_store_id":"vs_path"}"#
)]
#[case::update(Operation::Update("vs_path"), RouteType::VectorStoreUpdate, RENAME)]
#[tokio::test]
async fn processor_receives_route_data(
    #[case] operation: Operation<'_>,
    #[case] expected: RouteType,
    #[case] fields: &str,
) {
    let stores = Stores::new(&state_for(&empty_config()), None).unwrap();
    let key = context(r#"{"user_role":"internal_user"}"#)
        .principal
        .source_key
        .0
        .unwrap();
    let (parts, _) = request(Method::POST, PATH, RENAME).into_parts();
    let (route, data) = operation
        .data(&stores, &key, &parts, RENAME.as_bytes())
        .await
        .unwrap();
    assert_eq!(RouteType::from(route), expected);
    assert_eq!(
        JsonValue::Object(data),
        serde_json::from_str::<JsonValue>(fields).unwrap()
    );
}

#[tokio::test]
async fn provider_error_call_id() {
    let server = serve(
        reply(
            "404 Not Found",
            &[("content-type", "application/json")],
            "[]",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "general_settings: {{include_call_id_in_error_body: true}}
litellm_settings: {{api_base: 'http://{}/v1', api_key: sk-provider}}",
        server.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut call = request(Method::GET, PATH, "");
    call.extensions_mut().insert(master_caller());
    let (_, body) = send(app, call, StatusCode::NOT_FOUND).await;
    assert_eq!(
        body.pointer("/error/litellm_call_id"),
        Some(&JsonValue::from("stores-call"))
    );
    assert_eq!(
        finish(server).await.unwrap().line,
        "GET /v1/vector_stores/vs_path HTTP/1.1"
    );
}

#[tokio::test]
async fn shared_router_keeps_search_and_create() {
    admit("/vector_stores/a/b/search", "POST").unwrap();
    admit("/v1/indexes", "GET").unwrap();
    admit("/vector_stores/a/b/unknown", "POST").unwrap_err();
    admit("/unrelated/path", "GET").unwrap_err();

    let app = routes(&state_for(&empty_config()), ProcessorSettings::default());
    let mut call = request(Method::GET, "/vector_stores/a/b/search", "");
    call.extensions_mut().insert(master_caller());
    let (headers, denied_method) = send(app.clone(), call, StatusCode::METHOD_NOT_ALLOWED).await;
    assert_eq!(headers.get("allow").unwrap(), "POST");
    assert_eq!(
        denied_method.get("detail"),
        Some(&JsonValue::from("Method Not Allowed"))
    );
    let mut unknown = request(Method::GET, "/vector_stores/a/b/unknown", "");
    unknown.extensions_mut().insert(master_caller());
    let (_, missing) = send(app, unknown, StatusCode::NOT_FOUND).await;
    assert_eq!(missing.get("detail"), Some(&JsonValue::from("Not Found")));

    let create = request(Method::POST, "/vector_stores", r#"{"name":"notes"}"#);
    let created = success(create, STORE, "POST /v1/vector_stores").await;
    assert!(created.body.contains("notes"));

    let (mounted, server) = gateway("200 OK", STORE);
    let mut search = request(Method::POST, "/vector_stores/a/b/search", "{}");
    search.headers_mut().remove("authorization");
    let (_, denied) = send(mounted, search, StatusCode::UNAUTHORIZED).await;
    assert_error(&denied, "authentication_error", "401", &JsonValue::Null);
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::get(Method::GET, "/vector_stores/vs_a/search")]
#[case::delete(Method::DELETE, "/v1/vector_stores/vs_a/search")]
#[case::nested_get(Method::GET, "/v1/vector_stores/a/b/search")]
#[case::nested_delete(Method::DELETE, "/vector_stores/a%2Fb/search")]
#[tokio::test]
async fn search_allows_only_post(#[case] method: Method, #[case] path: &str) {
    let (app, server) = gateway("200 OK", STORE);
    let call = request(method, path, "");
    let (headers, body) = send(app, call, StatusCode::METHOD_NOT_ALLOWED).await;
    assert_eq!(headers.get("allow").unwrap(), "POST");
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from("Method Not Allowed"))
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::update(Method::POST)]
#[case::delete(Method::DELETE)]
#[case::retrieve(Method::GET)]
#[tokio::test]
async fn unsupported_store_is_a_local_failure(#[case] method: Method) {
    let (app, server) = gateway("200 OK", STORE);
    let call = request(method, "/v1/vector_stores/vs_azure", "{}");
    let (headers, body) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_error(&body, "internal_server_error", "500", &JsonValue::Null);
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    assert!(!headers.contains_key("retry-after"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::ordinary("", StatusCode::BAD_REQUEST)]
#[case::credentials("api_key: sk-stored", StatusCode::OK)]
#[case::config("user_config: {}", StatusCode::OK)]
#[tokio::test]
async fn read_override_precedence(#[case] field: &str, #[case] status: StatusCode) {
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], STORE),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "litellm_settings: {{api_base: 'http://{}/v1'}}
vector_store_registry:
  - vector_store_name: managed
    litellm_params:
      vector_store_id: vs_path
      custom_llm_provider: openai
      router_settings_override: {{timeout: invalid}}
      {field}",
        mock.address
    );
    let config = loaded(source, BTreeMap::new()).await;
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut call = request(Method::GET, PATH, "");
    call.extensions_mut().insert(master_caller());
    let (_, body) = send(app, call, status).await;
    if status == StatusCode::OK {
        assert_eq!(
            finish(mock).await.unwrap().line,
            "GET /v1/vector_stores/vs_path HTTP/1.1"
        );
    } else {
        assert!(body.to_string().contains("timeout"));
        assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
    }
}
