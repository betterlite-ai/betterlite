use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::text_defaults::with_local_cache;
use super::{ANSWER, CHAT_ANSWER};
use crate::app::inference::response_cache::tests::deployment;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::failure_hook::proxy_only::is_proxy_only_error;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{
    Exchanged, drain_tasks, exchanged, hooked_app, posted,
};
use crate::routes::completions::hidden::{bridged_hidden, deployment_hidden};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";
const CHAT_MODEL: &str = "openai/gpt-4";
const STREAMED: &str =
    r#"{"model":"routed","prompt":"hi","stream":true,"stream_options":{"include_usage":true}}"#;

// a bridged chat stream whose last chunk carries the usage the client asked for
const USAGE_STREAM: &str = concat!(
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\" hello\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
    "data: [DONE]\n\n"
);

#[tokio::test]
async fn completions_log_full_reply_reaches_the_logger_once_with_the_call_id() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let response: JsonValue = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(response["id"], "cmpl-1");
}

// the stream logs the chat response the end of stream assembles, never the text reply
#[tokio::test]
async fn completions_typed_log_stream_still_logs_the_assembled_response_once() {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        USAGE_STREAM,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app(CHAT_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/completions", STREAMED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let response: JsonValue = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(response["object"], "chat.completion");
    assert_eq!(response["choices"][0]["message"]["content"], " hello there");
    assert_eq!(response["usage"]["prompt_tokens"], 3_i64);
    assert_eq!(response["usage"]["completion_tokens"], 2_i64);
    assert_eq!(response["usage"]["total_tokens"], 5_i64);
}

#[tokio::test]
async fn completions_log_client_that_leaves_mid_stream_logs_nothing() {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        USAGE_STREAM,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app(CHAT_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let response = app
        .oneshot(posted("/v1/completions", STREAMED))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    assert!(frames.next().await.is_some());
    drop(frames);
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
}

#[tokio::test]
async fn completions_log_upstream_500_logs_one_failure_and_runs_the_failure_hook_once() {
    let answer = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"boom","type":"server_error"}}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let failures = record_failures(&state);
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
    assert_eq!(failures.call_ids(), vec![Some("client-call".to_owned())]);
    assert_eq!(test.hooks.calls().failures, 1_usize);
    // the hook step hands the hook the request's own logging object
    assert_eq!(test.hooks.failure_logging().len(), 1_usize);
}

#[tokio::test]
async fn completions_log_pre_call_rejection_reaches_the_hook_as_a_proxy_only_error() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    let request = posted("/v1/completions", r#"{"model":7,"prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    // no logging object exists yet, so the hook builds its own
    assert!(test.hooks.failure_logging().is_empty());
    let handed = test.hooks.handed_failures();
    assert_eq!(handed.len(), 1_usize);
    let failure = &handed[0];
    assert_eq!(failure.request_route.as_deref(), Some("/v1/completions"));
    assert_eq!(failure.route, None);
    assert!(matches!(failure.error, ProxyHookError::Proxy(_)));
    let route = failure.request_route.as_deref();
    assert!(is_proxy_only_error(&failure.error, None, route));
}

const DEPLOYMENT: &str = "    model_info:\n      id: text-deployment\n";
const ASKED: &str = r#"{"model":"routed","prompt":"hi"}"#;
// a provider reply whose own _hidden_params claim another deployment, a cost, a cache hit and a credential-bearing base
const CONFLICTING_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5},"_hidden_params":{"response_cost":0.42,"model_id":"provider-id","cache_hit":true,"api_base":"https://user:secret1234@upstream.test/v1?key=secret5678"}}"#;
const MASKED_BASE: &str = "https://upstream.test/v1?key=*****";
// the deployment's own token rates, far from the catalog's gpt-3.5-turbo-instruct prices
const PRICED_DEPLOYMENT: &str = "      input_cost_per_token: 0.001\n      output_cost_per_token: 0.002\n    model_info:\n      id: text-deployment\n";

// a text reply whose provider sent a null usage, which TextCompletionResponse fills with zero counts
const NULL_USAGE_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":null}"#;
const REDACTED_DEPLOYMENT: &str = "    model_info:\n      id: text-deployment\nlitellm_settings:\n  turn_off_message_logging: true\n";
const PER_SECOND_DEPLOYMENT: &str =
    "      cost_per_second: 2\n    model_info:\n      id: text-deployment\n";
