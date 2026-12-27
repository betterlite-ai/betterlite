#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{BatchReadRouteState, PROVIDER_BATCHES_PATH, V1_BATCHES_PATH, retrieve};
use crate::api::batch_create_route::tests::{
    answer_of, error_text, routed_state, seen_lines, upstream,
};
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

pub(in crate::api) mod database;

pub(in crate::api) const MASTER: &str = "batch-read-test-key";
const IN_PROGRESS: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","completion_window":"24h","status":"in_progress","created_at":1700000000}"#;
const WITH_FILES: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","output_file_id":"file-out","error_file_id":"file-err","completion_window":"24h","status":"completed","created_at":1700000000}"#;
// an in-progress batch whose input id has a managed mapping in the database tests and whose output id has none
const MAPPED_FILES: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","output_file_id":"file-out","completion_window":"24h","status":"in_progress","created_at":1700000000}"#;
const EMPTY_FILES: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","output_file_id":null,"error_file_id":"","completion_window":"24h","status":"completed","created_at":1700000000}"#;
const MODEL_BATCH: &str = "batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLGJhdGNoLW1vZGVs";
const PROVIDER_BATCH: &str = "litellm_proxy;model_id:deploy_a;llm_batch_id:batch_a";
const EXECUTED_BATCH: &str = "litellm_proxy;model_id:deploy_a;llm_batch_id:litellm_batch_missing";
const OTHER_KEY: &str = r#"{"api_key":"sk-other","models":["other"]}"#;
const TEAM_KEY: &str = r#"{"api_key":"sk-team","team_id":"team-1","models":["team-model"]}"#;

pub(in crate::api) fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::default(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER}\n{source}"
    ))
    .expect("the batch-read config loads")
}

// one deployment with its own id, so a unified batch id can address it
pub(in crate::api) fn deployment(name: &str, id: &str, api_base: &str) -> String {
    format!(
        "model_list:\n  - model_name: {name}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {api_base}\n      api_key: sk-batch-read\n    model_info:\n      id: {id}\n"
    )
}

// the provider fallback's OpenAI base and key, from litellm_settings
pub(in crate::api) fn openai_fallback(api_base: &str) -> String {
    format!("litellm_settings:\n  api_base: {api_base}\n  api_key: sk-env\n")
}

pub(in crate::api) fn unified(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

fn file_id(raw: &str) -> String {
    let encoded = URL_SAFE_NO_PAD.encode(format!("litellm:{raw};model,batch-model"));
    format!("file-{encoded}")
}

// through the booted proxy, its auth stage included, as the master key unless the caller names a bearer
async fn fetch(
    server: Arc<ServerState>,
    path: &str,
    bearer: Option<&str>,
    header: Option<(&str, &str)>,
) -> (StatusCode, HeaderMap, JsonValue) {
    let mut builder = Request::get(path);
    if let Some(key) = bearer {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    if let Some((name, value)) = header {
        builder = builder.header(name, value);
    }
    let request = builder.body(Body::empty()).expect("the request builds");
    let response = routes::tests::router(server, Router::new(), Router::new())
        .oneshot(request)
        .await
        .expect("the route answers");
    let headers = response.headers().clone();
    let (status, body) = answer_of(response).await;
    (status, headers, body)
}

// the read routes alone, called as an already authenticated virtual key
async fn fetch_as(server: &Arc<ServerState>, key: &str, path: &str) -> (StatusCode, JsonValue) {
    let mut request = Request::get(path)
        .body(Body::empty())
        .expect("the request builds");
    request
        .extensions_mut()
        .insert(caller_through_key_stage(key));
    let state = Arc::new(BatchReadRouteState::new(server));
    let application = Router::new()
        .route(V1_BATCHES_PATH, get(retrieve))
        .route(PROVIDER_BATCHES_PATH, get(retrieve))
        .with_state(state);
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    answer_of(response).await
}

pub(in crate::api) fn header_text<'map>(headers: &'map HeaderMap, name: &str) -> &'map str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn executed_batch_unavailable() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let (_fixture, pool) = database::database().await;
    let batch_id = unified(EXECUTED_BATCH);
    database::seed_managed(&pool, &batch_id).await;
    let before = database::managed_rows(&pool).await;
    let loaded = config(&deployment("batch-model", "deploy_a", &api_base));
    let server = database::routed_server(&loaded, pool.clone());
    let path = format!("/v1/batches/{batch_id}");
    let (status, _headers, answer) = fetch(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(error_text(&answer, "type"), "invalid_request_error");
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    assert_eq!(error_text(&answer, "code"), "404");
    assert!(seen_lines(&seen).is_empty());
    // the seeded completed row is never read without the managed_files hook, and nothing is written
    assert_eq!(before.len(), 2);
    assert_eq!(database::managed_rows(&pool).await, before);
}

#[rstest]
#[case::path_beats_header_and_query(
    "/openai/v1/batches/batch_a?custom_llm_provider=bedrock",
    Some(("custom-llm-provider", "azure"))
)]
#[case::header_beats_query(
    "/v1/batches/batch_a?custom_llm_provider=azure",
    Some(("custom-llm-provider", "openai"))
)]
#[case::provider_query_beats_header(
    "/v1/batches/batch_a?provider=openai",
    Some(("custom-llm-provider", "azure"))
)]
#[case::query_alone("/v1/batches/batch_a?custom_llm_provider=openai", None)]
#[case::nothing_requested("/v1/batches/batch_a", None)]
#[tokio::test]
async fn batch_provider_fallback(#[case] path: &str, #[case] header: Option<(&str, &str)>) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) = fetch(server, path, Some(MASTER), header).await;
    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    assert_eq!(answer["status"].as_str(), Some("in_progress"));
    // the fallback call names no model and no api_base, so get_api_base finds none and no model id is set
    assert!(headers.get("x-litellm-model-id").is_none());
    assert!(headers.get("x-litellm-model-api-base").is_none());
    assert!(headers.get("x-litellm-cache-key").is_none());
    assert_eq!(
        seen_lines(&seen),
        vec![String::from("GET /v1/batches/batch_a Bearer sk-env")]
    );
}

