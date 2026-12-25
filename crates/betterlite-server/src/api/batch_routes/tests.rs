#![cfg(test)]

mod database;
mod effects;
mod providers;

use super::branches::{Answer, stamp};
use super::reply::NoPoller;
use super::{Call, CancelState, VERSION, cancel};
use crate::api::batch_create_route::tests::{
    answer_of, error_text, routed_state, seen_lines, upstream,
};
use crate::api::batch_read_routes::V1_BATCHES_PATH;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::auth_context::testing::caller_through_key_stage;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::batch_managed_records::{BatchManagedRecordsResult, ScheduledJobs as _};
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;

const BATCH: &str = r#"{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","output_file_id":"file-out","error_file_id":"file-err","completion_window":"24h","status":"cancelling","created_at":1700000000}"#;
const MODEL: &str = "batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLG0";
const UNIFIED: &str = "litellm_proxy;model_id:d;llm_batch_id:batch_a";
const EXECUTED: &str = "litellm_proxy;model_id:d;llm_batch_id:litellm_batch_x";
const KEY: &str = r#"{"api_key":"sk-other","models":["other"]}"#;

fn config(extra: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: sk-test\n{extra}"
    ))
    .unwrap()
}

fn models(base: &str) -> Config {
    config(&format!(
        "model_list:\n  - model_name: m\n    litellm_params: {{model: openai/gpt-4o, api_base: '{base}', api_key: sk-model}}\n    model_info: {{id: d}}\nrouter_settings: {{num_retries: 0}}\n"
    ))
}

fn fallback_server(base: &str) -> Arc<ServerState> {
    state_for(&config(&format!(
        "litellm_settings: {{api_base: '{base}', api_key: sk-env}}\n"
    )))
}

async fn send(server: Arc<ServerState>, path: &str, body: &str, header: &str) -> Response {
    let request = Request::post(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("custom-llm-provider", header)
        .body(Body::from(body.to_owned()))
        .unwrap();
    routes::tests::router(server, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap()
}

async fn send_as(server: &Arc<ServerState>, id: &str, key: &str) -> Response {
    let request = Request::post(format!("/v1/batches/{id}/cancel"))
        .extension(caller_through_key_stage(key))
        .body(Body::empty())
        .unwrap();
    Router::new()
        .route(V1_BATCHES_PATH, post(cancel))
        .with_state(Arc::new(CancelState::new(server)))
        .oneshot(request)
        .await
        .unwrap()
}

async fn assert_error(response: Response, expected: StatusCode, kind: &str) -> String {
    let (status, answer) = answer_of(response).await;
    assert_eq!(status, expected, "{answer}");
    assert_eq!(error_text(&answer, "type"), kind);
    assert_eq!(error_text(&answer, "code"), expected.as_str());
    assert_eq!(answer["error"]["param"], JsonValue::Null);
    error_text(&answer, "message").to_owned()
}

#[rstest]
#[case::short("/batches/batch_a/cancel", "batch_a")]
#[case::versioned("/v1/batches/batch_a/cancel", "batch_a")]
#[case::provider("/openai/v1/batches/batch_a/cancel", "batch_a")]
#[case::slash("/batches/jobs/one/cancel", "jobs%2Fone")]
#[tokio::test]
async fn cancel_aliases_and_composition(#[case] path: &str, #[case] id: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let response = send(fallback_server(&base), path, "", "").await;
    assert!(response.headers().contains_key("x-litellm-call-id"));
    let (status, answer) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["object"], "batch");
    assert_eq!(answer["status"], "cancelling");
    assert_eq!(
        seen_lines(&seen),
        [format!("POST /v1/batches/{id}/cancel Bearer sk-env")]
    );
}

#[rstest]
#[case::path(
    "/openai/v1/batches/batch_a/cancel?custom_llm_provider=azure",
    "azure",
    "azure"
)]
#[case::body(
    "/v1/batches/batch_a/cancel?custom_llm_provider=azure",
    "openai",
    "azure"
)]
#[case::header("/v1/batches/batch_a/cancel?custom_llm_provider=azure", "", "openai")]
#[case::query("/v1/batches/batch_a/cancel?custom_llm_provider=openai", "", "")]
#[case::provider_param("/batches/batch_a/cancel?provider=openai", "azure", "azure")]
#[tokio::test]
async fn cancellation_provider_precedence(
    #[case] path: &str,
    #[case] provider: &str,
    #[case] header: &str,
) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let (azure, other, _azure_tasks) = upstream(StatusCode::BAD_REQUEST, "{}").await;
    let lookup = BTreeMap::from([
        (String::from("AZURE_API_BASE"), azure),
        (String::from("AZURE_API_KEY"), String::from("sk-other")),
    ]);
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nlitellm_settings: {{api_base: '{base}', api_key: sk-env}}"
    );
    let loaded = ConfigLoader { lookup }.load(&source).unwrap();
    let body = format!(r#"{{"custom_llm_provider":"{provider}","batch_id":"wrong"}}"#);
    let response = send(state_for(&loaded), path, &body, header).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_lines(&seen),
        ["POST /v1/batches/batch_a/cancel Bearer sk-env"]
    );
    assert!(seen_lines(&other).is_empty());
}