const PRIORITY_DEPLOYMENT: &str =
    "      service_tier: priority\n    model_info:\n      id: text-deployment\n";
// a chat reply that names no tier, so the bill falls back to the one the call asked for
const MINI_ANSWER: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":" hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

// what one success log carried: the payload's response, hidden model id and cost, its cost, cache verdict and key, the metadata's merged hidden params, the logging object's original_response and the payload as JSON
#[derive(Debug)]
struct TextLogged {
    response: Option<Json>,
    model_id: Option<String>,
    api_base: Option<String>,
    hidden_cost: Option<Json>,
    response_cost: Decimal,
    cache_hit: Option<bool>,
    cache_key: Option<String>,
    merged: Option<Json>,
    metadata: String,
    original: Option<Json>,
    serialized: String,
    start_time: Decimal,
    end_time: Decimal,
}

#[derive(Default)]
struct TextLogs(Mutex<Vec<TextLogged>>);

#[async_trait]
impl CallbackLogger for TextLogs {
    fn callback_name(&self) -> &'static str {
        "text_logs"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let logged = TextLogged {
            response: payload.response.clone(),
            model_id: payload.hidden_params.model_id.clone(),
            api_base: payload.hidden_params.api_base.clone(),
            hidden_cost: payload.hidden_params.response_cost.clone(),
            response_cost: payload.response_cost,
            cache_hit: payload.cache_hit,
            cache_key: payload.cache_key.clone(),
            merged: event.litellm_metadata.get("hidden_params").cloned(),
            metadata: serde_json::to_string(event.litellm_metadata.as_ref()).unwrap(),
            original: call.call_details.get("original_response").cloned(),
            serialized: serde_json::to_string(&**payload).unwrap(),
            start_time: payload.start_time,
            end_time: payload.end_time,
        };
        self.0.lock().unwrap().push(logged);
        Ok(())
    }
}

// one logged completion of `asked` on a deployment of `model` whose upstream answers after `delay`, with the client's exchange and the merged hidden params the log carried
async fn logged_call(
    model: &str,
    body: &str,
    extra: &str,
    asked: &str,
    delay: Duration,
) -> (Exchanged, TextLogged, JsonObject) {
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let request = posted("/v1/completions", asked);
    logged_request(model, answer, extra, request, delay).await
}

