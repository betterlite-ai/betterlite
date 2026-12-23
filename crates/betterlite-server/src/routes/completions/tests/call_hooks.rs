use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;

use super::{ANSWER, STREAM};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};
use crate::routes::completions::error::internal_failure;

const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";

fn hook_headers() -> BTreeMap<String, String> {
    BTreeMap::from([(String::from("x-hook"), String::from("checked"))])
}

#[tokio::test]
async fn completion_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "text_completion"})));
    test.hooks.set_headers(hook_headers());
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body, json!({"id": "hooked", "object": "text_completion"}));
    assert_eq!(exchange.headers["x-hook"], "checked");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AtextCompletion)]
    );
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert!(
        exchange.sent.contains(r#""prompt":"hi""#),
        "{}",
        exchange.sent
    );
}

#[tokio::test]
async fn completion_stream_sends_the_hook_headers_before_the_body() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_headers(hook_headers());
    let body = r#"{"model":"routed","prompt":"hi","stream":true}"#;
    let exchange = exchanged(app, posted("/v1/completions", body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hook"], "checked");
    assert!(exchange.body.contains(" hello"), "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AtextCompletion)]
    );
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.successes, 0);
}

// LiteLLM's except clause reads a status_code a ProxyException lacks and answers 500; the step's 400 is kept (docs/deviations/B8803.yaml)
#[tokio::test]
async fn a_completion_step_failure_keeps_its_status() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
    let request = posted("/v1/completions", r#"{"model":7,"prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "'model' must be a string.");
    assert_eq!(body["error"]["param"], "model");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert!(test.hooks.calls().during.is_empty());
}

#[tokio::test]
async fn a_completion_during_call_refusal_answers_the_except_clause() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_during(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused"),
    }));
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "403: moderation refused");
    assert_eq!(body["error"]["type"], "None");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    assert_eq!(test.hooks.calls().successes, 0);
}

#[tokio::test]
async fn internal_failure_answers_500_with_its_message() {
    let response = internal_failure("the hooks could not start", "call-7", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()["x-litellm-call-id"], "call-7");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["message"], "the hooks could not start");
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["litellm_call_id"], "call-7");
}
