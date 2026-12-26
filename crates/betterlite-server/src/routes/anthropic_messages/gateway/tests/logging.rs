use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{
    GatewayMessagesDispatch, MESSAGE, STREAM, answer_of, answering, anthropic_config,
    anthropic_request, clock, failure_of, load, minimax_config, no_interceptors, object, text_of,
};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::tests::state_for;

const COSTLY_MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1},"cost":0.5}"#;

fn eden_request(api_base: &str) -> JsonMap {
    object(&format!(
        r#"{{"model":"edenai/claude-3-haiku-20240307","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"}}"#
    ))
}

fn eden_config(api_base: &str) -> Config {
    load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: edenai/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

// the url, body and reply the request's own state holds once the call is over
fn exchange_of(logging: &Mutex<LoggingState>) -> (String, String, u16, Vec<u8>) {
    let recorded = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let request = recorded
        .upstream_request
        .as_ref()
        .expect("the state holds the upstream request");
    let response = recorded
        .httpx_response
        .as_ref()
        .expect("the state holds the upstream response");
    (
        request.url.to_string(),
        String::from_utf8(request.body.clone()).unwrap(),
        response.status,
        response.body.clone(),
    )
}

#[tokio::test]
async fn gateway_logging_a_native_anthropic_call_records_its_exchange_on_the_request_state() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(&api_base, "");
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    assert_eq!(text_of(&answer_of(outcome.unwrap())), Some("hello"));
    let sent = upstream.finish().unwrap();
    let (url, body, status, reply_body) = exchange_of(&logging);
    assert_eq!(url, format!("{api_base}/v1/messages"));
    assert!(sent.line.starts_with("POST /v1/messages "));
    assert_eq!(body, sent.body);
    assert_eq!(status, 200_u16);
    assert_eq!(reply_body, MESSAGE.as_bytes());
}

#[tokio::test]
async fn gateway_logging_a_host_call_records_its_exchange_on_the_request_state() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&minimax_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = object(&format!(
        r#"{{"model":"minimax/MiniMax-M2","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"}}"#
    ));
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    assert_eq!(text_of(&answer_of(outcome.unwrap())), Some("hello"));
    let sent = upstream.finish().unwrap();
    let (url, body, status, reply_body) = exchange_of(&logging);
    assert!(url.starts_with(&api_base), "{url}");
    let path = url.trim_start_matches(&api_base);
    assert!(
        sent.line.starts_with(&format!("POST {path} ")),
        "{}",
        sent.line
    );
    assert_eq!(body, sent.body);
    assert_eq!(status, 200_u16);
    assert_eq!(reply_body, MESSAGE.as_bytes());
}

#[tokio::test]
async fn gateway_logging_the_host_transform_writes_the_reply_cost_on_the_request_state() {
    let upstream = answering(COSTLY_MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&eden_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let outcome = dispatch
        .dispatch(eden_request(&api_base), Some(Arc::clone(&logging)))
        .await;
    assert_eq!(text_of(&answer_of(outcome.unwrap())), Some("hello"));
    let _sent = upstream.finish().unwrap();
    let details = serde_json::to_value(
        &logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .model_call_details,
    )
    .unwrap();
    assert_eq!(details["response_cost"].as_f64(), Some(0.5_f64));
    let (_url, _body, status, reply_body) = exchange_of(&logging);
    assert_eq!(status, 200_u16);
    assert_eq!(reply_body, COSTLY_MESSAGE.as_bytes());
}

#[tokio::test]
async fn gateway_logging_a_host_call_without_request_state_still_answers() {
    let upstream = answering(COSTLY_MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&eden_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let body = answer_of(
        dispatch
            .dispatch(eden_request(&api_base), None)
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("hello"));
    assert_eq!(body.get("cost").and_then(JsonValue::as_f64), Some(0.5_f64));
    let _sent = upstream.finish().unwrap();
}

#[tokio::test]
async fn gateway_logging_a_stream_records_the_status_and_headers_before_its_body() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(&api_base, r#","stream":true"#);
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    assert!(
        matches!(outcome, Ok(MessagesOutcome::Stream { .. })),
        "the call did not stream"
    );
    let _sent = upstream.finish().unwrap();
    let recorded = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let response = recorded
        .httpx_response
        .as_ref()
        .expect("the stream's response is on the state");
    assert_eq!(response.status, 200_u16);
    assert_eq!(response.headers[CONTENT_TYPE], "text/event-stream");
    assert!(response.body.is_empty());
    assert!(recorded.upstream_request.is_some());
}

#[tokio::test]
async fn gateway_logging_an_upstream_failure_keeps_the_request_without_a_response() {
    let failed = r#"{"type":"error","error":{"type":"api_error","message":"upstream exploded"}}"#;
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            failed,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(&api_base, "");
    let failure = failure_of(dispatch.dispatch(data, Some(Arc::clone(&logging))).await);
    assert_eq!(failure.status, Some(500_u16));
    let _sent = upstream.finish().unwrap();
    let recorded = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let request = recorded
        .upstream_request
        .as_ref()
        .expect("the request is recorded before the send");
    assert_eq!(request.url.to_string(), format!("{api_base}/v1/messages"));
    assert!(recorded.httpx_response.is_none());
}
