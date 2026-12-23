use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;

use super::{ANSWER, STREAM};
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};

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
