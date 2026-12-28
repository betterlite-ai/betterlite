#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::header::ALLOW;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_route_support::runner::DATABASE_REQUIRED_MESSAGE;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{BatchCancelRouteState, cancel};
use crate::api::batch_create_route::tests::{
    answer_of, error_text, routed_state, seen_lines, upstream,
};
use crate::api::batch_read_routes::tests::{
    MASTER, config, database, deployment, header_text, openai_fallback, unified,
};
use crate::api::batch_read_routes::{PROVIDER_BATCHES_PATH, V1_BATCHES_PATH};
use crate::app::inference::router_calls::batch_cancel::batch_cancel;
use crate::auth::auth_identity::AuthContext;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CANCELLING: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","output_file_id":"file-out","completion_window":"24h","status":"cancelling","created_at":1700000000}"#;
const HIDDEN_ANSWER: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","completion_window":"24h","status":"cancelling","created_at":1700000000,"_hidden_params":{"model_id":"d","cache_key":"c","api_base":"https://mock.test/v1?secret=x"}}"#;
const SLOW: &str =
    r#"{"error":{"message":"slow","type":"rate_limit_error","param":null,"code":"429"}}"#;
const MODEL_BATCH: &str = "batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLGJhdGNoLW1vZGVs";
const PROVIDER_BATCH: &str = "litellm_proxy;model_id:deploy_a;llm_batch_id:batch_a";
const NO_MODEL_BATCH: &str = "litellm_proxy;llm_batch_id:batch_a";
const EXECUTED_BATCH: &str = "litellm_proxy;model_id:deploy_a;llm_batch_id:litellm_batch_missing";
const OTHER_KEY: &str = r#"{"api_key":"sk-other","models":["other"]}"#;
const UPSTREAM_CANCEL: &str = "POST /v1/batches/batch_a/cancel";

// the booted proxy with one deployment, deploy_a, whose router a unified id addresses
fn routed(api_base: &str) -> Arc<ServerState> {
    routed_state(&config(&deployment("batch-model", "deploy_a", api_base)))
}

// through the booted proxy, its auth stage and every batch child route included
async fn post_to(
    server: Arc<ServerState>,
    path: &str,
    bearer: Option<&str>,
    header: Option<(&str, &str)>,
) -> (StatusCode, HeaderMap, JsonValue) {
    let mut builder = Request::post(path);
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

// the cancel routes alone over a given route state, called as an already authenticated virtual key
async fn post_as(
    route: BatchCancelRouteState,
    caller: AuthContext,
    path: &str,
) -> (StatusCode, HeaderMap, JsonValue) {
    let mut request = Request::post(path)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(caller);
    let application = Router::new()
        .route(V1_BATCHES_PATH, post(cancel))
        .route(PROVIDER_BATCHES_PATH, post(cancel))
        .with_state(Arc::new(route));
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    let headers = response.headers().clone();
    let (status, body) = answer_of(response).await;
    (status, headers, body)
}

// recorders in place of the server's hooks service and request status writer, so a test reads which ran
fn recorded(server: &ServerState) -> (Arc<RecordingProxyHooks>, Arc<RecordingStatusWriter>) {
    let logging = &server.shared.proxy_logging;
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(logging, Arc::<RecordingProxyHooks>::clone(&hooks));
    let statuses = Arc::new(RecordingStatusWriter::default());
    install_request_status_writer(logging, Arc::<RecordingStatusWriter>::clone(&statuses));
    (hooks, statuses)
}

#[rstest]
#[case::batches("/batches/batch_a/cancel")]
#[case::v1_batches("/v1/batches/batch_a/cancel")]
#[case::provider_batches("/openai/v1/batches/batch_a/cancel")]
#[tokio::test]
async fn cancel_aliases_and_composition(#[case] path: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) = post_to(server, path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    assert_eq!(answer["object"].as_str(), Some("batch"));
    assert_eq!(answer["status"].as_str(), Some("cancelling"));
    assert!(!header_text(&headers, "x-litellm-call-id").is_empty());
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-env")]
    );
}

