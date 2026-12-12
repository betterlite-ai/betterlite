#![cfg(test)]

mod database;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;

use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::auth::route_match::{admit, stage};
use crate::routes::tests::empty_config;
use axum::{middleware, routing::post as post_route};
use betterlite_auth::ui_session_identity::UiSessionTeams as _;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use super::registry::{Stores, registration};
use super::{routes, target_models};
use crate::api::vector_file_routes::tests::support::context;
use crate::auth::auth_identity::AuthContext;
use crate::routes::{router, tests::state_for};

const SEARCH: &str = "/v1/vector_stores/vs_a/search";
const INDEX: &str = "/v1/indexes";
const INDEX_BODY: &str = r#"{"index_name":"docs","litellm_params":{"vector_store_index":"real","vector_store_name":"azure-ai-search"}}"#;
const RESULT: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[]}"#;
const CREATE: &str = r#"{"id":"vs_a","name":"notes","object":"vector_store"}"#;
const KEY: &str = "Bearer sk-master";

fn gateway(extra: &str, lookup: BTreeMap<String, String>) -> Router {
    let config = ConfigLoader { lookup }
        .load(&format!(
            "general_settings:\n  master_key: sk-master\n{extra}"
        ))
        .unwrap();
    router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

fn provider(status: &str, body: &str) -> (Router, Serving) {
    let answer = reply(
        status,
        &[
            ("content-type", "application/json"),
            ("retry-after", "17"),
            ("x-request-id", "req-1"),
        ],
        body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let app = gateway(
        &format!(
            "litellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
            server.address
        ),
        BTreeMap::new(),
    );
    (app, server)
}

fn post(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("authorization", KEY)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "track-vector")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>, status: StatusCode) -> (HeaderMap, JsonValue) {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    assert_eq!(
        parts.headers.get("content-type").unwrap(),
        "application/json"
    );
    (parts.headers, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::short("/vector_stores/vs_a/search", "vs_a")]
#[case::versioned(SEARCH, "vs_a")]
#[case::slash("/v1/vector_stores/region/a/search", "region%2Fa")]
#[case::encoded("/vector_stores/region%2Fa/search", "region%2Fa")]
#[tokio::test]
async fn search_aliases_and_path_id(#[case] path: &str, #[case] expected: &str) {
    let (app, server) = provider("200 OK", RESULT);
    let request = post(
        path,
        r#"{"query":"hello","vector_store_id":"body_id","other":42}"#,
    );
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(RESULT).unwrap());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "track-vector");
    assert_eq!(
        headers.get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let wire = server.finish().unwrap();
    assert_eq!(
        wire.line,
        format!("POST /v1/vector_stores/{expected}/search HTTP/1.1")
    );
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-provider")
    );
    assert!(!wire.head.contains("sk-master"));
    let payload: JsonValue = serde_json::from_str(&wire.body).unwrap();
    assert_eq!(payload.get("query"), Some(&JsonValue::from("hello")));
}

