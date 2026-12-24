use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::ANSWER;
use crate::app::inference::success_logging::tests::guarded::{
    install_guardrail_parts, register_post_call_guard,
};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, json, posted};

const ASKED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn chat_success_log_booted_request_reaches_the_logger_once_with_the_calls_own_response() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "chat.completion"})));
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.body.contains(r#""id":"hooked""#),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let Some(Json::Object(response)) = &logged[0].response else {
        panic!("the logged payload should hold the response");
    };
    assert_eq!(response.get("id"), Some(&Json::Text("c1".to_owned())));
}

#[tokio::test]
async fn chat_success_log_upstream_500_never_reaches_the_logger() {
    let answer = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"boom","type":"server_error"}}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
}

#[rstest]
#[case::guarded_hook_ok(true, true, 1)]
#[case::guarded_hook_raises(true, false, 0)]
#[case::unguarded_hook_raises(false, false, 1)]
#[tokio::test]
async fn chat_success_log_waits_for_the_post_call_hook_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] hook_ok: bool,
    #[case] logged: usize,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    if guarded {
        install_guardrail_parts(&test.logging);
        register_post_call_guard(&test.logging);
    }
    if !hook_ok {
        test.hooks
            .set_success(Err(ProxyHookError::Other(String::from("blocked"))));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status.is_success(), hook_ok, "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(seen.logged().len(), logged);
}