#[tokio::test]
async fn batch_provider_fallback_ignores_the_body() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let request = Request::get("/v1/batches/batch_a?custom_llm_provider=openai")
        .header("authorization", format!("Bearer {MASTER}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"custom_llm_provider":"azure"}"#))
        .expect("the request builds");
    let response = routes::tests::router(server, Router::new(), Router::new())
        .oneshot(request)
        .await
        .expect("the route answers");
    let (status, answer) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        seen_lines(&seen),
        vec![String::from("GET /v1/batches/batch_a Bearer sk-env")]
    );
}

#[rstest]
#[case::explicit("/openai/v1/batches/batch_a")]
#[case::implicit("/v1/batches/batch_a")]
#[tokio::test]
async fn batch_provider_fallback_uses_team_credentials(#[case] path: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let team = format!(
        "model_list:\n  - model_name: team-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {api_base}\n      api_key: sk-team-deploy\n    model_info:\n      id: team-deploy\n      team_id: team-1\n"
    );
    let server = routed_state(&config(&team));
    let (status, answer) = fetch_as(&server, TEAM_KEY, path).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        seen_lines(&seen),
        vec![String::from(
            "GET /v1/batches/batch_a Bearer sk-team-deploy"
        )]
    );
}

#[rstest]
#[case::named_files(WITH_FILES, Some(file_id("file-out")), Some(file_id("file-err")))]
#[case::empty_files(EMPTY_FILES, None, Some(String::new()))]
#[tokio::test]
async fn batch_output_file_rewrite(
    #[case] reply: &'static str,
    #[case] output: Option<String>,
    #[case] error: Option<String>,
) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, reply).await;
    let server = routed_state(&config(&deployment("batch-model", "deploy_b", &api_base)));
    let path = format!("/v1/batches/{MODEL_BATCH}");
    let (status, headers, answer) = fetch(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["id"].as_str(), Some(MODEL_BATCH));
    assert_eq!(
        answer["input_file_id"].as_str(),
        Some(file_id("file-in").as_str())
    );
    assert_eq!(answer["output_file_id"].as_str().map(str::to_owned), output);
    assert_eq!(answer["error_file_id"].as_str().map(str::to_owned), error);
    // A direct read puts model_info under litellm_metadata, outside the top-level kwargs used for headers.
    assert!(!headers.contains_key("x-litellm-model-id"));
    assert_eq!(header_text(&headers, "x-litellm-model-api-base"), api_base);
    assert_eq!(
        seen_lines(&seen),
        vec![String::from("GET /v1/batches/batch_a Bearer sk-batch-read")]
    );
}

