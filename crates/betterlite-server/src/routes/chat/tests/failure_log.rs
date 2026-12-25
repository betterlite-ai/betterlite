use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::ANSWER;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

const ASKED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;
const UPSTREAM_ERROR: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

#[tokio::test]
async fn chat_failure_log_upstream_500_logs_once_and_runs_the_failure_hook_once() {
    let answer = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        UPSTREAM_ERROR,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = record_failures(&state);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(seen.call_ids(), vec![Some("client-call".to_owned())]);
    assert_eq!(test.hooks.calls().failures, 1);
    // the route step hands the hook the request's own logging object
    assert_eq!(test.hooks.failure_logging().len(), 1);
}

#[tokio::test]
async fn chat_failure_log_pre_call_rejection_runs_the_failure_hook_once() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = record_failures(&state);
    let request = posted("/v1/chat/completions", r#"{"model":5,"messages":[]}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    assert_eq!(test.hooks.calls().failures, 1);
    // no logging object exists yet, so the hook builds its own
    assert!(test.hooks.failure_logging().is_empty());
    assert!(seen.call_ids().is_empty());
}

#[tokio::test]
async fn chat_failure_log_served_call_logs_no_failure() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = record_failures(&state);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    assert!(seen.call_ids().is_empty());
    assert_eq!(test.hooks.calls().failures, 0);
}