#[tokio::test]
async fn unservable_fallback() {
    let server = state_for(&config(""));
    let path = "/batches/batch_a/cancel";
    let response = send(Arc::clone(&server), path, "", "").await;
    let message = assert_error(response, StatusCode::NOT_FOUND, "invalid_request_error").await;
    assert_eq!(message, "No batch found with id 'batch_a'.");
    let explicit = send(server, path, "", "unsupported").await;
    assert_error(explicit, StatusCode::BAD_REQUEST, "internal_server_error").await;
}

#[tokio::test]
async fn encoded_cancel_credentials() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&models(&base));
    let denied = send_as(&server, MODEL, KEY).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(seen_lines(&seen).is_empty());
    let path = format!("/batches/{MODEL}/cancel");
    let response = send(server, &path, "", "azure").await;
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], MODEL);
    let encoded = |id: &str| {
        format!(
            "file-{}",
            URL_SAFE_NO_PAD.encode(format!("litellm:{id};model,m"))
        )
    };
    assert_eq!(body["input_file_id"], encoded("file-in"));
    assert_eq!(body["output_file_id"], encoded("file-out"));
    assert_eq!(body["error_file_id"], encoded("file-err"));
    assert_eq!(
        seen_lines(&seen),
        ["POST /v1/batches/batch_a/cancel Bearer sk-model"]
    );
}

#[rstest]
#[case::missing_router(
    UNIFIED,
    false,
    500,
    "{'error': 'LLM Router not initialized. Ensure models added to proxy.'}"
)]
#[case::missing_model(
    "litellm_proxy;llm_batch_id:batch_a",
    true,
    400,
    "{'error': 'Invalid LiteLLM managed batch ID. Missing model_id.'}"
)]
#[case::missing_batch(
    "litellm_proxy;model_id:d",
    true,
    500,
    "the unified batch id carries neither an llm_batch_id: nor a generic_response_id: field"
)]
#[case::no_runner(
    EXECUTED,
    false,
    500,
    "LLM Router not initialized. Ensure models added to proxy."
)]
#[tokio::test]
async fn unified_cancel_router_errors(
    #[case] raw: &str,
    #[case] routed: bool,
    #[case] code: u16,
    #[case] message: &str,
) {
    let server = if routed {
        routed_state(&models("http://127.0.0.1:1/v1"))
    } else {
        state_for(&config(""))
    };
    let path = format!("/batches/{}/cancel", URL_SAFE_NO_PAD.encode(raw));
    let response = send(server, &path, "", "").await;
    let text = assert_error(
        response,
        StatusCode::from_u16(code).unwrap(),
        "internal_server_error",
    )
    .await;
    assert_eq!(text, message);
}