async fn logged_request(
    model: &str,
    answer: Vec<u8>,
    extra: &str,
    request: Request<Body>,
    delay: Duration,
) -> (Exchanged, TextLogged, JsonObject) {
    let upstream = serve(answer, delay).unwrap();
    let (app, state, _test) = routed_app(model, upstream.address, extra).await;
    let seen = Arc::new(TextLogs::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        !exchange.body.contains("_hidden_params"),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    let mut logs = seen.0.lock().unwrap();
    assert_eq!(logs.len(), 1_usize, "{logs:?}");
    let logged = logs.remove(0);
    let Some(Json::Object(merged)) = logged.merged.clone() else {
        panic!("the metadata should hold the hidden params: {logged:?}");
    };
    (exchange, logged, merged)
}

fn decimal(value: Option<&Json>) -> Decimal {
    let Some(Json::Number(number)) = value else {
        panic!("expected a number: {value:?}");
    };
    parse_decimal_lexeme(&number.to_string()).unwrap()
}

#[tokio::test]
async fn completions_typed_log_full_reply_carries_the_deployment_and_its_cost() {
    let (exchange, logged, merged) =
        logged_call(TEXT_MODEL, ANSWER, DEPLOYMENT, ASKED, Duration::ZERO).await;
    // a payload with message logging on carries the provider's text, so the redacted test below reads the same field
    assert!(
        logged.serialized.contains(" hello"),
        "{}",
        logged.serialized
    );
    let client: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(client["model"], "routed");
    assert_eq!(logged.model_id.as_deref(), Some("text-deployment"));
    // the wrapper logs the provider's answer, before the proxy names the client's model on it
    let response: JsonValue = serde_json::to_value(&logged.response).unwrap();
    assert_eq!(response["model"], "gpt-3.5-turbo-instruct");
    // gpt-3.5-turbo-instruct's 1.5e-6 a prompt token and 2e-6 a completion token over 3 and 2 tokens
    let priced = Decimal::new(85, 7);
    assert_eq!(logged.response_cost, priced);
    assert_eq!(decimal(logged.hidden_cost.as_ref()), priced);
    // the metadata holds the hidden params as the call answered, before the success step prices anything
    assert_eq!(decimal(merged.get("response_cost")), priced);
    let deployment = Json::Text(String::from("text-deployment"));
    assert_eq!(merged.get("model_id"), Some(&deployment));
    let call_id = Json::Text(String::from("client-call"));
    assert_eq!(merged.get("litellm_call_id"), Some(&call_id));
    let Some(Json::Text(api_base)) = merged.get("api_base") else {
        panic!("the hidden params should carry the deployment's base: {merged:?}");
    };
    assert!(api_base.ends_with("/v1"), "{api_base}");
    // a text endpoint's answer carries no provider headers to log
    assert_eq!(merged.get("headers"), None);
    // the router hands the wrapper the deployment's model, never the client's alias
    let deployed = exchange.headers["x-litellm-model-name"].to_str().unwrap();
    assert_eq!(deployed, TEXT_MODEL);
    let named = Json::Text(deployed.to_owned());
    assert_eq!(merged.get("litellm_model_name"), Some(&named));
}

// TextCompletionResponse starts a fresh HiddenParams so the provider cannot supply a deployment, cost or hit
#[tokio::test]
async fn completions_typed_log_drops_the_provider_hidden_params_and_keeps_its_original_response() {
    let (_exchange, logged, merged) = logged_call(
        TEXT_MODEL,
        CONFLICTING_ANSWER,
        DEPLOYMENT,
        ASKED,
        Duration::ZERO,
    )
    .await;
    let priced = Decimal::new(85, 7);
    assert_eq!(logged.response_cost, priced);
    assert_eq!(decimal(merged.get("response_cost")), priced);
    assert_eq!(logged.model_id.as_deref(), Some("text-deployment"));
    let deployment = Json::Text(String::from("text-deployment"));
    assert_eq!(merged.get("model_id"), Some(&deployment));
    assert_ne!(logged.cache_hit, Some(true));
    assert_ne!(merged.get("cache_hit"), Some(&Json::Bool(true)));
    let api_base = logged.api_base.as_deref().unwrap();
    assert!(!api_base.contains("secret"), "{api_base}");
    assert!(api_base.ends_with("/v1"), "{api_base}");
    assert!(!logged.metadata.contains("secret1234"));
    let original: JsonValue = serde_json::to_value(&logged.original).unwrap();
    assert_eq!(original["id"], "cmpl-1");
    assert_eq!(original["model"], "gpt-3.5-turbo-instruct");
}

// post_call logs the SDK's dump before TextCompletionResponse fills the usage, so the provider's null usage stays null
#[tokio::test]
async fn completions_typed_log_keeps_the_sdk_dump_with_its_null_usage() {
    let (_exchange, logged, merged) = logged_call(
        TEXT_MODEL,
        NULL_USAGE_ANSWER,
        DEPLOYMENT,
        ASKED,
        Duration::ZERO,
    )
    .await;
    let Some(Json::Object(original)) = &logged.original else {
        panic!("the logging object should keep the SDK's dump: {logged:?}");
    };
    assert_eq!(original.get("usage"), Some(&Json::Null));
    let id = Json::Text(String::from("cmpl-1"));
    assert_eq!(original.get("id"), Some(&id));
    let Some(Json::Text(dump)) = merged.get("original_response") else {
        panic!("message logging should keep the serialized completion");
    };
    assert_eq!(serde_json::from_str::<JsonObject>(dump).unwrap(), *original);
    assert!(dump.contains(" hello"));
}

// turn_off_message_logging redacts the payload's choices, and no copy of the provider's answer rides beside them
#[rstest]
#[case::global(REDACTED_DEPLOYMENT, false)]
#[case::request(DEPLOYMENT, true)]
#[tokio::test]
async fn completions_typed_log_keeps_the_provider_text_out_of_a_redacted_payload(
    #[case] extra: &str,
    #[case] by_header: bool,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let mut request = posted("/v1/completions", ASKED);
    if by_header {
        request.headers_mut().insert(
            "x-litellm-enable-message-redaction",
            HeaderValue::from_static("true"),
        );
    }
    let (exchange, logged, merged) =
        logged_request(TEXT_MODEL, answer, extra, request, Duration::ZERO).await;
    assert!(exchange.body.contains(" hello"));
    assert_eq!(merged.get("original_response"), None);
    assert!(!logged.metadata.contains("hello"));
    assert!(
        !logged.serialized.contains("hello"),
        "{}",
        logged.serialized
    );
    assert_eq!(logged.model_id.as_deref(), Some("text-deployment"));
    // A logger reading the SDK dump directly can still correlate the response by id.
    let original: JsonValue = serde_json::to_value(&logged.original).unwrap();
    assert_eq!(original["id"], "cmpl-1");
    assert_eq!(original["choices"][0]["text"], "redacted-by-litellm");
}

// the router hands the call the deployment's own rates, so the log prices 3 prompt tokens at 0.001 and 2 completion tokens at 0.002
#[tokio::test]
async fn completions_typed_log_prices_the_full_reply_with_the_deployment_rates() {
    let (_exchange, logged, merged) =
        logged_call(TEXT_MODEL, ANSWER, PRICED_DEPLOYMENT, ASKED, Duration::ZERO).await;
    let priced = Decimal::new(7, 3);
    assert_eq!(logged.response_cost, priced);
    assert_eq!(decimal(merged.get("response_cost")), priced);
    assert_eq!(decimal(logged.hidden_cost.as_ref()), priced);
}

// the cost a cost_per_second: 2 deployment bills over the payload's start and end, with the payload's and the merged cost
fn elapsed_charge(logged: &TextLogged, merged: &JsonObject) -> (Decimal, Decimal) {
    let hidden = decimal(merged.get("response_cost"));
    assert_eq!(logged.response_cost, hidden);
    let elapsed = logged.end_time - logged.start_time;
    (elapsed * Decimal::from(2_i64), hidden)
}

// a reply with no response_ms bills the logging object's start to end at the deployment's cost_per_second
#[tokio::test]
async fn completions_typed_log_prices_a_per_second_deployment_over_the_call() {
    let delay = Duration::from_millis(300);
    let (_exchange, logged, merged) =
        logged_call(TEXT_MODEL, ANSWER, PER_SECOND_DEPLOYMENT, ASKED, delay).await;
    let (expected, hidden) = elapsed_charge(&logged, &merged);
    // the payload's times are the same start and answer the bill reads, up to their microsecond rounding
    assert!(
        (hidden - expected).abs() < Decimal::new(1, 4),
        "{hidden} {expected}"
    );
    assert!(hidden >= Decimal::new(6, 1), "{hidden}");
}

// TextCompletionResponse bills a response_ms the reply names, at 2 a second over 2.5 seconds
#[tokio::test]
async fn completions_typed_log_bills_the_explicit_response_ms() {
    let answer = ANSWER.replace(r#""usage""#, r#""response_ms":2500,"usage""#);
    let (_exchange, logged, merged) = logged_call(
        TEXT_MODEL,
        &answer,
        PER_SECOND_DEPLOYMENT,
        ASKED,
        Duration::ZERO,
    )
    .await;
    assert_eq!(decimal(merged.get("response_cost")), Decimal::from(5_i64));
    assert_eq!(logged.response_cost, Decimal::from(5_i64));
}

// a provider's own _response_ms never reaches TextCompletionResponse's private field, so the call's times bill instead of zero
#[tokio::test]
async fn completions_typed_log_ignores_a_provider_response_ms_of_its_own() {
    let answer = ANSWER.replace(r#""usage""#, r#""_response_ms":0,"usage""#);
    let delay = Duration::from_millis(300);
    let (_exchange, logged, merged) =
        logged_call(TEXT_MODEL, &answer, PER_SECOND_DEPLOYMENT, ASKED, delay).await;
    let (expected, hidden) = elapsed_charge(&logged, &merged);
    assert!(
        (hidden - expected).abs() < Decimal::new(1, 4),
        "{hidden} {expected}"
    );
    assert!(hidden >= Decimal::new(6, 1), "{hidden}");
}

// the router hands the call the deployment's service_tier, and the bill falls back to it when the request and reply name none
#[tokio::test]
async fn completions_typed_log_prices_a_chat_backed_completion_at_the_deployment_tier() {
    let model = "openai/gpt-4o-mini";
    let (_exchange, logged, merged) = logged_call(
        model,
        MINI_ANSWER,
        PRIORITY_DEPLOYMENT,
        ASKED,
        Duration::ZERO,
    )
    .await;
    // gpt-4o-mini's priority rates, 2.5e-7 a prompt token and 1e-6 a completion token, over 3 and 2 tokens; the standard ones give 1.65e-6
    let priority = Decimal::new(275, 8);
    assert_eq!(decimal(merged.get("response_cost")), priority);
    assert_eq!(logged.response_cost, priority);
}

// a request's additional_drop_params takes service_tier out of the logged options, so the bill falls back to the standard rates
#[tokio::test]
async fn completions_typed_log_prices_the_standard_tier_when_the_request_drops_it() {
    let model = "openai/gpt-4o-mini";
    let asked = r#"{"model":"routed","prompt":"hi","additional_drop_params":["service_tier"]}"#;
    let (_exchange, logged, merged) = logged_call(
        model,
        MINI_ANSWER,
        PRIORITY_DEPLOYMENT,
        asked,
        Duration::ZERO,
    )
    .await;
    // gpt-4o-mini's standard 1.5e-7 a prompt token and 6e-7 a completion token over 3 and 2 tokens
    let standard = Decimal::new(165, 8);
    assert_eq!(decimal(merged.get("response_cost")), standard);
    assert_eq!(logged.response_cost, standard);
}

// the router setdefaults default_litellm_params into the request, so its drop list applies unless the request names its own, an empty one included
#[rstest]
#[case::router_default_drops_the_tier(ASKED, Decimal::new(165, 8))]
#[case::empty_request_list_keeps_it(
    r#"{"model":"routed","prompt":"hi","additional_drop_params":[]}"#,
    Decimal::new(275, 8)
)]
#[tokio::test]
async fn completions_typed_log_prices_the_tier_the_router_default_drop_list_leaves(
    #[case] asked: &str,
    #[case] expected: Decimal,
) {
    let extra = format!(
        "{PRIORITY_DEPLOYMENT}router_settings:\n  default_litellm_params:\n    additional_drop_params: [service_tier]\n"
    );
    let model = "openai/gpt-4o-mini";
    let (_exchange, logged, merged) =
        logged_call(model, MINI_ANSWER, &extra, asked, Duration::ZERO).await;
    assert_eq!(decimal(merged.get("response_cost")), expected);
    assert_eq!(logged.response_cost, expected);
}

// a router default_litellm_params service_tier reaches the bill on a deployment that names no tier
#[tokio::test]
async fn completions_typed_log_prices_the_router_default_tier() {
    let extra = "    model_info:\n      id: text-deployment\nrouter_settings:\n  default_litellm_params:\n    service_tier: priority\n";
    let model = "openai/gpt-4o-mini";
    let (_exchange, logged, merged) =
        logged_call(model, MINI_ANSWER, extra, ASKED, Duration::ZERO).await;
    let priority = Decimal::new(275, 8);
    assert_eq!(decimal(merged.get("response_cost")), priority);
    assert_eq!(logged.response_cost, priority);
}

// completion() copies the request's aws_region_name, then the router default's, then the deployment's
#[rstest]
#[case::router_default_beats_the_deployment(
    r#"{"model":"routed","prompt":"hi","drop_params":true}"#,
    "eu-west-3"
)]
#[case::request_beats_both(
    r#"{"model":"routed","prompt":"hi","aws_region_name":"ap-south-1","drop_params":true}"#,
    "ap-south-1"
)]
#[tokio::test]
async fn completions_typed_log_region_follows_the_request_then_the_router_default(
    #[case] asked: &str,
    #[case] expected: &str,
) {
    let extra = "      aws_region_name: us-west-2\n    model_info:\n      id: text-deployment\nrouter_settings:\n  default_litellm_params:\n    aws_region_name: eu-west-3\n";
    let (_exchange, _logged, merged) =
        logged_call(CHAT_MODEL, CHAT_ANSWER, extra, asked, Duration::ZERO).await;
    let region = Json::Text(expected.to_owned());
    assert_eq!(merged.get("region_name"), Some(&region));
}