// cancel's POST and retrieve's GET share one catch-all, so a POST without the suffix is retrieve's 405
#[tokio::test]
async fn cancel_composes_with_retrieve() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) =
        post_to(server, "/v1/batches/batch_a", Some(MASTER), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{answer}");
    assert_eq!(header_text(&headers, ALLOW.as_str()), "GET");
    assert_eq!(answer["detail"].as_str(), Some("Method Not Allowed"));
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::missing(None, StatusCode::UNAUTHORIZED, "auth_error")]
#[case::invalid(Some("sk-invalid"), StatusCode::BAD_REQUEST, "no_db_connection")]
#[tokio::test]
async fn cancel_auth_answers_first(
    #[case] bearer: Option<&str>,
    #[case] expected: StatusCode,
    #[case] error_type: &str,
) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, _headers, answer) =
        post_to(server, "/v1/batches/batch_a/cancel", bearer, None).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), error_type);
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::path_beats_header_and_query("/openai/v1/batches/batch_a/cancel?custom_llm_provider=azure", Some(("custom-llm-provider", "azure")))]
#[case::provider_query_beats_header("/v1/batches/batch_a/cancel?provider=openai", Some(("custom-llm-provider", "azure")))]
#[case::header_beats_query("/v1/batches/batch_a/cancel?custom_llm_provider=azure", Some(("custom-llm-provider", "openai")))]
#[case::query_alone("/v1/batches/batch_a/cancel?custom_llm_provider=openai", None)]
#[case::empty_header_falls_through("/v1/batches/batch_a/cancel?custom_llm_provider=openai", Some(("custom-llm-provider", "")))]
#[tokio::test]
async fn cancellation_provider_precedence(
    #[case] path: &str,
    #[case] header: Option<(&str, &str)>,
) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) = post_to(server, path, Some(MASTER), header).await;
    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    // acancel_batch is no @client call, so no hidden param names a model, a key or a base
    assert!(header_text(&headers, "x-litellm-model-id").is_empty());
    assert!(header_text(&headers, "x-litellm-model-api-base").is_empty());
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-env")]
    );
}

#[tokio::test]
async fn cancellation_without_a_key_is_not_found() {
    let server = state_for(&config(""));
    let (status, _headers, answer) =
        post_to(server, "/v1/batches/batch_a/cancel", Some(MASTER), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(error_text(&answer, "type"), "invalid_request_error");
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    assert_eq!(error_text(&answer, "code"), "404");
    assert_eq!(
        error_text(&answer, "message"),
        "No batch found with id 'batch_a'."
    );
}

// a requested provider skips the unservable-fallback 404 and fails on its own missing key, before any request
#[tokio::test]
async fn cancellation_provider_precedence_explicit_provider_skips_the_404() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let keyless = format!("litellm_settings:\n  api_base: {api_base}\n");
    let server = state_for(&config(&keyless));
    let path = "/v1/batches/batch_a/cancel?custom_llm_provider=openai";
    let (status, _headers, answer) = post_to(server, path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    let message = error_text(&answer, "message");
    assert!(message.contains("OPENAI_API_KEY"), "{answer}");
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn encoded_cancel_credentials() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = routed(&api_base);
    let path = format!("/v1/batches/{MODEL_BATCH}/cancel");
    let (status, headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["id"].as_str(), Some(MODEL_BATCH));
    let input = answer["input_file_id"].as_str().unwrap_or_default();
    assert!(input.starts_with("file-") && input != "file-in", "{input}");
    assert!(header_text(&headers, "x-litellm-model-id").is_empty());
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-batch-read")]
    );
}

