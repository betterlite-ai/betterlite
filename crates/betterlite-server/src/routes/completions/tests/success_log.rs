use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use futures_util::StreamExt as _;
use tower::ServiceExt as _;

use super::ANSWER;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::failure_hook::proxy_only::is_proxy_only_error;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;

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

#[tokio::test]
async fn completions_log_stream_logs_once_at_its_end_with_the_summed_usage() {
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
