use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::*;
use crate::api::anthropic_messages_routes::errors::blocked::{decision_object, guardrail_object};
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
    if let Some(encoded) = stream {
        let value: JsonValue = serde_json::from_str(encoded).unwrap();
        body.insert("stream".to_owned(), value);
    }
    send(
        &harness.router(),
        request(Method::POST, MESSAGES_PATH, Some(&body), true),
    )
    .await
}

fn assert_blocked_message(body: &JsonValue, input: u64, output: u64) {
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
    assert!(positions.is_sorted());
}

#[rstest]
#[case::paid(Some(paid_usage()), None, 5_u64, 2_u64)]
#[case::null(None, Some("null"), 0_u64, 0_u64)]
#[case::false_flag(None, Some("false"), 0_u64, 0_u64)]
#[tokio::test]
async fn blocked_response_preserves_paid_usage(
    #[case] original: Option<GuardrailValue>,
    #[case] stream: Option<&str>,
    #[case] input: u64,
    #[case] output: u64,
) {
    let harness = blocked_harness(original);
    let answer = blocked_answer(&harness, stream).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_blocked_message(&answer.json(), input, output);
    assert_key_order(&answer.text());
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["model"], "blocked-context");
    assert_eq!(
        harness.hooks.failure_states(),
        vec![Some(CALL_ID.to_owned())]
    );
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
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
    let message: JsonValue = serde_json::from_str(frame).unwrap();
    assert_blocked_message(&message, 5, 2);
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

#[rstest]
#[case::bad_request(400_u16, "invalid_request_error", false)]
#[case::below_server_error(499_u16, "api_error", false)]
#[case::first_server_error(500_u16, "api_error", true)]
#[case::unavailable(503_u16, "api_error", true)]
#[tokio::test]
async fn context_errors_use_their_status(
    #[case] status: u16,
    #[case] error_type: &str,
    #[case] calls_hook: bool,
) {
    let harness = context_harness(status);
    let answer = send(&harness.router(), context_request()).await;
    assert_eq!(answer.status.as_u16(), status);
    let body = answer.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], error_type);
    assert_eq!(body["error"]["message"], "bad-context");
    assert_eq!(body["request_id"], "req_context");
    assert!(body["error"].get("param").is_none());
    assert!(body["error"].get("code").is_none());
    assert!(answer.headers.get("x-litellm-call-id").is_none());
    assert_eq!(harness.hooks.failures().len(), usize::from(calls_hook));
    let events = recorded(&harness.events);
    assert_eq!(events.contains(&"failure:other".to_owned()), calls_hook);
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("log:") || event.starts_with("close:"))
    );
}

#[test]
fn decision_objects_carry_every_request_field() {
    let mut data = messages_body(None);
    data.insert("stream".to_owned(), JsonValue::Bool(true));
    let object = decision_object(&data);
    assert_eq!(
        object.get("model"),
        Some(&Json::Text("messages-test".to_owned()))
    );
    assert_eq!(object.get("stream"), Some(&Json::Bool(true)));
}

#[test]
fn guardrail_objects_carry_every_request_field() {
    let mut fields = BTreeMap::new();
    fields.insert(
        "model".to_owned(),
        GuardrailValue::Text("blocked-context".to_owned()),
    );
    let object = guardrail_object(&fields);
    assert_eq!(
        object.get("model"),
        Some(&Json::Text("blocked-context".to_owned()))
    );
}