#[rstest]
#[case::model_encoded(MODEL_BATCH.to_owned())]
#[case::unified(unified(PROVIDER_BATCH))]
#[tokio::test]
async fn forbidden_grants_fail_before_http(#[case] batch_id: String) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = routed(&api_base);
    let path = format!("/v1/batches/{batch_id}/cancel");
    let (status, _headers, answer) = post_as(
        BatchCancelRouteState::new(&server),
        caller_through_key_stage(OTHER_KEY),
        &path,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::no_router(
    "",
    NO_MODEL_BATCH,
    StatusCode::INTERNAL_SERVER_ERROR,
    "{'error': 'LLM Router not initialized. Ensure models added to proxy.'}"
)]
#[case::no_model_id(
    "deployed",
    NO_MODEL_BATCH,
    StatusCode::BAD_REQUEST,
    "{'error': 'Invalid LiteLLM managed batch ID. Missing model_id.'}"
)]
#[tokio::test]
async fn unified_cancel_router_errors(
    #[case] models: &str,
    #[case] decoded: &str,
    #[case] expected: StatusCode,
    #[case] message: &str,
) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = if models.is_empty() {
        state_for(&config(""))
    } else {
        routed(&api_base)
    };
    let path = format!("/v1/batches/{}/cancel", unified(decoded));
    let (status, _headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert_eq!(error_text(&answer, "code"), expected.as_str());
    assert_eq!(error_text(&answer, "message"), message);
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn unified_cancel_calls_the_deployment() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = routed(&api_base);
    let path = format!("/v1/batches/{}/cancel", unified(PROVIDER_BATCH));
    let (status, headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["status"].as_str(), Some("cancelling"));
    assert_eq!(header_text(&headers, "x-litellm-model-id"), "deploy_a");
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-batch-read")]
    );
}

// without the ManagedBatchStore hook the runner never loads, so a seeded row is neither read nor written (docs/deviations/B086.yaml)
#[rstest]
#[case::connected(true)]
#[case::without_database(false)]
#[tokio::test]
async fn executed_cancel_without_hook(#[case] connected: bool) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let (_fixture, pool) = database::database().await;
    let batch_id = unified(EXECUTED_BATCH);
    database::seed_managed(&pool, &batch_id).await;
    let before = database::managed_rows(&pool).await;
    let server = if connected {
        let loaded = config(&deployment("batch-model", "deploy_a", &api_base));
        database::routed_server(&loaded, pool.clone())
    } else {
        routed(&api_base)
    };
    let path = format!("/v1/batches/{batch_id}/cancel");
    let (status, _headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "type"), "invalid_request_error");
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    assert_eq!(error_text(&answer, "code"), "400");
    assert_eq!(error_text(&answer, "message"), DATABASE_REQUIRED_MESSAGE);
    assert_eq!(database::managed_rows(&pool).await, before);
    assert!(seen_lines(&seen).is_empty());
}

// the router check comes before the runner's factory, so a proxy without a model list answers 500 first
#[tokio::test]
async fn executed_cancel_without_router() {
    let server = state_for(&config(""));
    let path = format!("/v1/batches/{}/cancel", unified(EXECUTED_BATCH));
    let (status, _headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert_eq!(
        error_text(&answer, "message"),
        "LLM Router not initialized. Ensure models added to proxy."
    );
}

#[rstest]
#[case::raw(String::from("batch_a"), StatusCode::BAD_REQUEST)]
#[case::unified(unified(PROVIDER_BATCH), StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn cancel_managed_requirement(#[case] batch_id: String, #[case] expected: StatusCode) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let models = format!(
        "{}litellm_settings:\n  require_managed_files: true\n",
        deployment("batch-model", "deploy_a", &api_base)
    );
    let server = routed_state(&config(&models));
    let path = format!("/v1/batches/{batch_id}/cancel");
    let (status, _headers, answer) = post_to(server, &path, Some(MASTER), None).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert_eq!(error_text(&answer, "code"), expected.as_str());
    if expected == StatusCode::INTERNAL_SERVER_ERROR {
        assert_eq!(
            error_text(&answer, "message"),
            "Managed resource ownership validation is unavailable."
        );
    }
    assert!(seen_lines(&seen).is_empty());
}