#[rstest]
#[case::missing(None)]
#[case::invalid(Some("Bearer sk-wrong"))]
#[tokio::test]
async fn auth_precedes_selection(#[case] credential: Option<&str>) {
    let app = gateway("", BTreeMap::new());
    let mut request = post(SEARCH, r#"{"embedding_model":null}"#);
    request.headers_mut().remove("authorization");
    if let Some(value) = credential {
        request
            .headers_mut()
            .insert("authorization", value.parse().unwrap());
    }
    let (_, body) = send(&app, request, StatusCode::UNAUTHORIZED).await;
    assert_error(&body, "authentication_error", "401", &JsonValue::Null);
}

fn assert_error(body: &JsonValue, kind: &str, code: &str, param: &JsonValue) {
    let error = body.get("error").unwrap();
    assert_eq!(error.get("type"), Some(&JsonValue::from(kind)));
    assert_eq!(error.get("param"), Some(param));
    assert_eq!(error.get("code"), Some(&JsonValue::from(code)));
}

#[tokio::test]
async fn upstream_limit_keeps_retry_after() {
    let (app, server) = provider(
        "429 Too Many Requests",
        r#"{"error":{"message":"slow down"}}"#,
    );
    let (headers, body) = send(
        &app,
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert_error(&body, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    // A vendor header is projected under the llm_provider- prefix rather than passed as an explicit one.
    assert_eq!(headers.get("llm_provider-x-request-id").unwrap(), "req-1");
    // _handle_llm_api_exception: the proxy's own headers ride along on a provider failure
    assert_eq!(
        headers.get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(headers.get("x-litellm-response-cost").unwrap(), "0");
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "track-vector");
    assert!(headers.contains_key("x-litellm-key-spend"));
    assert!(server.finish().unwrap().line.contains("vs_a/search"));
}

#[tokio::test]
async fn malformed_provider_reply_is_a_500() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            "not a vector store reply",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = gateway(
        &format!(
            "litellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
            server.address
        ),
        BTreeMap::new(),
    );
    send(
        &app,
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    server.finish().unwrap();
}

#[tokio::test]
async fn provider_error_carries_the_call_id_when_enabled() {
    let server = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"boom"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "  include_call_id_in_error_body: true\nlitellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        body.pointer("/error/litellm_call_id"),
        Some(&JsonValue::from("track-vector"))
    );
    server.finish().unwrap();
}

#[rstest]
#[case::first(r#"{"embedding_model":null}"#, "embedding_model")]
#[case::credential(r#"{"litellm_credential_name":null}"#, "litellm_credential_name")]
#[case::model(r#"{"litellm_embedding_model":null}"#, "litellm_embedding_model")]
#[case::config(r#"{"litellm_embedding_config":null}"#, "litellm_embedding_config")]
#[case::sorted(r#"{"litellm_embedding_model":"x","litellm_embedding_config":{},"litellm_credential_name":"c","embedding_model":"y"}"#,"embedding_model")]
#[tokio::test]
async fn caller_embedding_selection_is_rejected(#[case] payload: &str, #[case] name: &str) {
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        post(SEARCH, payload),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(&format!(r#"{{"detail":{{"error":"'{name}' cannot be set in the search request body. Embedding configuration comes from the vector store's server-side registration."}}}}"#)).unwrap()
    );
}

#[tokio::test]
async fn registered_search_overlay() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "vector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      api_key: sk-server\n      api_base: http://{}/registered\n      litellm_credential_name: inner",
        server.address
    );
    let request = post(
        SEARCH,
        r#"{"query":"hello","custom_llm_provider":"gemini"}"#,
    );
    let (_, body) = send(&gateway(&config, BTreeMap::new()), request, StatusCode::OK).await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("hello")));
    let actual = server.finish().unwrap();
    assert!(
        actual
            .line
            .contains("/registered/vector_stores/vs_a/search")
    );
    assert!(actual.head.contains("sk-server"));
}

#[rstest]
#[case::omitted(
    r#"{"vector_store_name":"not-projected"}"#,
    JsonValue::Object(Object::new())
)]
#[case::nulls(r#"{"custom_llm_provider":null,"litellm_credential_name":null,"litellm_params":null}"#,serde_json::from_str::<JsonValue>(r#"{"custom_llm_provider":null,"litellm_credential_name":null}"#).unwrap())]
#[case::inner(r#"{"custom_llm_provider":"openai","litellm_credential_name":"outer","litellm_params":{"api_key":"sk-server","litellm_credential_name":"inner"}}"#,serde_json::from_str::<JsonValue>(r#"{"custom_llm_provider":"openai","litellm_credential_name":"inner","api_key":"sk-server"}"#).unwrap())]
fn registration_fields(#[case] raw: &str, #[case] expected: JsonValue) {
    let record: ManagedVectorStore = serde_json::from_str(raw).unwrap();
    assert_eq!(JsonValue::Object(registration(&record).unwrap()), expected);
}

