use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;

use super::ANSWER;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

const ASKED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;
const UPSTREAM_ERROR: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;
const ASKED_STREAM: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
const CUT_STREAM: &str = concat!(
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"bye"},"finish_reason":null}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    "\n\n",
    r#"data: {"error":{"message":"boom","type":"server_error","code":500}}"#,
    "\n\n"
);

#[tokio::test]
async fn callback_only_prompt_failure_runs_the_failure_and_header_hooks() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("age.prompt"),
        "---\ninput:\n  schema:\n    age: integer\n---\nUser: Age {{age}}",
    )
    .unwrap();
    let config = format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    );
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, &config).await;
    let identity = CallbackIdentity {
        class_name: "dotprompt".to_owned(),
        attributes: IndexMap::new(),
    };
    let _registered = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Tracing,
        CallbackList::Callbacks,
    );
    test.hooks.set_headers(BTreeMap::from([(
        "x-prompt-failed".to_owned(),
        "yes".to_owned(),
    )]));
    let request = posted(
        "/v1/chat/completions",
        r#"{"model":"routed","messages":[{"role":"user","content":"Hi"}],"prompt_id":"age","prompt_variables":{"age":"invalid"}}"#,
    );
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::BAD_REQUEST);
    assert!(exchange.sent.is_empty());
    assert_eq!(exchange.headers["x-prompt-failed"], "yes");
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(test.hooks.failure_logging().len(), 1);
    drain_tasks(&state).await;
}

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

#[tokio::test]
async fn chat_failure_log_stream_cut_after_two_chunks_logs_one_failure_with_their_usage() {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        CUT_STREAM,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = record_failures(&state);
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert!(
        exchange.body.contains(r#""content":"good""#),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    assert_eq!(seen.call_ids(), vec![Some("client-call".to_owned())]);
    // the second chunk's usage is what the two chunks billed before the cut
    assert_eq!(seen.total_tokens(), vec![5_i64]);
}
