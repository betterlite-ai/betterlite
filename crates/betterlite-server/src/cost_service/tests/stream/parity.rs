#![cfg(test)]

use std::str;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;

use super::{RATES, relay_with_clock};
use crate::app::inference::chat_stream::tests::{
    DONE, FIRST, LAST, PRIORITY_REQUEST, USAGE, WITH_USAGE, booted, chat_usage, config,
    final_usage, logging_state, send, sse,
};
use crate::app::inference::chat_stream::{
    ChatStreamInput, DeploymentSlot, StreamCaller, chat_stream,
};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::state::ServerState;

#[derive(Default)]
pub(super) struct BillingEvents(Mutex<Vec<Arc<LoggerEvent>>>);

impl BillingEvents {
    pub(super) fn logged(&self) -> Vec<Arc<LoggerEvent>> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl CallbackLogger for BillingEvents {
    fn callback_name(&self) -> &'static str {
        "stream_billing_events"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

#[rstest]
#[case::configured_file(r#"{"model":"chat","input":"hi"}"#, "file_search_call", 87)]
#[case::override_tools(r#"{"model":"chat","input":"hi","tools":[]}"#, "file_search_call", 80)]
#[case::configured_web(r#"{"model":"chat","input":"hi"}"#, "web_search_call", 89)]
#[case::override_web(
    r#"{"model":"chat","input":"hi","web_search_options":{"search_context_size":"low"}}"#,
    "web_search_call",
    81
)]
#[tokio::test]
async fn responses_tool_defaults(
    #[case] body: &'static str,
    #[case] output: &str,
    #[case] cents: i64,
) {
    let defaults = "      tools: [{type: file_search, vector_store_ids: [vs_test]}]\n      web_search_options: {search_context_size: high}\n";
    let answer = format!(
        r#"{{"id":"resp_a","object":"response","created_at":7,"status":"completed","model":"gpt-4o-mini","output":[{{"type":"{output}","id":"tool_a","status":"completed"}}],"usage":{{"input_tokens":2,"output_tokens":3,"total_tokens":5}}}}"#
    );
    let response = send("/v1/responses", body, "application/json", &answer, defaults).await;
    let price = response.headers().get("x-litellm-response-cost").unwrap();
    assert_eq!(
        price.to_str().unwrap().parse::<Decimal>().unwrap(),
        Decimal::new(cents, 2)
    );
}

#[rstest]
#[case::deployment(
    WITH_USAGE,
    r#"{"model":"chat","input":"hi"}"#,
    "",
    Decimal::new(18, 1)
)]
#[case::caller(
    r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"service_tier":"default","stream":true,"stream_options":{"include_usage":true}}"#,
    r#"{"model":"chat","input":"hi","service_tier":"default"}"#,
    "", Decimal::new(8, 1))]
#[case::served(
    WITH_USAGE,
    r#"{"model":"chat","input":"hi"}"#,
    r#","service_tier":"default""#,
    Decimal::new(8, 1)
)]
#[tokio::test]
async fn deployment_tier(
    #[case] chat: &'static str,
    #[case] responses: &'static str,
    #[case] served: &str,
    #[case] expected: Decimal,
) {
    let defaults = "      service_tier: priority\n";
    let tail = LAST.replace(r#""created":7"#, &format!(r#""created":7{served}"#));
    let usage = chat_usage(&format!("{tail}{USAGE}"), chat, defaults).await;
    let answer = format!(
        r#"{{"id":"resp_a","object":"response","created_at":7,"status":"completed","model":"gpt-4o-mini","output":[],"usage":{{"input_tokens":2,"output_tokens":3,"total_tokens":5}}{served}}}"#
    );
    let response = send(
        "/v1/responses",
        responses,
        "application/json",
        &answer,
        defaults,
    )
    .await;
    let header = response.headers().get("x-litellm-response-cost").unwrap();
    assert_eq!(
        header.to_str().unwrap().parse::<Decimal>().unwrap(),
        expected
    );
    assert_eq!(usage.cost, Some(expected));
}

#[rstest]
#[case::created(
    r#"data: {"id":"c3","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"cost":0.07}}"#,
    WITH_USAGE, None, Decimal::new(7, 2)
)]
#[case::envelope(
    r#"data: {"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"cost":0.07}}"#,
    WITH_USAGE,
    None,
    Decimal::new(7, 2)
)]
#[case::different_timestamp(
    r#"data: {"id":"c3","object":"chat.completion.chunk","created":8,"model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"cost":0.07}}"#,
    WITH_USAGE, None, Decimal::new(7, 2)
)]
#[case::tier_without_envelope(
    concat!(
        "data: {\"service_tier\":\"default\"}\n\n",
        r#"data: {"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    ),
    PRIORITY_REQUEST, Some("default"), Decimal::new(8, 1)
)]
#[tokio::test]
async fn usage_inherits_missing_metadata(
    #[case] report: &str,
    #[case] request: &'static str,
    #[case] tier: Option<&str>,
    #[case] expected: Decimal,
) {
    let frames = format!("{FIRST}{LAST}{report}\n\n{DONE}");
    let response = send(
        "/v1/chat/completions",
        request,
        "text/event-stream",
        &frames,
        "",
    )
    .await;
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = str::from_utf8(&body).unwrap();
    let usage = final_usage(text);
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(expected));
    let visible = text.strip_suffix(DONE).unwrap().trim_end();
    let tail = visible
        .lines()
        .last()
        .unwrap()
        .strip_prefix("data: ")
        .unwrap();
    let frame: Chunk = serde_json::from_str(tail).unwrap();
    assert_eq!(frame.created, 7);
    assert_eq!(frame.service_tier.as_deref(), tier);
}