// with no request region and no router default, completion() copies the deployment's own
#[tokio::test]
async fn completions_typed_log_region_falls_back_to_the_deployment() {
    let extra = "      aws_region_name: us-west-2\n    model_info:\n      id: text-deployment\n";
    let asked = r#"{"model":"routed","prompt":"hi","drop_params":true}"#;
    let (_exchange, _logged, merged) =
        logged_call(CHAT_MODEL, CHAT_ANSWER, extra, asked, Duration::ZERO).await;
    let region = Json::Text(String::from("us-west-2"));
    assert_eq!(merged.get("region_name"), Some(&region));
}

// completion() copies the deployment's own aws_region_name, and an AWS_REGION_NAME environment names no region for it
#[tokio::test]
async fn completions_typed_log_region_is_the_deployment_argument_not_the_environment() {
    let source = "model_list:\n  - model_name: routed\n    litellm_params:\n      model: openai/gpt-4\n      api_key: sk-test\n    model_info:\n      id: unset-region\n  - model_name: routed\n    litellm_params:\n      model: openai/gpt-4\n      api_key: sk-test\n      aws_region_name: us-west-2\n    model_info:\n      id: explicit-region\n";
    let environment = BTreeMap::from([(
        String::from("AWS_REGION_NAME"),
        String::from("eu-central-1"),
    )]);
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let config = loader.load(source).unwrap();
    // the legacy Bedrock settings fill the environment's region in for the first deployment
    let legacy = &config.sections.bedrock_settings.deployments[0];
    assert_eq!(legacy.region_name.as_deref(), Some("eu-central-1"));
    let (executor, shared) = executor_and_shared(&config, environment, None);
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let regions: Vec<Option<Json>> = state
        .executor
        .deployments
        .iter()
        .map(|row| {
            bridged_hidden(&HeaderMap::new(), row, &state, &JsonMap::new())
                .get("region_name")
                .cloned()
        })
        .collect();
    let explicit = Json::Text(String::from("us-west-2"));
    assert_eq!(regions, [Some(Json::Null), Some(explicit)]);
}