#[tokio::test]
async fn unified_router_dispatch() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&models(&base));
    let id = URL_SAFE_NO_PAD.encode("litellm_proxy;model_id:m;llm_batch_id:batch_a");
    let denied = send_as(&server, &id, KEY).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let allowed = send_as(&server, &id, r#"{"api_key":"sk-m","models":["m"]}"#).await;
    let headers = allowed.headers().clone();
    let (status, answer) = answer_of(allowed).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "d");
    assert_eq!(
        seen_lines(&seen),
        ["POST /v1/batches/batch_a/cancel Bearer sk-model"]
    );
}

#[tokio::test]
async fn executed_cancel_without_hook() {
    let server = routed_state(&models("http://127.0.0.1:1/v1"));
    let id = URL_SAFE_NO_PAD.encode(EXECUTED);
    assert_eq!(
        send_as(&server, &id, KEY).await.status(),
        StatusCode::FORBIDDEN
    );
    let allowed = send_as(&server, &id, r#"{"api_key":"sk-m","models":["m"]}"#).await;
    assert_eq!(allowed.status(), StatusCode::BAD_REQUEST);
    let path = format!("/v1/batches/{id}/cancel");
    let response = send(server, &path, "", "").await;
    let message = assert_error(response, StatusCode::BAD_REQUEST, "invalid_request_error").await;
    assert_eq!(
        message,
        "LiteLLM-executed batches need a database: set DATABASE_URL so LiteLLM can keep the batch and its files"
    );
}

#[rstest]
#[case::raw(
    String::from("batch_a"),
    400,
    "Raw provider batch ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed batch id returned when the batch was created."
)]
#[case::unified(URL_SAFE_NO_PAD.encode(UNIFIED),500,"Managed resource ownership validation is unavailable.")]
#[tokio::test]
async fn cancel_managed_requirement(#[case] id: String, #[case] code: u16, #[case] message: &str) {
    let server = state_for(&config("litellm_settings: {require_managed_files: true}"));
    let response = send_as(&server, &id, KEY).await;
    assert!(!response.headers().contains_key("x-litellm-call-id"));
    assert_eq!(
        assert_error(
            response,
            StatusCode::from_u16(code).unwrap(),
            "internal_server_error"
        )
        .await,
        message
    );
}

#[tokio::test]
async fn cancellation_error_envelope() {
    let (base, seen, _tasks) = upstream(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"message":"slow"}}"#,
    )
    .await;
    let response = send(fallback_server(&base), "/batches/batch_a/cancel", "", "").await;
    assert!(response.headers().contains_key("x-litellm-call-id"));
    let message = assert_error(
        response,
        StatusCode::TOO_MANY_REQUESTS,
        "internal_server_error",
    )
    .await;
    assert!(message.contains("slow"), "{message}");
    assert!(!seen_lines(&seen).is_empty());
}

#[test]
fn routed_hidden_ids() {
    let mut hidden = JsonMap::new();
    stamp(&mut hidden, UNIFIED, "");
    assert!(!hidden.contains_key("model_id"));
    assert_eq!(hidden.get("unified_batch_id").unwrap(), UNIFIED);
    stamp(&mut hidden, UNIFIED, "d");
    assert_eq!(hidden.get("model_id").unwrap(), "d");
    stamp(&mut hidden, "updated", "other");
    assert_eq!(hidden.get("unified_batch_id").unwrap(), "updated");
    assert_eq!(hidden.get("model_id").unwrap(), "d");
    hidden.insert(String::from("model_id"), JsonValue::String(String::new()));
    stamp(&mut hidden, UNIFIED, "d");
    assert_eq!(hidden.get("model_id").unwrap(), "d");
}

