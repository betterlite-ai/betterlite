use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::text_defaults::with_local_cache;
use super::{ANSWER, CHAT_ANSWER};
use crate::api::responses_routes::handler::deployment_hidden;
use crate::app::inference::response_cache::tests::deployment;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::failure_hook::proxy_only::is_proxy_only_error;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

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
    let (app, state, _test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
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
    let (app, state, _test) = hooked_app(CHAT_MODEL, upstream.address, "").await;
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
    let (app, state, _test) = hooked_app(CHAT_MODEL, upstream.address, "").await;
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
    let (app, state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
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
    let (app, state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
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
// the text answer with hidden params that already carry a cost far from the catalog's price, a null model_id and a credential-bearing base
const PRICED_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5},"_hidden_params":{"response_cost":0.42,"model_id":null,"api_base":"https://user:secret1234@upstream.test/v1?key=secret5678"}}"#;
const MASKED_BASE: &str = "https://upstream.test/v1?key=*****";

// what one success log carried: the payload's response, hidden model id and cost, its cost and cache verdict, and the metadata's merged hidden params
#[derive(Debug)]
struct TextLogged {
    response: Option<Json>,
    model_id: Option<String>,
    api_base: Option<String>,
    hidden_cost: Option<Json>,
    response_cost: Decimal,
    cache_hit: Option<bool>,
    merged: Option<Json>,
}

#[derive(Default)]
struct TextLogs(Mutex<Vec<TextLogged>>);

#[async_trait]
impl CallbackLogger for TextLogs {
    fn callback_name(&self) -> &'static str {
        "text_logs"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let logged = TextLogged {
            response: payload.response.clone(),
            model_id: payload.hidden_params.model_id.clone(),
            api_base: payload.hidden_params.api_base.clone(),
            hidden_cost: payload.hidden_params.response_cost.clone(),
            response_cost: payload.response_cost,
            cache_hit: payload.cache_hit,
            merged: event.litellm_metadata.get("hidden_params").cloned(),
        };
        self.0.lock().unwrap().push(logged);
        Ok(())
    }
}

#[tokio::test]
async fn completions_typed_log_full_reply_carries_the_deployment_and_its_cost() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(TEXT_MODEL, upstream.address, DEPLOYMENT).await;
    let seen = Arc::new(TextLogs::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        !exchange.body.contains("_hidden_params"),
        "{}",
        exchange.body
    );
    let client: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(client["model"], "routed");
    drain_tasks(&state).await;
    let logs = seen.0.lock().unwrap();
    let [logged] = logs.as_slice() else {
        panic!("expected one success log: {logs:?}");
    };
    assert_eq!(logged.model_id.as_deref(), Some("text-deployment"));
    // the wrapper logs the provider's answer, before the proxy names the client's model on it
    let response: JsonValue = serde_json::to_value(&logged.response).unwrap();
    assert_eq!(response["model"], "gpt-3.5-turbo-instruct");
    // gpt-3.5-turbo-instruct's 1.5e-6 a prompt token and 2e-6 a completion token over 3 and 2 tokens
    let priced = Decimal::new(85, 7);
    assert_eq!(logged.response_cost, priced);
    let Some(Json::Number(hidden_cost)) = &logged.hidden_cost else {
        panic!("the hidden params should carry the cost: {logged:?}");
    };
    assert_eq!(
        parse_decimal_lexeme(&hidden_cost.to_string()).unwrap(),
        priced
    );
    // the metadata holds the hidden params as the call answered, before the success step prices anything
    let Some(Json::Object(merged)) = &logged.merged else {
        panic!("the metadata should hold the hidden params: {logged:?}");
    };
    let Some(Json::Number(answered)) = merged.get("response_cost") else {
        panic!("the answer's hidden params should carry its cost: {merged:?}");
    };
    assert_eq!(parse_decimal_lexeme(&answered.to_string()).unwrap(), priced);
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