#[tokio::test]
async fn managed_rows_do_not_shortcut_provider() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, MAPPED_FILES).await;
    let (_fixture, pool) = database::database().await;
    let batch_id = unified(PROVIDER_BATCH);
    database::seed_managed(&pool, &batch_id).await;
    let before = database::managed_rows(&pool).await;
    let loaded = config(&deployment("batch-model", "deploy_a", &api_base));
    let server = database::routed_server(&loaded, pool.clone());
    let path = format!("/v1/batches/{batch_id}");
    let (status, headers, answer) = fetch(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["status"].as_str(), Some("in_progress"));
    // the existing mapping replaces the raw input id, and the output id without one stays raw
    assert_eq!(
        answer["input_file_id"].as_str(),
        Some(database::MANAGED_INPUT)
    );
    assert_eq!(answer["output_file_id"].as_str(), Some("file-out"));
    assert_eq!(header_text(&headers, "x-litellm-model-id"), "deploy_a");
    assert_eq!(header_text(&headers, "x-litellm-model-api-base"), api_base);
    assert!(!header_text(&headers, "x-litellm-call-id").is_empty());
    // the completed row stays as seeded and no managed file row is added
    assert_eq!(before.len(), 2);
    assert_eq!(database::managed_rows(&pool).await, before);
    let expected = format!("GET /v1/batches/{batch_id} Bearer sk-batch-read");
    assert_eq!(seen_lines(&seen), vec![expected]);
}

#[rstest]
#[case::no_router(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: true\n",
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[case::unservable_fallback("", StatusCode::NOT_FOUND, "invalid_request_error")]
#[tokio::test]
async fn routing_failures(
    #[case] settings: &str,
    #[case] expected: StatusCode,
    #[case] error_type: &str,
) {
    let server = state_for(&config(settings));
    let (status, headers, answer) = fetch(server, "/v1/batches/batch_a", Some(MASTER), None).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), error_type);
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    assert_eq!(error_text(&answer, "code"), expected.as_str());
    assert!(!header_text(&headers, "x-litellm-call-id").is_empty());
}

// the shared read transport wires no Azure, Vertex or Anthropic executor, so the provider alias answers 400 before any upstream call (docs/deviations/B1051.yaml)
#[rstest]
#[case::azure("azure")]
#[case::vertex_ai("vertex_ai")]
#[case::anthropic("anthropic")]
#[tokio::test]
async fn unwired_provider_answers_400(#[case] provider: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let path = format!("/{provider}/v1/batches/batch_a");
    let (status, _headers, answer) = fetch(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "code"), "400");
    assert_eq!(
        error_text(&answer, "message"),
        format!("retrieving a batch from provider `{provider}` is not available in this build")
    );
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn routing_failures_name_the_missing_batch() {
    let server = state_for(&config(""));
    let (_status, _headers, answer) =
        fetch(server, "/v1/batches/batch_a", Some(MASTER), None).await;
    assert_eq!(
        error_text(&answer, "message"),
        "No batch found with id 'batch_a'."
    );
}

#[rstest]
#[case::unified_required(
    true,
    unified(PROVIDER_BATCH),
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error",
    None
)]
#[case::raw_required(
    true,
    String::from("batch_a"),
    StatusCode::BAD_REQUEST,
    "internal_server_error",
    None
)]
#[case::unified_model_denied(
    false,
    unified(PROVIDER_BATCH),
    StatusCode::FORBIDDEN,
    "key_model_access_denied",
    Some("model")
)]
#[tokio::test]
async fn managed_requirement_precedes_model(
    #[case] required: bool,
    #[case] batch_id: String,
    #[case] expected: StatusCode,
    #[case] error_type: &str,
    #[case] param: Option<&str>,
) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let models = format!(
        "{}litellm_settings:\n  require_managed_files: {required}\n",
        deployment("batch-model", "deploy_a", &api_base)
    );
    let server = routed_state(&config(&models));
    let (status, answer) = fetch_as(&server, OTHER_KEY, &format!("/v1/batches/{batch_id}")).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), error_type);
    assert_eq!(answer["error"]["param"].as_str(), param);
    assert_eq!(error_text(&answer, "code"), expected.as_str());
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::batches("/batches/batch_a")]
#[case::v1_batches("/v1/batches/batch_a")]
#[case::provider_batches("/openai/v1/batches/batch_a")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, IN_PROGRESS).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) = fetch(server, path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    assert_eq!(answer["object"].as_str(), Some("batch"));
    assert!(!header_text(&headers, "x-litellm-call-id").is_empty());
    assert_eq!(seen_lines(&seen).len(), 1, "{path}");
}

#[tokio::test]
async fn auth_missing() {
    let server = state_for(&config(""));
    let (status, _headers, answer) = fetch(server, "/v1/batches/batch_a", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(error_text(&answer, "type"), "auth_error");
    assert_eq!(error_text(&answer, "param"), "None");
    assert_eq!(error_text(&answer, "code"), "401");
}

// with no database the auth stage cannot look the key up, so it answers before any provider is chosen
#[tokio::test]
async fn auth_invalid() {
    let server = state_for(&config(""));
    let path = "/v1/batches/batch_a";
    let (status, _headers, answer) = fetch(server, path, Some("sk-invalid"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "type"), "no_db_connection");
    assert_eq!(error_text(&answer, "code"), "400");
}
