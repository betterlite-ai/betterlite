#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::io_token_reservations::error::{IoChannel, IoPreCallError};
use betterlite_router::model_rate_limits::error::{ModelRateLimitError, RateLimitChannel};
use betterlite_router::model_rate_limits::service::ModelRateLimits;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::static_eligibility::optional::OptionalPreCallCheck;
use betterlite_tokenizer::reservation::RequestBody;
use serde_json::Number;

use super::ModelRateLimitLogger;
use crate::routes::tests::state_for;
use crate::routing::router_core::RouterServices;
use crate::routing::router_core::optional_checks::tests::reconciled;
use crate::routing::router_core::startup::startup_services;

const SOURCE: &str =
    "model_list: []\nrouter_settings:\n  optional_pre_call_checks: [enforce_model_rate_limits]\n";
const SERVED_MODEL: &str = "openai/gpt-4o";
// the group name is the payload's model and the hidden model_id is not the deployment's, so only model_id and litellm_model_name reach its counter
const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "acompletion",
    "response_cost": 0.5,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 60,
    "prompt_tokens": 20,
    "completion_tokens": 40,
    "startTime": 1704067200.0,
    "endTime": 1704067201.0,
    "completionStartTime": 1704067201.0,
    "response_time": 1.0,
    "model_map_information": {},
    "model": "g",
    "model_id": "dep-a",
    "api_base": "https://api.openai.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {"model_id": "dep-other", "litellm_model_name": "openai/gpt-4o"}
}"#;

fn started() -> Arc<RouterServices> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(SOURCE).unwrap();
    let state = state_for(&config);
    Arc::new(
        startup_services(
            &state,
            &state.config,
            state.token_limits.as_ref(),
            &state.shared.cache,
        )
        .unwrap(),
    )
}

fn logger(services: &Arc<RouterServices>) -> ModelRateLimitLogger {
    ModelRateLimitLogger {
        services: Arc::clone(services),
    }
}

fn check(services: &RouterServices) -> &ModelRateLimits {
    services.optional.model_rate_limit_check().unwrap()
}

fn limited(field: &str, limit: i64) -> DeploymentSpec {
    DeploymentSpec {
        model_name: String::from("g"),
        litellm_params: JsonObject::from([
            (
                String::from("model"),
                Json::Text(String::from(SERVED_MODEL)),
            ),
            (field.to_owned(), Json::Number(Number::from(limit))),
        ]),
        model_info: JsonObject::from([(String::from("id"), Json::Text(String::from("dep-a")))]),
        extra: JsonObject::new(),
    }
}

fn payload(total_tokens: i64) -> StandardLoggingPayload {
    let mut parsed: StandardLoggingPayload = serde_json::from_str(PAYLOAD).unwrap();
    parsed.total_tokens = total_tokens;
    parsed
}

fn event(payload: StandardLoggingPayload, metadata: JsonObject) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

// a success or failure event carries the request's metadata as litellm_params.metadata
fn stashed(request: &RequestBody, logged: StandardLoggingPayload) -> Arc<LoggerEvent> {
    let Some(Json::Object(metadata)) = request.get("metadata") else {
        panic!("the pre-call stashes its reservation in the request metadata");
    };
    event(logged, metadata.clone())
}

// LiteLLM reads the response's own usage before the payload's 20 prompt tokens
fn answered(prompt_tokens: i64) -> StandardLoggingPayload {
    let usage = JsonObject::from([
        (
            String::from("prompt_tokens"),
            Json::Number(Number::from(prompt_tokens)),
        ),
        (
            String::from("completion_tokens"),
            Json::Number(Number::from(1_i64)),
        ),
    ]);
    let mut logged = payload(60);
    logged.response = Some(Json::Object(JsonObject::from([(
        String::from("usage"),
        Json::Object(usage),
    )])));
    logged
}

fn prompt() -> RequestBody {
    RequestBody::from([(
        String::from("prompt"),
        Json::Text(String::from("hello world")),
    )])
}

fn tpm_refusal(error: ModelRateLimitError) -> i64 {
    let ModelRateLimitError::Exceeded(exceeded) = error else {
        panic!("expected a tpm rate limit, got {error:?}");
    };
    assert_eq!(exceeded.channel, RateLimitChannel::Tpm);
    exceeded.current
}

fn itpm_refusal(error: &ModelRateLimitError) {
    let ModelRateLimitError::IoToken(IoPreCallError::RateLimit(exceeded)) = error else {
        panic!("expected an itpm rate limit, got {error:?}");
    };
    assert_eq!(exceeded.channel, IoChannel::Itpm);
}

#[tokio::test]
async fn the_logger_is_named_after_the_litellm_class() {
    let services = started();
    assert_eq!(logger(&services).callback_name(), "ModelRateLimitingCheck");
}

// the pre-call refuses once the minute's count reaches the limit, so 60 of 100 tokens still pass and 50 more refuse
#[tokio::test]
async fn a_success_counts_its_tokens_on_the_check_the_route_reads() {
    let services = started();
    let logger = logger(&services);
    let deployment = limited("tpm", 100);
    logger
        .async_log_success_event(event(payload(60), JsonObject::new()))
        .await
        .unwrap();
    check(&services)
        .async_pre_call_check(&deployment, &mut RequestBody::new())
        .await
        .expect("60 of 100 tokens fit");
    logger
        .async_log_success_event(event(payload(50), JsonObject::new()))
        .await
        .unwrap();
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut RequestBody::new())
        .await
        .expect_err("110 tokens exceed tpm 100");
    assert_eq!(tpm_refusal(error), 110);
}