#[rstest]
#[case::short("/vector_stores", "")]
#[case::versioned("/v1/vector_stores", "")]
#[case::null("/vector_stores", r#","target_model_names":null"#)]
#[case::empty("/vector_stores", r#","target_model_names":"""#)]
#[case::empty_list("/v1/vector_stores", r#","target_model_names":[]"#)]
#[case::empty_object("/vector_stores", r#","target_model_names":{}"#)]
#[case::off("/vector_stores", r#","target_model_names":false"#)]
#[case::zero("/v1/vector_stores", r#","target_model_names":0"#)]
#[tokio::test]
async fn create_target_models_without_enterprise(#[case] path: &str, #[case] suffix: &str) {
    let (app, server) = provider("200 OK", CREATE);
    let request = post(path, &format!(r#"{{"name":"notes"{suffix}}}"#));
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(CREATE).unwrap());
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/vector_stores HTTP/1.1");
    assert!(!sent.body.contains("target_model_names"));
    assert!(sent.body.contains("notes"));
}

#[rstest]
#[case::csv(JsonValue::from(" gpt-4, ,gemini-2.0 "),serde_json::from_str::<JsonValue>(r#"["gpt-4","","gemini-2.0"]"#).unwrap())]
#[case::list(serde_json::from_str::<JsonValue>(r#"[" x ","y"]"#).unwrap(),serde_json::from_str::<JsonValue>(r#"[" x ","y"]"#).unwrap())]
#[tokio::test]
async fn unavailable_managed_hook(#[case] names: JsonValue, #[case] parsed: JsonValue) {
    assert_eq!(
        JsonValue::Array(target_models(Some(names.clone())).unwrap()),
        parsed
    );
    let request = post(
        "/vector_stores",
        &format!(r#"{{"target_model_names":{names}}}"#),
    );
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        request,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(r#"{"detail":"Managed vector stores not configured. Please ensure the proxy is initialized with database support."}"#).unwrap()
    );
}

#[rstest]
#[case::number("1")]
#[case::object(r#"{"model":"x"}"#)]
#[case::enabled("true")]
#[tokio::test]
async fn invalid_target(#[case] value: &str) {
    let request = post(
        "/v1/vector_stores",
        &format!(r#"{{"target_model_names":{value}}}"#),
    );
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        request,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(r#"{"detail":"target_model_names must be a comma-separated string or list of model names"}"#).unwrap()
    );
}

fn index_request(method: Method, identity: AuthContext) -> Request<Body> {
    let mut request = post(INDEX, INDEX_BODY);
    *request.method_mut() = method;
    request.extensions_mut().insert(identity);
    request
}

#[rstest]
#[case::create(Method::POST, "create")]
#[case::list(Method::GET, "list")]
#[tokio::test]
async fn admin_before_database(#[case] method: Method, #[case] verb: &str) {
    let app = gateway("", BTreeMap::new());
    let (_, denied) = send(
        &app,
        index_request(method.clone(), context(r#"{"user_role":"internal_user"}"#)),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        denied,
        serde_json::from_str::<JsonValue>(&format!(r#"{{"detail":"Only proxy admins can {verb} vector store indexes. Contact your LiteLLM administrator."}}"#)).unwrap()
    );
    let (_, missing) = send(
        &app,
        index_request(method, master_caller()),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        missing,
        serde_json::to_value(BTreeMap::from([(
            "detail",
            CommonProxyErrors::DbNotConnectedError.as_str()
        )]))
        .unwrap()
    );
}

#[tokio::test]
async fn index_name_is_required() {
    let request = post(
        INDEX,
        r#"{"litellm_params":{"vector_store_index":"i","vector_store_name":"s"}}"#,
    );
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        request,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(
            r#"{"detail":[{"type":"missing","msg":"Field required","loc":["body","index_name"]}]}"#
        )
        .unwrap()
    );
}

#[tokio::test]
async fn registered_store_requires_grant() {
    let config = empty_config();
    let mut stores = Stores::new(&state_for(&config), None).unwrap();
    stores.registry.add_store(serde_json::from_str(r#"{"vector_store_id":"private","team_id":"owner","litellm_params":{"api_key":"server"}}"#).unwrap());
    let mut data = serde_json::from_str(r#"{"api_key":"caller"}"#).unwrap();
    assert!(!ObjectPermissionLookup::has_database(&stores));
    assert!(!stores.users.has_database());
    stores.load_permission("missing").await.unwrap_err();

    let credential = context(r#"{"user_role":"internal_user"}"#)
        .principal
        .source_key
        .0
        .unwrap();
    let failure = stores
        .overlay(&mut data, "private", Some(&credential))
        .await
        .unwrap_err();
    assert_eq!(failure.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes((*failure).into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&bytes).unwrap(),
        serde_json::from_str::<JsonValue>(
            r#"{"detail":"Access denied: You do not have permission to access this vector store"}"#
        )
        .unwrap()
    );
    stores
        .overlay(&mut data, "other", Some(&credential))
        .await
        .unwrap();
    assert_eq!(data.get("api_key"), Some(&JsonValue::from("caller")));
    stores.overlay(&mut data, "private", None).await.unwrap();
    assert_eq!(data.get("api_key"), Some(&JsonValue::from("server")));
}

#[rstest]
#[case::create("/v1/vector_stores",r#"{"name":"notes","custom_llm_provider":"gemini"}"#,r#"{"name":"fileSearchStores/a","displayName":"notes","createTime":"2025-01-01T00:00:00.000Z"}"#,"/v1beta/fileSearchStores")]
#[case::search(
    "/vector_stores/fileSearchStores/a/search",
    r#"{"query":["hello","world"],"custom_llm_provider":"gemini","max_num_results":3}"#,
    r#"{"candidates":[]}"#,
    "/v1beta/models/gemini-2.5-flash:generateContent"
)]
#[tokio::test]
async fn studio_dispatch(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] result: &str,
    #[case] expected: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let app = studio_gateway(&format!("http://{}", server.address));
    let (_, response) = send(&app, post(path, payload), StatusCode::OK).await;
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, format!("POST {expected} HTTP/1.1"));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
    let wire: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_studio_body(path, &response, &wire);
}

#[tokio::test]
async fn modeled_create_keeps_the_explicit_provider_override() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"name":"fileSearchStores/a","displayName":"notes","createTime":"2025-01-01T00:00:00.000Z"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small";
    let app = gateway(
        config,
        BTreeMap::from([
            (
                "GEMINI_API_BASE".to_owned(),
                format!("http://{}", server.address),
            ),
            ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
        ]),
    );
    let (_, body) = send(
        &app,
        post(
            "/v1/vector_stores",
            r#"{"name":"notes","model":"alias","custom_llm_provider":"gemini"}"#,
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("fileSearchStores/a")));
    let wire = server.finish().unwrap();
    assert_eq!(wire.line, "POST /v1beta/fileSearchStores HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
}

fn assert_studio_body(path: &str, response: &JsonValue, wire: &JsonValue) {
    if path.ends_with("/search") {
        assert_eq!(
            response.get("search_query"),
            Some(&JsonValue::from("hello world"))
        );
        assert_eq!(
            wire.pointer("/tools/0/file_search/file_search_store_names/0"),
            Some(&JsonValue::from("fileSearchStores/a"))
        );
        assert_eq!(
            wire.pointer("/generationConfig/candidateCount"),
            Some(&JsonValue::from(1_u8))
        );
    } else {
        assert_eq!(
            wire,
            &serde_json::from_str::<JsonValue>(r#"{"displayName":"notes"}"#).unwrap()
        );
        assert_eq!(
            response.get("id"),
            Some(&JsonValue::from("fileSearchStores/a"))
        );
    }
}

fn studio_gateway(base: &str) -> Router {
    let env = BTreeMap::from([
        ("GEMINI_API_BASE".to_owned(), base.to_owned()),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
    ]);
    gateway("", env)
}

#[rstest]
#[case::search(SEARCH, "search")]
#[case::create("/vector_stores", "create")]
#[tokio::test]
async fn unsupported_provider_does_not_fall_back(#[case] path: &str, #[case] operation: &str) {
    let app = gateway(
        "litellm_settings:\n  api_base: http://127.0.0.1:1/v1",
        BTreeMap::new(),
    );
    let request = post(
        path,
        r#"{"query":"hello","name":"docs","custom_llm_provider":"azure"}"#,
    );
    let response = app.oneshot(request).await.unwrap();
    assert!(!response.status().is_success());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.pointer("/error/message"),
        Some(&JsonValue::from(format!(
            "Vector store {operation} is not supported for azure"
        )))
    );
}

#[test]
fn admits_only_exact_search_paths() {
    admit("/vector_stores/long/id/search", "POST").unwrap();
    admit("/v1/indexes", "GET").unwrap();
    admit("/vector_stores/long/id/search/more", "POST").unwrap_err();
    admit("/other/example/search", "POST").unwrap_err();
}

#[rstest]
#[case::create("/vector_stores", r#"{"name":"notes","custom_llm_provider":"gemini"}"#)]
#[case::search(SEARCH, r#"{"query":"hello","custom_llm_provider":"gemini"}"#)]
#[tokio::test]
async fn studio_rate_limit(#[case] path: &str, #[case] payload: &str) {
    let server = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json"), ("retry-after", "17")],
            r#"{"error":{"message":"slow down"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = studio_gateway(&format!("http://{}", server.address));
    let (headers, body) = send(&app, post(path, payload), StatusCode::TOO_MANY_REQUESTS).await;
    assert_error(&body, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert!(server.finish().unwrap().head.contains("studio-key"));
}

#[rstest]
#[case::alias("base_url", r#""http://127.0.0.1:1""#)]
#[case::base("api_base", r#""http://127.0.0.1:1""#)]
#[case::headers("extra_headers", r#"{"authorization":"other"}"#)]
#[case::mock("mock_response", "{}")]
#[tokio::test]
async fn caller_cannot_redirect_provider(#[case] field: &str, #[case] value: &str) {
    let request = post(SEARCH, &format!(r#"{{"query":"hello","{field}":{value}}}"#));
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        request,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.to_string().contains(field));
}

#[tokio::test]
async fn non_vector_auth_is_unchanged() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master")
    .unwrap();
    let app = Router::new()
        .route(
            "/v1/completions",
            post_route(|| async { StatusCode::ACCEPTED }),
        )
        .layer(middleware::from_fn(stage))
        .layer(Extension(state_for(&config)));
    let request = Request::post("/v1/completions")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn injected_defaults_reach_sdk() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let options = ProcessorSettings {
        user_model: None,
        user_temperature: Some(0.45_f64),
        user_request_timeout: Some(30.0_f64),
        user_max_tokens: Some(60),
        user_api_base: Some(format!("http://{}/proxy", server.address)),
        version: Some("test-version".to_owned()),
    };
    let app = routes(&state_for(&empty_config()), options);
    let mut request = post(SEARCH, r#"{"query":"hello","max_num_results":3}"#);
    request.extensions_mut().insert(master_caller());
    let (headers, _body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers.get("x-litellm-version").unwrap(), "test-version");
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /proxy/vector_stores/vs_a/search HTTP/1.1");
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload.get("max_num_results"), Some(&JsonValue::from(3_u8)));
}

#[tokio::test]
async fn bad_input_never_reaches_sdk() {
    let app = gateway("", BTreeMap::new());
    let (_, body) = send(&app, post(SEARCH, "[]"), StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from("Expected an object, got list"))
    );
    let response = app
        .oneshot(post("/v1/vector_stores/other", "{}"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn registered_credential_snapshot() {
    let config=ConfigLoader{lookup:BTreeMap::<String,String>::new()}.load(
        "credential_list:\n  - credential_name: outer\n    credential_info: {}\n    credential_values: {api_key: sk-stored, max_num_results: 3}"
    ).unwrap();
    let mut stores = Stores::new(&state_for(&config), None).unwrap();
    let row =
        serde_json::from_str(r#"{"vector_store_id":"vector","litellm_credential_name":"outer"}"#)
            .unwrap();
    stores.registry.add_store(row);
    let params = stores.registry.credentials_for_vector_store("vector");
    assert_eq!(
        params.get("api_key"),
        Some(&Json::Text("sk-stored".to_owned()))
    );
    assert_eq!(
        params.get("max_num_results"),
        Some(&Json::Number(serde_json::Number::from(3_i32)))
    );
    assert!(
        stores
            .registry
            .credentials_for_vector_store("unknown")
            .is_empty()
    );
}

#[tokio::test]
async fn structured_credential_fields_reach_the_provider() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "credential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values: {{max_num_results: 3}}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      api_base: http://{}/registered\n      litellm_credential_name: stored",
        server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("hello")));
    let wire: JsonValue = serde_json::from_str(&server.finish().unwrap().body).unwrap();
    assert_eq!(wire.get("max_num_results"), Some(&JsonValue::from(3_u8)));
}

#[tokio::test]
async fn malformed_registered_header_credential_is_sanitized() {
    let secret = "Bearer must-not-leak";
    let config = format!(
        "credential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values:\n      extra_headers: '{secret}'\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored"
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.to_string().contains("extra_headers"));
    assert!(!body.to_string().contains(secret));
}

#[tokio::test]
async fn unsupported_registered_credential_field_is_named_and_rejected() {
    let config = "credential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values: {ssl_protocol: TLSv1}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "unsupported vector store credential field: ssl_protocol"
        ))
    );
}

#[test]
fn registered_ssl_verify_overrides_the_global_setting() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "litellm_settings:\n  ssl_verify: true\ncredential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values: {ssl_verify: false}",
    )
    .unwrap();
    let stores = Stores::new(&state_for(&config), None).unwrap();
    let mut data = Object::from([(
        "litellm_credential_name".to_owned(),
        JsonValue::from("stored"),
    )]);
    stores.credentials.fill_missing(&mut data).unwrap();
    assert_eq!(data.get("ssl_verify"), Some(&JsonValue::from(false)));
}

#[tokio::test]
async fn credential_name_must_be_text() {
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        post(
            "/v1/vector_stores",
            r#"{"name":"notes","litellm_credential_name":3}"#,
        ),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "the litellm_credential_name value must be a string"
        ))
    );
}

