use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;

use super::support::*;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;

fn block(original: Option<GuardrailValue>) -> ModifyResponseFailure {
    let mut request_data = BTreeMap::new();
    request_data.insert(
        "model".to_owned(),
        GuardrailValue::Text("blocked-context".to_owned()),
    );
    ModifyResponseFailure {
        message: "blocked".to_owned(),
        model: "messages-test".to_owned(),
        request_data,
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: original,
    }
}

fn paid_usage() -> GuardrailValue {
    let mut usage = BTreeMap::new();
    usage.insert("input_tokens".to_owned(), GuardrailValue::SignedInteger(5));
    usage.insert("output_tokens".to_owned(), GuardrailValue::SignedInteger(2));
    let mut original = BTreeMap::new();
    original.insert("usage".to_owned(), GuardrailValue::Object(usage));
    GuardrailValue::Object(original)
}

fn blocked_harness(original: Option<GuardrailValue>) -> Harness {
    let events = new_events();
    let hooks = FakeHooks::new(
        Arc::clone(&events),
        DuringReply::Blocked(Box::new(block(original))),
    );
    harness_with(
        DispatchReply::Message {
            body: message_body("gpt-4o"),
            hidden: hidden(),
        },
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    )
}

async fn blocked_answer(harness: &Harness, stream: Option<&str>) -> Answer {
    let mut body = messages_body(None);
    if let Some(value) = stream {
        let value: serde_json::Value = serde_json::from_str(value).unwrap();
        body.insert("stream".to_owned(), value);
    }
    send(
        &harness.router(),
        request(Method::POST, MESSAGES_PATH, Some(&body), true),
    )
    .await
}

fn assert_blocked_message(body: &serde_json::Value, input: u64, output: u64) {
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["model"], "messages-test");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "blocked");
    assert_eq!(body["usage"]["input_tokens"], input);
    assert_eq!(body["usage"]["output_tokens"], output);
    assert!(body.get("stop_sequence").is_none());
    assert!(body["id"].as_str().unwrap().starts_with("msg_"));
}

fn assert_key_order(text: &str) {
    let keys = [
        "\"id\"",
        "\"type\"",
        "\"role\"",
        "\"content\"",
        "\"model\"",
        "\"stop_reason\"",
        "\"usage\"",
    ];
    let positions: Vec<usize> = keys
        .iter()
        .map(|key| {
            text.find(key)
                .unwrap_or_else(|| panic!("missing key {key}"))
        })
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
}

#[tokio::test]
async fn blocked_response_preserves_paid_usage() {
    let harness = blocked_harness(Some(paid_usage()));
    let answer = blocked_answer(&harness, None).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_blocked_message(&answer.json(), 5, 2);
    assert_key_order(&answer.text());
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["model"], "blocked-context");

    let harness = blocked_harness(None);
    let answer = blocked_answer(&harness, Some("null")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_blocked_message(&answer.json(), 0, 0);
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );

    let harness = blocked_harness(None);
    let answer = blocked_answer(&harness, Some("false")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_blocked_message(&answer.json(), 0, 0);
}

#[tokio::test]
async fn blocked_stream_holds_one_data_frame() {
    let harness = blocked_harness(Some(paid_usage()));
    let answer = blocked_answer(&harness, Some("true")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(answer.headers.get("x-litellm-call-id").is_none());
    assert!(answer.headers.get("x-litellm-response-cost").is_none());
    let text = answer.text();
    assert_eq!(text.matches("data: ").count(), 1);
    let frame = text.strip_prefix("data: ").unwrap().trim_end();
    let frame: serde_json::Value = serde_json::from_str(frame).unwrap();
    assert_blocked_message(&frame, 5, 2);
}

fn context_harness(status: u16) -> Harness {
    harness(DispatchReply::Context {
        status,
        message: "bad-context",
    })
}

fn context_request() -> Request<Body> {
    let mut request = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(None)),
        true,
    );
    add_header(
        &mut request,
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("req_context"),
    );
    request
}

#[tokio::test]
async fn context_errors_use_their_status() {
    let harness = context_harness(400);
    let answer = send(&harness.router(), context_request()).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let body = answer.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], "bad-context");
    assert_eq!(body["request_id"], "req_context");
    assert!(body["error"].get("param").is_none());
    assert!(body["error"].get("code").is_none());
    assert!(answer.headers.get("x-litellm-call-id").is_none());
    assert!(harness.hooks.failures().is_empty());
    assert!(!recorded(&harness.events).iter().any(|event| {
        event.starts_with("failure:") || event.starts_with("log:") || event.starts_with("close:")
    }));

    let harness = context_harness(503);
    let answer = send(&harness.router(), context_request()).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    let body = answer.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(body["error"]["message"], "bad-context");
    assert_eq!(body["request_id"], "req_context");
    assert!(answer.headers.get("x-litellm-call-id").is_none());
    assert_eq!(harness.hooks.failures().len(), 1);
    let events = recorded(&harness.events);
    assert!(events.contains(&"failure:other".to_owned()));
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("log:") || event.starts_with("close:"))
    );
}
