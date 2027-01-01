use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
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
use crate::app::inference::response_cache::tests::deployment;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::failure_hook::proxy_only::is_proxy_only_error;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{
    Exchanged, drain_tasks, exchanged, hooked_app, posted,
};
use crate::routes::completions::hidden::deployment_hidden;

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
// a provider reply whose own _hidden_params claim another deployment, a cost, a cache hit and a credential-bearing base
const CONFLICTING_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5},"_hidden_params":{"response_cost":0.42,"model_id":"provider-id","cache_hit":true,"api_base":"https://user:secret1234@upstream.test/v1?key=secret5678"}}"#;
const MASKED_BASE: &str = "https://upstream.test/v1?key=*****";
// the deployment's own token rates, far from the catalog's gpt-3.5-turbo-instruct prices
const PRICED_DEPLOYMENT: &str = "      input_cost_per_token: 0.001\n      output_cost_per_token: 0.002\n    model_info:\n      id: text-deployment\n";

// what one success log carried: the payload's response, hidden model id and cost, its cost, cache verdict and key, and the metadata's merged hidden params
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
            cache_key: payload.cache_key.clone(),
            merged: event.litellm_metadata.get("hidden_params").cloned(),
        };
        self.0.lock().unwrap().push(logged);
        Ok(())
    }
}

// one logged text completion, with the client's exchange and the merged hidden params the log carried
async fn logged_text(body: &str, extra: &str) -> (Exchanged, TextLogged, JsonObject) {
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(TEXT_MODEL, upstream.address, extra).await;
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
    let (exchange, logged, merged) = logged_text(ANSWER, DEPLOYMENT).await;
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

// TextCompletionResponse starts a fresh HiddenParams: the provider's own map names no deployment, cost or hit, and original_response holds the provider's JSON
#[tokio::test]
async fn completions_typed_log_drops_the_provider_hidden_params_and_keeps_its_original_response() {
    let (_exchange, logged, merged) = logged_text(CONFLICTING_ANSWER, DEPLOYMENT).await;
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
    let Some(Json::Text(original)) = merged.get("original_response") else {
        panic!("the hidden params should keep the provider's JSON: {merged:?}");
    };
    let provider: JsonValue = serde_json::from_str(original).unwrap();
    assert_eq!(provider["id"], "cmpl-1");
    assert_eq!(provider["model"], "gpt-3.5-turbo-instruct");
    assert_eq!(provider.get("_hidden_params"), None);
}

// the router hands the call the deployment's own rates, so the log prices 3 prompt tokens at 0.001 and 2 completion tokens at 0.002
#[tokio::test]
async fn completions_typed_log_prices_the_full_reply_with_the_deployment_rates() {
    let (_exchange, logged, merged) = logged_text(ANSWER, PRICED_DEPLOYMENT).await;
    let priced = Decimal::new(7, 3);
    assert_eq!(logged.response_cost, priced);
    assert_eq!(decimal(merged.get("response_cost")), priced);
    assert_eq!(decimal(logged.hidden_cost.as_ref()), priced);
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
    // completion() names the chat call's provider and aws region, which the text answer copies
    let provider = Json::Text(String::from("openai"));
    assert_eq!(merged.get("custom_llm_provider"), Some(&provider));
    assert_eq!(merged.get("region_name"), Some(&Json::Null));
}

// set_hidden_params logs get_api_base over the deployment's params, masked, and always the router's deployment id
#[tokio::test]
async fn completions_typed_log_resolves_and_masks_the_deployment_base() {
    let unused = SocketAddr::from(([127_u8, 0, 0, 1], 9_u16));
    let (_app, state, _test) = hooked_app(TEXT_MODEL, unused, DEPLOYMENT).await;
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
    let source = "model_list:\n  - model_name: routed\n    litellm_params:\n      model: openai/gpt-3.5-turbo-instruct\n      api_key: sk-test\n    model_info:\n      id: text-deployment\n";
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let config = loader.load(source).unwrap();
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
    let header = second.headers()["x-litellm-cache-key"].to_str().unwrap();
    let key = header.to_owned();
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
    // the caching handler stamps the key the client's header names on the hit's hidden params
    assert_eq!(hit.cache_key.as_deref(), Some(key.as_str()));
    assert_eq!(merged.get("cache_key"), Some(&Json::Text(key)));
    // update_response_metadata runs before the success handler marks the call a hit, so it prices the cached answer
    let Some(Json::Number(stamped)) = merged.get("response_cost") else {
        panic!("the hit's hidden params should carry the stamped cost: {merged:?}");
    };
    let priced = Decimal::new(85, 7);
    assert_eq!(parse_decimal_lexeme(&stamped.to_string()).unwrap(), priced);
}