#[tokio::test]
async fn stream_bills_elapsed_seconds() {
    let rates = "      cost_per_second: 0.5\n    model_info: {id: seconds}\n";
    let (_, usage) = relay_with_clock(sse(&[FIRST, LAST, USAGE, DONE]), true, rates, || {
        UNIX_EPOCH.checked_add(Duration::from_secs(2)).unwrap()
    })
    .await;
    assert_eq!(usage.cost, Some(Decimal::ONE));
}

#[rstest]
#[case::with_margin("grok-3", Decimal::new(42, 2), Some(Decimal::new(63, 2)))]
#[case::rejected_quote("missing", Decimal::new(-1, 2), None)]
#[tokio::test]
async fn xai_success_keeps_quote(
    #[case] model: &str,
    #[case] quote: Decimal,
    #[case] expected: Option<Decimal>,
) {
    let report = USAGE.replace(
        r#""total_tokens":5"#,
        &format!(r#""total_tokens":5,"cost":{quote}"#),
    );
    let frames = format!("{FIRST}{LAST}{report}{DONE}").replace("gpt-4o-mini", model);
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), "")
        .replace("openai/gpt-4o-mini", &format!("xai/{model}"));
    let settings = "litellm_settings:\n  cost_margin_config:\n    xai: 0.5\n";
    let (app, state) = booted(&format!("{yaml}{settings}")).await;
    let seen = Arc::new(BillingEvents::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", WITH_USAGE), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(final_usage(&exchange.body).cost, Some(quote));
    assert!(!exchange.body.contains("_hidden_params"));
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let event = logged.first().unwrap();
    assert_eq!(event.payload.response_cost, expected.unwrap_or_default());
    assert_eq!(
        event.payload.hidden_params.response_cost,
        expected.map(decimal_json)
    );
    let reply: HiddenReply = transcode(event.payload.response.as_ref().unwrap()).unwrap();
    assert_eq!(reply.usage.cost, Some(quote));
    assert_eq!(reply.hidden.and_then(|fields| fields.response_cost), None);
}

#[derive(Deserialize)]
struct HiddenReply {
    #[serde(rename = "_hidden_params")]
    hidden: Option<HiddenCost>,
    usage: Usage,
}

#[derive(Deserialize)]
struct HiddenCost {
    response_cost: Option<Decimal>,
}

fn disconnect_caller(state: &Arc<ServerState>, hit: bool) -> StreamCaller {
    let mut logged = logging_state();
    if hit {
        let caching = JsonObject::from([("cache_hit".to_owned(), Json::Bool(true))]);
        logged
            .model_call_details
            .insert(CACHING_DETAILS.to_owned(), Json::Object(caching));
    }
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.extensions.insert((DeploymentSlot(0), Instant::now()));
    StreamCaller {
        server: Arc::clone(state),
        source_key: None,
        data: serde_json::from_str(WITH_USAGE).unwrap(),
        parts,
        logging: Some(Arc::new(Mutex::new(logged))),
        cache: None,
        failure: None,
    }
}

#[rstest]
#[case::fresh(false, Decimal::from(8_i32))]
#[case::cached(true, Decimal::ZERO)]
#[tokio::test]
async fn disconnect_callback_charge(#[case] hit: bool, #[case] expected: Decimal) {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let headers = HeaderMap::new();
    let input = ChatStreamInput {
        upstream: stream::iter(sse(&[USAGE, FIRST]))
            .chain(stream::pending())
            .boxed(),
        upstream_headers: &headers,
        caller: disconnect_caller(&state, hit),
        deployment: state.executor.deployments.first().unwrap(),
        request: &request,
        executor: Arc::clone(&state.executor),
        call_id: "call-end",
        now: SystemTime::now,
        counter: Arc::clone(&state.chat_calls().unwrap().counter),
    };
    let mut body = Box::pin(chat_stream(input)).await.unwrap();
    let frame = body.next().await.unwrap().unwrap();
    assert!(str::from_utf8(&frame).unwrap().contains("good"));
    drop(body);
    drain_tasks(&state).await;
    let callbacks = seen.logged();
    assert_eq!(callbacks.len(), 1);
    assert_eq!(callbacks.first().unwrap().response_cost, expected);
}
