use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;

use super::RESPONSE;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{ModifiedResponseError, ProxyHookError};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, json, posted};

const MODEL: &str = "openai/gpt-4o";
const ASKED: &str = r#"{"model":"routed","input":"hello"}"#;
const ASKED_STREAM: &str = r#"{"model":"routed","input":"hello","stream":true}"#;
const DURING_DELAY_MILLIS: u64 = 300;

// one canned provider answer: the Responses body, or a stream that ends on its completed event
fn provider(streaming: bool) -> Serving {
    if streaming {
        let events = format!(
            "data: {{\"type\":\"response.created\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\ndata: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\n"
        );
        let answer = reply("200 OK", &[("content-type", "text/event-stream")], &events);
        return serve(answer, Duration::ZERO).unwrap();
    }
    let answer = reply("200 OK", &[("content-type", "application/json")], RESPONSE);
    serve(answer, Duration::ZERO).unwrap()
}

fn raised() -> ProxyHookError {
    ProxyHookError::Other(String::from("blocked"))
}

fn modified() -> ProxyHookError {
    ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
        message: String::from("blocked text"),
        model: String::from("guarded-model"),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    }))
}

#[tokio::test]
async fn responses_call_hooks_during_call_error_is_the_answer_when_the_call_succeeds() {
    let upstream = provider(false);
    let (app, state, test) = hooked_app(MODEL, upstream.address, "").await;
    let refusal = ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused the request"),
    };
    test.hooks.set_during(Err(refusal));
    // the refusal lands after the provider answered, so the call itself succeeded
    let scripted = ScriptedHooks {
        inner: Arc::clone(&test.hooks),
        during_delay: Duration::from_millis(DURING_DELAY_MILLIS),
        guardrail_entry: None,
    };
    install_hooks_service(&test.logging, Arc::new(scripted));
    let exchange = exchanged(app, posted("/v1/responses", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "moderation refused the request");
    assert!(exchange.sent.contains("hello"), "{}", exchange.sent);
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Aresponses)]
    );
    assert_eq!(calls.successes, 0);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}

#[tokio::test]
async fn responses_call_hooks_full_reply_answers_the_body_the_post_call_hook_returns() {
    let upstream = provider(false);
    let (app, state, test) = hooked_app(MODEL, upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "response"})));
    let exchange = exchanged(app, posted("/v1/responses", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body, json!({"id": "hooked", "object": "response"}));
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Aresponses)]
    );
    assert_eq!(calls.successes, 1);
    drain_tasks(&state).await;
    let expected = vec![(String::from("client-call"), RequestStatus::Success)];
    assert_eq!(test.statuses.statuses(), expected);
}

#[rstest]
#[case::full_reply(false, ASKED, r#""object":"response""#)]
#[case::stream(true, ASKED_STREAM, "response.completed")]
#[tokio::test]
async fn responses_call_hooks_headers_hook_reaches_a_full_reply_and_a_stream(
    #[case] streaming: bool,
    #[case] asked: &str,
    #[case] answered: &str,
) {
    let upstream = provider(streaming);
    let (app, _state, test) = hooked_app(MODEL, upstream.address, "").await;
    let added = BTreeMap::from([(String::from("x-hook"), String::from("checked"))]);
    test.hooks.set_headers(added);
    let exchange = exchanged(app, posted("/v1/responses", asked), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hook"], "checked");
    assert!(exchange.body.contains(answered), "{}", exchange.body);
    assert_eq!(test.hooks.calls().headers, 1);
}

#[rstest]
#[case::modified(modified(), StatusCode::OK, "blocked text")]
#[case::raised(raised(), StatusCode::INTERNAL_SERVER_ERROR, "blocked")]
#[tokio::test]
async fn responses_call_hooks_post_call_error_answers_the_block_or_the_failure(
    #[case] error: ProxyHookError,
    #[case] status: StatusCode,
    #[case] text: &str,
) {
    let upstream = provider(false);
    let (app, _state, test) = hooked_app(MODEL, upstream.address, "").await;
    test.hooks.set_success(Err(error));
    let exchange = exchanged(app, posted("/v1/responses", ASKED), upstream).await;
    assert_eq!(exchange.status, status, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    let answered = if status == StatusCode::OK {
        &body["output"][0]["content"][0]["text"]
    } else {
        &body["error"]["message"]
    };
    assert_eq!(answered.as_str(), Some(text), "{body}");
}

#[rstest]
#[case::guarded_hook_ok(true, None, StatusCode::OK, 1)]
#[case::guarded_hook_raises(true, Some(raised()), StatusCode::INTERNAL_SERVER_ERROR, 0)]
#[case::unguarded_hook_raises(false, Some(raised()), StatusCode::INTERNAL_SERVER_ERROR, 1)]
#[tokio::test]
async fn responses_call_hooks_success_log_waits_for_the_post_call_hook_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] refusal: Option<ProxyHookError>,
    #[case] status: StatusCode,
    #[case] logged: usize,
) {
    let upstream = provider(false);
    let (app, state, test) = hooked_app(MODEL, upstream.address, "").await;
    guard_post_call(&test.logging, guarded);
    if let Some(error) = refusal {
        test.hooks.set_success(Err(error));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), upstream).await;
    assert_eq!(exchange.status, status, "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(seen.logged().len(), logged);
}

#[tokio::test]
async fn responses_call_hooks_deferred_log_carries_the_post_call_guardrail_entry() {
    let upstream = provider(false);
    let (app, state, test) = hooked_app(MODEL, upstream.address, "").await;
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
    let exchange = exchanged(app, posted("/v1/responses", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    // the payload was built after the hook wrote its entry, so the log came after the hook
    assert_eq!(logged[0].guardrails, vec![String::from("post-call-guard")]);
}