#[tokio::test]
async fn configured_store_loads_its_named_credential() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/deployed\nlitellm_settings:\n  api_key: sk-global\n  api_base: http://{address}/global\ncredential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values: {{api_key: sk-named}}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      api_base: http://{address}/named\n      litellm_credential_name: stored",
        address = server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("hello")));
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/named/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-named")
    );
    assert!(!wire.head.contains("sk-global"));
}

#[tokio::test]
async fn deployment_credential_beats_the_global_key() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/deployed\n      litellm_credential_name: stored\nlitellm_settings:\n  api_key: sk-global\n  api_base: http://{address}/global\ncredential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values: {{api_key: sk-deploy}}",
        address = server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("hello")));
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
    assert!(!wire.head.contains("sk-global"));
}

#[tokio::test]
async fn model_alias_selects_its_deployment() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: deployed\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\nrouter_settings:\n  model_group_alias:\n    alias: deployed",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
}

#[tokio::test]
async fn model_group_selection_is_scoped_to_the_callers_team() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::new() }
        .load(&format!(
            "model_list:\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-a\n      api_key: sk-team-a\n    model_info: {{team_id: team-a, team_public_model_name: shared}}\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-b\n      api_key: sk-team-b\n    model_info: {{team_id: team-b, team_public_model_name: shared}}",
            address = server.address
        ))
        .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"shared"}"#);
    request.extensions_mut().insert(context(
        r#"{"team_id":"team-a","user_role":"internal_user"}"#,
    ));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/team-a/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-team-a")
    );
    assert!(!wire.head.contains("sk-team-b"));
}

