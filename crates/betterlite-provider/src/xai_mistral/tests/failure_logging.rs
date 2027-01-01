#![cfg(test)]
use super::*;
use crate::anthropic_dispatch::gateway::logging::{TracingSink, state};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use chrono::Utc;
use rstest::rstest;
use std::sync::Mutex;

const ROUTE_CALL_ID: &str = "route-call";

fn request_state() -> Mutex<LoggingState> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let now = Utc::now().fixed_offset();
    let (logging, _env) = state(&TracingSink, &redactor, "grok", ROUTE_CALL_ID, now).unwrap();
    Mutex::new(logging)
}

// the plan, its decode error for a 429 answer, and the messages the binding posts as input
fn failed_plan(model: &str, body: &[u8]) -> (PreparedRequest, OperationError, Json) {
    let deployment = listed(model);
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"original"}],"headers":{"x-id":"supplied","Cookie":"session-sentinel","X-McP-AuTh":"token-sentinel"}}"#).unwrap(),
    };
    let input = convert(&chat.request.messages).unwrap();
    let operation = OperationRequest::Chat(Box::new(chat));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let raw = UpstreamResponse {
        status: 429,
        headers: HeaderMap::new(),
        body: body.to_vec(),
    };
    let Err(error) = XaiMistral.decode(&prepared, Upstream::Buffered(raw)) else {
        panic!("the 429 answer decoded")
    };
    (prepared, error, input)
}

// _complete_xai's except block posts on the request's own logging object; the Mistral handler has no such block
#[rstest]
#[case::text(b"quota", "quota")]
#[case::binary(&[0xff], "the provider answered with status 429")]
fn xai_failure_posts_on_the_request_state(#[case] body: &[u8], #[case] expected: &str) {
    let (prepared, error, input) = failed_plan("xai/grok", body);
    let logging = request_state();
    prepared.post_failure(&error, &logging);
    let posted = logging.into_inner().unwrap();
    assert_eq!(posted.litellm_call_id, ROUTE_CALL_ID);
    let details = &posted.model_call_details;
    assert_eq!(details.get("input"), Some(&input));
    assert_eq!(
        details.get("original_response"),
        Some(&Json::Text(expected.to_owned()))
    );
    let Some(Json::Object(args)) = details.get("additional_args") else {
        panic!("no additional_args posted")
    };
    let Some(Json::Object(headers)) = args.get("headers") else {
        panic!("no supplied headers posted")
    };
    assert_eq!(headers.len(), 1);
    assert_eq!(
        headers.get("x-id"),
        Some(&Json::Text("supplied".to_owned()))
    );

    let (mistral, mistral_error, _input) = failed_plan("mistral/large", body);
    let untouched = request_state();
    mistral.post_failure(&mistral_error, &untouched);
    let kept = untouched.into_inner().unwrap();
    assert!(!kept.model_call_details.contains_key("original_response"));
    assert!(!kept.model_call_details.contains_key("additional_args"));
}

// a reply that is not JSON posts the decode error's text, the way str(e) reads it
#[test]
fn invalid_response_posts_the_original_exception() {
    let deployment = listed("xai/up");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#)
            .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"invalid".to_vec(),
    };
    let Err(error) = XaiMistral.decode(&prepared, Upstream::Buffered(raw)) else {
        panic!("expected a decode failure")
    };
    let logging = request_state();
    prepared.post_failure(&error, &logging);
    let posted = logging.into_inner().unwrap();
    assert_eq!(
        posted.model_call_details.get("original_response"),
        Some(&Json::Text(error.to_string()))
    );
}
