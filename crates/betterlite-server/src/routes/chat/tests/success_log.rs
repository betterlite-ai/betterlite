use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use chrono::Utc;
use rstest::rstest;
use rust_decimal::Decimal;

use super::ANSWER;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, json, posted};

const HOOK_DELAY_MILLIS: u32 = 400;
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
    guard_post_call(&test.logging, guarded);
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

#[tokio::test]
async fn chat_success_log_deferred_payload_carries_the_post_call_guardrail_entry() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    guard_post_call(&test.logging, true);
    let entry = json!([{"guardrail_name": "post-call-guard", "guardrail_status": "success"}]);
    let scripted = ScriptedHooks {
        inner: Arc::clone(&test.hooks),
        during_delay: Duration::ZERO,
        guardrail_entry: Some(entry),
    };
    install_hooks_service(&test.logging, Arc::new(scripted));
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].guardrails, vec![String::from("post-call-guard")]);
}

#[tokio::test]
async fn chat_success_log_end_time_predates_a_during_call_hook_that_outlasts_the_call() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let scripted = ScriptedHooks {
        inner: Arc::clone(&test.hooks),
        during_delay: Duration::from_millis(u64::from(HOOK_DELAY_MILLIS)),
        guardrail_entry: None,
    };
    install_hooks_service(&test.logging, Arc::new(scripted));
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let finished = Utc::now();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let millis = Decimal::from(finished.timestamp_subsec_millis());
    let finished_at = Decimal::from(finished.timestamp()) + millis / Decimal::from(1000_u32);
    let hook_delay = Decimal::from(HOOK_DELAY_MILLIS) / Decimal::from(1000_u32);
    assert!(
        logged[0].end_time + hook_delay / Decimal::from(2_u32) < finished_at,
        "end_time {} should predate the hook's finish {finished_at}",
        logged[0].end_time
    );
}