#[tokio::test]
async fn reply_headers_and_exception() {
    let context = caller_through_key_stage(r#"{"api_key":"sk-m","allowed_model_region":"eu"}"#);
    let route = CancelState::new(&state_for(&config("")));
    let principal = &context.principal;
    let key = principal.source_key.0.as_ref().unwrap();
    let (parts, _) = Request::post("/batches/batch_a/cancel")
        .body(())
        .unwrap()
        .into_parts();
    let call = Call {
        route: &route,
        principal,
        key,
        parts: &parts,
        batch_id: "batch_a",
        provider: None,
    };
    let mut data = serde_json::from_str(r#"{"litellm_call_id":"request-id"}"#).unwrap();
    let hidden = serde_json::from_str(
        r#"{"model_id":"d","cache_key":"c","api_base":"https://mock.test/v1?secret=x"}"#,
    )
    .unwrap();
    let answer = Answer {
        batch: serde_json::from_str(BATCH).unwrap(),
        hidden,
    };
    managed_update(&call, &answer).await;
    let Ok(response) = call
        .success(&BatchReadIds::default(), &mut data, answer)
        .await
    else {
        panic!("expected success")
    };
    check_headers(&response);
    check_proxy_exception(&call, data).await;
}

fn check_headers(response: &Response) {
    let headers = response.headers();
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "d");
    assert_eq!(headers.get("x-litellm-cache-key").unwrap(), "c");
    assert_eq!(
        headers.get("x-litellm-model-api-base").unwrap(),
        "https://mock.test/v1"
    );
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "request-id");
    assert_eq!(headers.get("x-litellm-model-region").unwrap(), "eu");
    assert_eq!(headers.get("x-litellm-version").unwrap(), VERSION);
}

async fn check_proxy_exception(call: &Call<'_>, data: JsonMap) {
    let mut exception = batch_error(409, "locked");
    exception.param = Some(String::from("batch_id"));
    exception
        .headers
        .insert(String::from("x-litellm-call-id"), String::from("existing"));
    exception
        .headers
        .insert(String::from("retry-after"), String::from("10"));
    let failure = call
        .failure(TuningError::Proxy(Box::new(exception)), data)
        .await;
    assert_eq!(
        failure.headers().get("x-litellm-call-id").unwrap(),
        "existing"
    );
    assert_eq!(failure.headers().get("retry-after").unwrap(), "10");
    let (status, body) = answer_of(failure).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_text(&body, "code"), "409");
    assert_eq!(error_text(&body, "type"), "invalid_request_error");
    assert_eq!(error_text(&body, "param"), "batch_id");
    assert_eq!(error_text(&body, "message"), "locked");
}

#[tokio::test]
async fn team_credentials_before_check() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let settings = config(&format!(
        "model_list:\n  - model_name: team-model\n    litellm_params: {{model: openai/gpt-4o, api_base: '{base}', api_key: sk-team-deploy}}\n    model_info: {{id: team-deploy, team_id: team-1}}\n"
    ));
    let server = routed_state(&settings);
    let key = r#"{"api_key":"sk-team","team_id":"team-1","models":["team-model"]}"#;
    let response = send_as(&server, "batch_a", key).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_lines(&seen),
        ["POST /v1/batches/batch_a/cancel Bearer sk-team-deploy"]
    );
}

#[tokio::test]
async fn composed_batch_methods() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = fallback_server(&base);
    let router = routes::tests::router(Arc::clone(&server), Router::new(), Router::new());
    let create = r#"{"input_file_id":"file-in","endpoint":"/v1/chat/completions","completion_window":"24h"}"#;
    assert_eq!(
        send(Arc::clone(&server), "/batches", create, "openai")
            .await
            .status(),
        StatusCode::OK
    );
    let get = Request::get("/batches/batch_a")
        .header("authorization", "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(router.oneshot(get).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        send(server, "/batches/batch_a/cancel", "", "")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        seen_lines(&seen),
        [
            "POST /v1/batches Bearer sk-env",
            "GET /v1/batches/batch_a Bearer sk-env",
            "POST /v1/batches/batch_a/cancel Bearer sk-env"
        ]
    );
}

