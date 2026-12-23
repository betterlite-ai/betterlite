use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;

use super::ANSWER;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};

pub(super) const STREAM: &str = concat!(
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"bye"},"finish_reason":"stop"}]}"#,
    "\n\n",
    "data: [DONE]\n\n"
);

const ASKED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;
pub(super) const ASKED_STREAM: &str =
    r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

fn hook_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("x-hook"), String::from("checked")),
        (String::from("x-litellm-call-id"), String::from("hooked-id")),
    ])
}

#[tokio::test]
async fn chat_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "chat.completion"})));
    test.hooks.set_headers(hook_headers());
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body, json!({"id": "hooked", "object": "chat.completion"}));
    assert_eq!(exchange.headers["x-hook"], "checked");
    // the headers hook's answer goes over the route's own call id header
    assert_eq!(exchange.headers["x-litellm-call-id"], "hooked-id");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Acompletion)]
    );
    assert_eq!(calls.successes, 1);
    assert!(
        exchange.sent.contains(r#""content":"hi""#),
        "{}",
        exchange.sent
    );
}

#[tokio::test]
async fn chat_stream_sends_the_hook_headers_before_the_body() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks.set_headers(hook_headers());
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hook"], "checked");
    assert_eq!(exchange.headers["x-litellm-call-id"], "hooked-id");
    assert!(
        exchange.body.contains(r#""content":"good""#),
        "{}",
        exchange.body
    );
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Acompletion)]
    );
    assert_eq!(calls.headers, 1);
}

#[tokio::test]
async fn a_during_call_refusal_answers_after_the_model_call() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let refusal = ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused the request"),
    };
    test.hooks.set_during(Err(refusal));
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "moderation refused the request");
    // the model request still went out, and the answer never ran the success hook
    assert!(
        exchange.sent.contains(r#""content":"hi""#),
        "{}",
        exchange.sent
    );
    assert_eq!(test.hooks.calls().successes, 0);
}