#[tokio::test]
async fn a_blocking_success_counts_its_tokens_on_the_check_the_route_reads() {
    let services = started();
    let logger = logger(&services);
    let deployment = limited("tpm", 100);
    logger
        .log_success_event(&event(payload(60), JsonObject::new()))
        .unwrap();
    check(&services)
        .pre_call_check(&deployment)
        .expect("60 of 100 tokens fit");
    logger
        .log_success_event(&event(payload(50), JsonObject::new()))
        .unwrap();
    let error = check(&services)
        .pre_call_check(&deployment)
        .expect_err("110 tokens exceed tpm 100");
    assert_eq!(tpm_refusal(error), 110);
}

// LiteLLM reads only hidden_params.litellm_model_name, so a payload model that names the deployment's model counts nothing
#[tokio::test]
async fn a_success_without_the_served_model_name_counts_nothing() {
    let services = started();
    let deployment = limited("tpm", 100);
    let mut unnamed = payload(500);
    unnamed.model = String::from(SERVED_MODEL);
    unnamed.hidden_params.litellm_model_name = None;
    logger(&services)
        .async_log_success_event(event(unnamed, JsonObject::new()))
        .await
        .unwrap();
    check(&services)
        .async_pre_call_check(&deployment, &mut RequestBody::new())
        .await
        .expect("nothing was counted");
}

// "hello world" reserves two of three itpm tokens, so a second reservation fits only once the first is refunded
#[tokio::test]
async fn a_failure_refunds_the_reservation_the_pre_call_made() {
    let services = started();
    let deployment = limited("itpm", 3);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    logger(&services)
        .async_log_failure_event(stashed(&first, payload(0)))
        .await
        .unwrap();
    check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect("the refund frees the first reservation");
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect_err("the second reservation was never refunded");
    itpm_refusal(&error);
}

#[tokio::test]
async fn a_blocking_failure_refunds_the_reservation_the_pre_call_made() {
    let services = started();
    let deployment = limited("itpm", 3);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    logger(&services)
        .log_failure_event(&stashed(&first, payload(0)))
        .unwrap();
    check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect("the refund frees the first reservation");
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect_err("the second reservation was never refunded");
    itpm_refusal(&error);
}

// "hello world" reserves two itpm tokens, and the success moves them to the payload's 20 prompt tokens, so two more overflow the limit of 21
#[tokio::test]
async fn a_success_reconciles_the_reservation_to_the_reported_prompt() {
    let services = started();
    let deployment = limited("itpm", 21);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    logger(&services)
        .async_log_success_event(stashed(&first, payload(60)))
        .await
        .unwrap();
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect_err("the reconciled 20 tokens leave no room for two more");
    itpm_refusal(&error);
}

#[tokio::test]
async fn a_blocking_success_reconciles_the_reservation_to_the_reported_prompt() {
    let services = started();
    let deployment = limited("itpm", 21);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    logger(&services)
        .log_success_event(&stashed(&first, payload(60)))
        .unwrap();
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect_err("the reconciled 20 tokens leave no room for two more");
    itpm_refusal(&error);
}

// the response's one prompt token wins over the payload's 20, so the first reservation shrinks to one and a second fits the limit of 3
#[tokio::test]
async fn a_success_reconciles_to_the_response_usage_first() {
    let services = started();
    let deployment = limited("itpm", 3);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    logger(&services)
        .async_log_success_event(stashed(&first, answered(1)))
        .await
        .unwrap();
    check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect("one reconciled token and two reserved fit 3");
}

// set_optional_pre_call_checks removes the check with its callback, so a success logged while it is off counts nothing once it is back
#[tokio::test]
async fn a_dropped_check_counts_no_success() {
    let services = started();
    let logger = logger(&services);
    let deployment = limited("tpm", 100);
    assert!(reconciled(&services, &[]));
    assert!(services.model_rate_limits().is_none());
    logger
        .async_log_success_event(event(payload(500), JsonObject::new()))
        .await
        .unwrap();
    logger
        .log_success_event(&event(payload(500), JsonObject::new()))
        .unwrap();
    assert!(reconciled(
        &services,
        &[OptionalPreCallCheck::EnforceModelRateLimits]
    ));
    check(&services)
        .async_pre_call_check(&deployment, &mut RequestBody::new())
        .await
        .expect("nothing was counted while the check was off");
}

// a refund logged while the check is off frees nothing, as the removed callback never ran
#[tokio::test]
async fn a_dropped_check_refunds_no_reservation() {
    let services = started();
    let deployment = limited("itpm", 3);
    let mut first = prompt();
    check(&services)
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first reservation fits");
    assert!(reconciled(&services, &[]));
    logger(&services)
        .async_log_failure_event(stashed(&first, payload(0)))
        .await
        .unwrap();
    assert!(reconciled(
        &services,
        &[OptionalPreCallCheck::EnforceModelRateLimits]
    ));
    let error = check(&services)
        .async_pre_call_check(&deployment, &mut prompt())
        .await
        .expect_err("the first reservation still holds its tokens");
    itpm_refusal(&error);
}