#[rstest]
#[case::absent(None, "Authentication Error, No api key passed in.")]
#[case::malformed(
    Some("invalid"),
    "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
)]
#[tokio::test]
async fn auth_before_cancel(#[case] authorization: Option<&str>, #[case] message: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let router = routes::tests::router(fallback_server(&base), Router::new(), Router::new());
    let mut request = Request::post("/v1/batches/batch_a/cancel");
    if let Some(value) = authorization {
        request = request.header("authorization", value);
    }
    let unauth = request.body(Body::empty()).unwrap();
    let (status, answer) = answer_of(router.oneshot(unauth).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_text(&answer, "type"), "auth_error");
    assert_eq!(error_text(&answer, "code"), "401");
    assert_eq!(error_text(&answer, "param"), "None");
    assert!(seen_lines(&seen).is_empty());
    assert_eq!(error_text(&answer, "message"), message);
}

#[tokio::test]
async fn composed_list_route() {
    let (base, seen, _tasks) = upstream(
        StatusCode::OK,
        r#"{"data":[],"object":"list","has_more":false}"#,
    )
    .await;
    let router = routes::tests::router(fallback_server(&base), Router::new(), Router::new());
    let get = Request::get("/v1/batches?custom_llm_provider=openai")
        .header("authorization", "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    let (status, body) = answer_of(router.oneshot(get).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"].as_array().unwrap().is_empty());
    assert_eq!(seen_lines(&seen), ["GET /v1/batches Bearer sk-env"]);
}

struct DenyPreCall;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for DenyPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::CancelBatch);
        assert_eq!(input.data.get("batch_id").unwrap(), "batch_a");
        assert!(!input.data.contains_key("api_key"));
        assert!(!input.data.contains_key("api_base"));
        assert!(!input.skip_guardrails);
        Err(PreCallError {
            failure: PreCallFailure::Proxy(Box::new(batch_error(403, "cancel denied"))),
            data: input.data,
        })
    }
}

#[rstest]
#[case::managed(true, StatusCode::BAD_REQUEST)]
#[case::denied(false, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn pre_call_boundary(#[case] managed: bool, #[case] expected: StatusCode) {
    let settings = config(&format!(
        "litellm_settings: {{require_managed_files: {managed}}}"
    ));
    let mut route = CancelState::new(&state_for(&settings));
    route.pre_call = Arc::new(DenyPreCall);
    let request = Request::post("/v1/batches/batch_a/cancel")
        .extension(caller_through_key_stage(KEY))
        .body(Body::from(
            r#"{"api_base":"https://untrusted.invalid","api_key":"secret","batch_id":"other"}"#,
        ))
        .unwrap();
    let response = Router::new()
        .route(V1_BATCHES_PATH, post(cancel))
        .with_state(Arc::new(route))
        .oneshot(request)
        .await
        .unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, expected, "{body}");
    if !managed {
        assert_eq!(error_text(&body, "message"), "cancel denied");
    }
}

#[tokio::test]
async fn unresolved_grant() {
    let server = routed_state(&models("http://127.0.0.1:1/v1"));
    let id = URL_SAFE_NO_PAD.encode("litellm_proxy;model_id:unknown;llm_batch_id:litellm_batch_x");
    assert_eq!(
        send_as(&server, &id, KEY).await.status(),
        StatusCode::FORBIDDEN
    );
    let key = r#"{"api_key":"sk-granted","models":["unknown"]}"#;
    let granted = send_as(&server, &id, key).await;
    let message = assert_error(granted, StatusCode::BAD_REQUEST, "invalid_request_error").await;
    assert!(message.contains("DATABASE_URL"));
}

async fn managed_update(call: &Call<'_>, answer: &Answer) {
    assert!(NoPoller.scheduled_job("batch_cost_poller").is_none());
    let update = call.update_cancel(&BatchReadIds::default(), answer).await;
    let BatchManagedRecordsResult::DatabaseUpdate(result) = update else {
        panic!("expected a database update")
    };
    assert!(!result.written);
    assert_eq!(result.files.input_file_id.as_deref(), Some("file-in"));
    assert_eq!(result.files.output_file_id.as_deref(), Some("file-out"));
    assert_eq!(result.files.error_file_id.as_deref(), Some("file-err"));
}