// a deployment call whose batch carries the hidden params a cached deployment would hang on it
struct HiddenAnswer;

#[async_trait]
impl GenericCallExecutor for HiddenAnswer {
    async fn call(&self, _request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let parsed: JsonValue = serde_json::from_str(HIDDEN_ANSWER).expect("the answer is JSON");
        // a value pass, since the decision Json reads numbers badly straight from text under arbitrary_precision
        let answer = serde_json::from_value(parsed).expect("the answer is a decision value");
        Ok(GenericOutcome::Json(answer))
    }
}

#[tokio::test]
async fn cancellation_effect_order_headers() {
    let server = routed("https://unused.test/v1");
    let mut route = BatchCancelRouteState::new(&server);
    route.router =
        Some(batch_cancel(&server, Arc::new(HiddenAnswer)).expect("the cancel router builds"));
    let path = format!("/v1/batches/{}/cancel", unified(PROVIDER_BATCH));
    let (status, headers, answer) = post_as(route, master_caller(), &path).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(header_text(&headers, "x-litellm-model-id"), "d");
    assert_eq!(header_text(&headers, "x-litellm-cache-key"), "c");
    assert_eq!(
        header_text(&headers, "x-litellm-model-api-base"),
        "https://mock.test/v1"
    );
    assert!(answer.get("_hidden_params").is_none(), "{answer}");
}

// the success hook's answer is the body even when it is null, and the success status follows it under the call id the headers carry
#[rstest]
#[case::replaced(JsonValue::String(String::from("hooked")))]
#[case::null(JsonValue::Null)]
#[tokio::test]
async fn cancellation_effect_order_hook_answer_is_the_body(#[case] hooked: JsonValue) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (hooks, statuses) = recorded(&server);
    hooks.set_success(Ok(hooked.clone()));
    let (status, headers, answer) =
        post_to(server, "/v1/batches/batch_a/cancel", Some(MASTER), None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, hooked);
    assert_eq!(hooks.calls().successes, 1);
    let call_id = header_text(&headers, "x-litellm-call-id").to_owned();
    assert!(!call_id.is_empty());
    assert_eq!(statuses.statuses(), vec![(call_id, RequestStatus::Success)]);
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-env")]
    );
}

// a failing success hook leaves the provider's cancel in effect: no success status, the failure hook, a 500 and no second call
#[tokio::test]
async fn cancellation_effect_order_hook_failure_after_the_cancel() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, CANCELLING).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (hooks, statuses) = recorded(&server);
    hooks.set_success(Err(ProxyHookError::Other(String::from("hook broke"))));
    let (status, _headers, answer) =
        post_to(server, "/v1/batches/batch_a/cancel", Some(MASTER), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert!(
        error_text(&answer, "message").contains("hook broke"),
        "{answer}"
    );
    let calls = hooks.calls();
    assert_eq!((calls.successes, calls.failures), (1, 1));
    assert!(statuses.statuses().is_empty());
    assert_eq!(
        seen_lines(&seen),
        vec![format!("{UPSTREAM_CANCEL} Bearer sk-env")]
    );
}

#[tokio::test]
async fn cancellation_error_envelope() {
    let (api_base, seen, _tasks) = upstream(StatusCode::TOO_MANY_REQUESTS, SLOW).await;
    let server = state_for(&config(&openai_fallback(&api_base)));
    let (status, headers, answer) =
        post_to(server, "/v1/batches/batch_a/cancel", Some(MASTER), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    assert_eq!(error_text(&answer, "code"), "429");
    assert!(error_text(&answer, "message").contains("slow"), "{answer}");
    assert!(!header_text(&headers, "x-litellm-call-id").is_empty());
    // the SDK client retries a 429 on its own, so the provider sees the cancel at least once
    assert!(!seen_lines(&seen).is_empty());
}
