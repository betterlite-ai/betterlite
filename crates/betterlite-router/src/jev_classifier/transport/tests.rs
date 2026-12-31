#![cfg(test)]

use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use indexmap::IndexMap;

use super::decisions::decisions_request;
use super::http::transport_error;
use super::{JevDispatch, JevTransportError};
use crate::jev_classifier::wire::{ChoiceType, JevChoiceQuestion};

fn text(request: &RequestMap, key: &str) -> String {
    serde_json::to_string(request.get(key).unwrap()).unwrap()
}

// the dispatch RouterJevClassifierClient builds for one call, with every field distinguishable
fn jev_dispatch() -> JevDispatch {
    let criteria = IndexMap::from([("cheap".to_owned(), "small tasks".to_owned())]);
    let questions = IndexMap::from([(
        "tier".to_owned(),
        JevChoiceQuestion {
            kind: ChoiceType::Choice,
            instructions: "Pick a tier".to_owned(),
            criteria,
        },
    )]);
    let metadata = IndexMap::from([(
        "internal_call_origin".to_owned(),
        Json::Text("autorouter_classifier".to_owned()),
    )]);
    let session = IndexMap::from([
        (
            "litellm_session_id".to_owned(),
            Json::Text("session-7".to_owned()),
        ),
        (
            "litellm_trace_id".to_owned(),
            Json::Text("trace-9".to_owned()),
        ),
    ]);
    JevDispatch {
        model: "jev-latest".to_owned(),
        state: "api".to_owned(),
        questions,
        timeout: Duration::from_millis(3000),
        metadata,
        proxy_server_request: Json::Object(IndexMap::from([(
            "originating_request_masked".to_owned(),
            Json::Text("masked".to_owned()),
        )])),
        turn_off_message_logging: Some(true),
        session,
    }
}

#[test]
fn decisions_request_keys_follow_litellm_order() {
    let request = decisions_request(&jev_dispatch()).unwrap();
    let keys: Vec<&str> = request.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "model",
            "state",
            "questions",
            "timeout",
            "num_retries",
            "disable_fallbacks",
            "metadata",
            "proxy_server_request",
            "turn_off_message_logging",
            "litellm_session_id",
            "litellm_trace_id",
        ]
    );
}

#[test]
fn decisions_request_carries_the_model_state_timeout_and_controls() {
    let dispatch = jev_dispatch();
    let request = decisions_request(&dispatch).unwrap();
    assert_eq!(text(&request, "model"), r#""jev-latest""#);
    assert_eq!(text(&request, "state"), r#""api""#);
    assert_eq!(text(&request, "timeout"), "3.0");
    assert_eq!(text(&request, "num_retries"), "0");
    assert_eq!(text(&request, "disable_fallbacks"), "true");
    assert_eq!(
        text(&request, "metadata"),
        r#"{"internal_call_origin":"autorouter_classifier"}"#
    );
    assert_eq!(
        request.get("proxy_server_request"),
        Some(&dispatch.proxy_server_request)
    );
    assert_eq!(text(&request, "turn_off_message_logging"), "true");
    assert_eq!(text(&request, "litellm_session_id"), r#""session-7""#);
    assert_eq!(text(&request, "litellm_trace_id"), r#""trace-9""#);
}

#[test]
fn an_absent_logging_flag_projects_to_null() {
    let mut dispatch = jev_dispatch();
    dispatch.turn_off_message_logging = None;
    let request = decisions_request(&dispatch).unwrap();
    assert_eq!(text(&request, "turn_off_message_logging"), "null");
}

#[test]
fn decisions_request_carries_the_typed_questions_in_field_order() {
    let request = decisions_request(&jev_dispatch()).unwrap();
    assert_eq!(
        text(&request, "questions"),
        r#"{"tier":{"type":"choice","instructions":"Pick a tier","criteria":{"cheap":"small tasks"}}}"#
    );
}

#[test]
fn an_http_timeout_becomes_a_transport_timeout() {
    assert!(matches!(
        transport_error(HttpError::Timeout),
        JevTransportError::Timeout
    ));
}

#[test]
fn another_http_failure_becomes_a_transport_failure() {
    assert!(matches!(
        transport_error(HttpError::TooLarge { limit: 16 }),
        JevTransportError::Failed { .. }
    ));
}