#[tokio::test]
async fn completions_typed_log_carried_hidden_params_keep_their_cost_and_lose_their_secrets() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        PRICED_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(TEXT_MODEL, upstream.address, DEPLOYMENT).await;
    let seen = Arc::new(TextLogs::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        !exchange.body.contains("_hidden_params"),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    let logs = seen.0.lock().unwrap();
    let [logged] = logs.as_slice() else {
        panic!("expected one success log: {logs:?}");
    };
    let carried = Decimal::new(42, 2);
    assert_eq!(logged.response_cost, carried);
    let Some(Json::Object(merged)) = &logged.merged else {
        panic!("the metadata should hold the hidden params: {logged:?}");
    };
    let Some(Json::Number(answered)) = merged.get("response_cost") else {
        panic!("the answer's hidden params should keep their cost: {merged:?}");
    };
    assert_eq!(
        parse_decimal_lexeme(&answered.to_string()).unwrap(),
        carried
    );
    // a null model_id is missing, so the router's deployment id fills it
    assert_eq!(logged.model_id.as_deref(), Some("text-deployment"));
    let deployment = Json::Text(String::from("text-deployment"));
    assert_eq!(merged.get("model_id"), Some(&deployment));
    // the answer's own base reaches neither the payload nor the metadata with its credentials
    assert_eq!(logged.api_base.as_deref(), Some(MASKED_BASE));
    let masked = Json::Text(MASKED_BASE.to_owned());
    assert_eq!(merged.get("api_base"), Some(&masked));
}

#[tokio::test]
async fn completions_typed_log_chat_answer_carries_its_provider_headers() {
    let headers = [
        ("content-type", "application/json"),
        ("x-demo-trace", "trace-7"),
    ];
    let answer = reply("200 OK", &headers, CHAT_ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(CHAT_MODEL, upstream.address, DEPLOYMENT).await;
    let seen = Arc::new(TextLogs::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logs = seen.0.lock().unwrap();
    let [logged] = logs.as_slice() else {
        panic!("expected one success log: {logs:?}");
    };
    let Some(Json::Object(merged)) = &logged.merged else {
        panic!("the metadata should hold the hidden params: {logged:?}");
    };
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
}

// an Anthropic or aiohttp deployment keeps its configured base, so both routes mask it before the callbacks see it
#[test]
fn completions_typed_log_masks_a_credential_bearing_base() {
    let mut configured = deployment();
    configured.api_base = String::from("https://user:secret1234@upstream.test/v1?key=secret5678");
    let answered = Json::Text(String::from("answered-id"));
    let mut hidden = JsonObject::from([
        (String::from("api_base"), Json::Null),
        (String::from("model_id"), answered.clone()),
    ]);
    deployment_hidden(&mut hidden, &configured);
    let masked = Json::Text(MASKED_BASE.to_owned());
    assert_eq!(hidden.get("api_base"), Some(&masked));
    // an id the answer already names stays
    assert_eq!(hidden.get("model_id"), Some(&answered));
    // a regional deployment has no base to stamp
    configured.api_base = String::new();
    let mut regional = JsonObject::new();
    deployment_hidden(&mut regional, &configured);
    assert_eq!(regional.get("api_base"), None);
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
    assert!(second.headers().contains_key("x-litellm-cache-key"));
    drain_tasks(&state).await;
    let logs = seen.0.lock().unwrap();
    assert_eq!(logs.len(), 2_usize, "{logs:?}");
    let hits: Vec<&TextLogged> = logs
        .iter()
        .filter(|logged| logged.cache_hit == Some(true))
        .collect();
    let [hit] = hits.as_slice() else {
        panic!("expected one logged hit: {logs:?}");
    };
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
    // update_response_metadata runs before the success handler marks the call a hit, so it prices the cached answer
    let Some(Json::Number(stamped)) = merged.get("response_cost") else {
        panic!("the hit's hidden params should carry the stamped cost: {merged:?}");
    };
    let priced = Decimal::new(85, 7);
    assert_eq!(parse_decimal_lexeme(&stamped.to_string()).unwrap(), priced);
}