#[tokio::test]
async fn completions_typed_log_chat_answer_carries_its_provider_headers() {
    let headers = [
        ("content-type", "application/json"),
        ("x-demo-trace", "trace-7"),
        ("Set-Cookie", "session=private-cookie"),
        ("cookie", "private-echo"),
        ("Authorization", "private-auth"),
        ("proxy-authorization", "private-proxy"),
        ("x-api-key", "private-key"),
        ("api-key", "private-api"),
        ("llm_provider-authorization", "private-prefixed"),
    ];
    let answer = reply("200 OK", &headers, CHAT_ANSWER);
    let request = posted("/v1/completions", ASKED);
    let (_exchange, logged, merged) =
        logged_request(CHAT_MODEL, answer, DEPLOYMENT, request, Duration::ZERO).await;
    assert!(!logged.metadata.contains("private-"));
    assert!(!logged.serialized.contains("private-"));
    let response: JsonValue = serde_json::to_value(&logged.response).unwrap();
    let headers_logged = &response["_hidden_params"]["headers"];
    assert_eq!(headers_logged["x-demo-trace"], "trace-7");
    assert!(headers_logged.get("set-cookie").is_none());
    let Some(Json::Object(additional)) = merged.get("additional_headers") else {
        panic!("the hidden params should carry the provider headers: {merged:?}");
    };
    let trace = Json::Text(String::from("trace-7"));
    assert_eq!(additional.get("llm_provider-x-demo-trace"), Some(&trace));
    // the raw headers ride beside the projection, as the success logger's response_headers reads them
    let Some(Json::Object(raw)) = merged.get("headers") else {
        panic!("the hidden params should carry the raw provider headers: {merged:?}");
    };
    assert_eq!(raw.get("x-demo-trace"), Some(&trace));
    assert_eq!(raw.get("set-cookie"), None);
    // completion() names the chat call's provider and aws region, which the text answer copies
    let provider = Json::Text(String::from("openai"));
    assert_eq!(merged.get("custom_llm_provider"), Some(&provider));
    assert_eq!(merged.get("region_name"), Some(&Json::Null));
}