#[tokio::test]
async fn full_model_name_selects_its_deployment() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(
            SEARCH,
            r#"{"query":"hello","model":"openai/text-embedding-3-small"}"#,
        ),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
}

#[tokio::test]
async fn deployment_id_selects_its_model() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\n    model_info: {{id: deployment-id}}",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"deployment-id"}"#),
        StatusCode::OK,
    )
    .await;
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores/vs_a/search")
    );
}

#[tokio::test]
async fn configured_deployment_mock_answers_search_without_provider_io() {
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1\n      mock_response: '{\"object\":\"vector_store.search_results.page\",\"search_query\":\"mocked\",\"data\":[]}'";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("mocked")));
}

#[tokio::test]
async fn declared_provider_beats_the_model_prefix() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: gemini/gemini-2.0-flash\n      custom_llm_provider: openai\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    let env = BTreeMap::from([(
        "GEMINI_API_BASE".to_owned(),
        format!("http://{}/studio", server.address),
    )]);
    send(
        &gateway(&config, env),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
}

#[tokio::test]
async fn search_keeps_a_recognized_prefix_that_provider_inference_reclassifies() {
    let app = gateway(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: azure/command-a-03-2025\n      api_base: http://127.0.0.1:1\n      api_key: sk-azure",
        BTreeMap::new(),
    );
    let response = app
        .oneshot(post(SEARCH, r#"{"query":"hello","model":"alias"}"#))
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert!(body.to_string().contains("azure"));
}

#[tokio::test]
async fn deployment_timeout_reaches_the_transport() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::from_secs(2),
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\n      timeout: 1",
        server.address
    );
    let response = gateway(&config, BTreeMap::new())
        .oneshot(post(SEARCH, r#"{"query":"hello","model":"alias"}"#))
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
}

#[tokio::test]
async fn modeled_create_uses_router_timeout_instead_of_passthrough_timeout() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], CREATE),
        Duration::from_secs(2),
    )
    .unwrap();
    let config = format!(
        "general_settings:\n  pass_through_request_timeout: 1\nmodel_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post("/v1/vector_stores", r#"{"name":"notes","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("vs_a")));
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores")
    );
}

