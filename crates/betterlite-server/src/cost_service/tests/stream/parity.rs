#![cfg(test)]

use std::str;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{RATES, relay_with_clock};
use crate::app::inference::chat_stream::tests::{
    DONE, FIRST, LAST, USAGE, WITH_USAGE, booted, chat_usage, config, final_usage, logging_state,
    send, sse,
};
use crate::app::inference::chat_stream::{
    ChatStreamInput, DeploymentSlot, StreamCaller, chat_stream,
};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::state::ServerState;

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
#[case::created(r#"data: {"id":"c3","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"cost":0.07}}"#)]
#[case::envelope(
    r#"data: {"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"cost":0.07}}"#
)]
#[tokio::test]
async fn usage_inherits_missing_metadata(#[case] report: &str) {
    let tail = format!("{report}\n\n");
    let (ids, usage) =
        relay_with_clock(sse(&[FIRST, LAST, &tail, DONE]), true, "", SystemTime::now).await;
    assert_eq!(ids.len(), 3);
    assert!(ids.last().unwrap().is_some());
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::new(7, 2)));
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

#[tokio::test]
async fn xai_success_keeps_quote() {
    let report = USAGE.replace(r#""total_tokens":5"#, r#""total_tokens":5,"cost":0.42"#);
    let frames = format!("{FIRST}{LAST}{report}{DONE}").replace("gpt-4o-mini", "grok-3");
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml =
        config(&upstream.address.to_string(), "").replace("openai/gpt-4o-mini", "xai/grok-3");
    let settings = "litellm_settings:\n  cost_margin_config:\n    xai: 0.5\n";
    let (app, state) = booted(&format!("{yaml}{settings}")).await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", WITH_USAGE), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(final_usage(&exchange.body).cost, Some(Decimal::new(42, 2)));
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged.first().unwrap().response_cost, Decimal::new(63, 2));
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
    let mut body = chat_stream(input).await.unwrap();
    let frame = body.next().await.unwrap().unwrap();
    assert!(str::from_utf8(&frame).unwrap().contains("good"));
    drop(body);
    drain_tasks(&state).await;
    let callbacks = seen.logged();
    assert_eq!(callbacks.len(), 1);
    assert_eq!(callbacks.first().unwrap().response_cost, expected);
}