// set_hidden_params logs get_api_base over the deployment's params, masked, and always the router's deployment id
#[tokio::test]
async fn completions_typed_log_resolves_and_masks_the_deployment_base() {
    let source = "model_list:\n  - model_name: routed\n    litellm_params:\n      model: openai/gpt-3.5-turbo-instruct\n      api_key: sk-test\n    model_info:\n      id: text-deployment\n";
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(source).unwrap();
    let (executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    // a deployment the router doesn't list keeps the base the transport resolved, as an Anthropic or aiohttp row writes it
    let mut configured = deployment();
    configured.api_base = String::from("https://user:secret1234@upstream.test/v1?key=secret5678");
    let answered = Json::Text(String::from("answered-id"));
    let mut hidden = JsonObject::from([(String::from("model_id"), answered)]);
    deployment_hidden(&mut hidden, &configured, &state);
    let masked = Json::Text(MASKED_BASE.to_owned());
    assert_eq!(hidden.get("api_base"), Some(&masked));
    let own = Json::Text(configured.model_id.clone());
    assert_eq!(hidden.get("model_id"), Some(&own));
    // a regional deployment has no base to name
    configured.api_base = String::new();
    deployment_hidden(&mut hidden, &configured, &state);
    assert_eq!(hidden.get("api_base"), Some(&Json::Null));
    // an OpenAI deployment that names no base logs get_api_base's default, not the transport's /v1 one
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    configured.model_id = String::from("text-deployment");
    configured.api_base = String::from("https://api.openai.com/v1");
    deployment_hidden(&mut hidden, &configured, &state);
    let default = Json::Text(String::from("https://api.openai.com"));
    assert_eq!(hidden.get("api_base"), Some(&default));
}

#[tokio::test(flavor = "multi_thread")]
async fn completions_typed_log_cache_hit_merges_its_hidden_params() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(TEXT_MODEL, upstream.address, DEPLOYMENT).await;
    with_local_cache(&state);
    let seen = Arc::new(TextLogs::default());
    record_successes(&state, &seen);
    let first = exchanged(app.clone(), posted("/v1/completions", ASKED), upstream).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    let second = app.oneshot(posted("/v1/completions", ASKED)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let key = String::from(second.headers()["x-litellm-cache-key"].to_str().unwrap());
    drain_tasks(&state).await;
    let logs = seen.0.lock().unwrap();
    assert_eq!(logs.len(), 2_usize, "{logs:?}");
    let mut hits = logs.iter().filter(|logged| logged.cache_hit == Some(true));
    let hit = hits.next().unwrap();
    assert!(hits.next().is_none(), "expected one logged hit: {logs:?}");
    assert_eq!(hit.model_id.as_deref(), Some("text-deployment"));
    assert_eq!(hit.response_cost, Decimal::ZERO);
    let Some(Json::Object(merged)) = &hit.merged else {
        panic!("the hit's metadata should hold its hidden params: {hit:?}");
    };
    assert_eq!(merged.get("cache_hit"), Some(&Json::Bool(true)));
    let deployment = Json::Text(String::from("text-deployment"));
    assert_eq!(merged.get("model_id"), Some(&deployment));
    let call_id = Json::Text(String::from("client-call"));
    assert_eq!(merged.get("litellm_call_id"), Some(&call_id));
    // the caching handler stamps the key the client's header names on the hit's hidden params
    assert_eq!(hit.cache_key.as_deref(), Some(key.as_str()));
    assert_eq!(merged.get("cache_key"), Some(&Json::Text(key)));
    // update_response_metadata runs before the success handler marks the call a hit, so it prices the cached answer
    assert_eq!(decimal(merged.get("response_cost")), Decimal::new(85, 7));
}