#[tokio::test]
async fn request_timeout_overrides_the_deployment() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::from_secs(2),
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\n      timeout: 1",
        server.address
    );
    let response = gateway(&config, BTreeMap::new())
        .oneshot(post(
            SEARCH,
            r#"{"query":"hello","model":"alias","timeout":5}"#,
        ))
        .await
        .unwrap();
    assert!(response.status().is_success());
    server.finish().unwrap();
}

#[tokio::test]
async fn unknown_model_answers_the_router_400() {
    let (_, body) = send(
        &gateway("", BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"absent"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    assert!(
        body.to_string()
            .contains("There are no healthy deployments for this model")
    );
}

#[tokio::test]
async fn caller_metadata_cannot_spoof_key_fields() {
    let (app, server) = provider("200 OK", CREATE);
    let request = post(
        "/v1/vector_stores",
        r#"{"name":"notes","metadata":{"user_api_key_org_id":"spoof","team":"kept"}}"#,
    );
    send(&app, request, StatusCode::OK).await;
    let wire: JsonValue = serde_json::from_str(&server.finish().unwrap().body).unwrap();
    let metadata = wire.get("metadata").unwrap();
    assert_eq!(metadata.get("team"), Some(&JsonValue::from("kept")));
    assert_eq!(metadata.get("user_api_key_org_id"), None);
}
