#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::StreamExt as _;
use rstest::rstest;

use super::{
    GatewayMessagesDispatch, MESSAGE, STREAM, answer_of, answering, anthropic_config,
    anthropic_request, clock, error_of, failure_of, no_interceptors, object, text_of,
};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::tests::state_for;

#[tokio::test]
async fn gateway_logging_records_the_sent_request_and_full_response() {
    let upstream = serve(
        reply("201 Created", &[("x-provider-id", "response-1")], MESSAGE),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(&base, r#","extra_headers":{"x-test":"outbound"},"top_k":3"#);
    let answer = dispatch
        .dispatch(data, Some(Arc::clone(&logging)))
        .await
        .unwrap();
    assert_eq!(text_of(&answer_of(answer)), Some("hello"));
    let sent = upstream.finish().unwrap();
    let held = logging.lock().unwrap();
    let request = held.upstream_request.as_ref().unwrap();
    assert_eq!(request.url.as_str(), format!("{base}/v1/messages"));
    assert_eq!(request.headers["x-test"], "outbound");
    assert!(sent.head.to_ascii_lowercase().contains("x-test: outbound"));
    assert_eq!(request.body, sent.body.as_bytes());
    assert!(sent.body.contains(r#""top_k":3"#));
    let response = held.httpx_response.as_ref().unwrap();
    assert_eq!(response.status, 201);
    assert_eq!(response.headers["x-provider-id"], "response-1");
    assert_eq!(response.body, MESSAGE.as_bytes());
}

#[tokio::test]
async fn native_input_masks_mcp_authorization() {
    let upstream = answering(MESSAGE);
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(
        &base,
        r#","mcp_servers":[{"type":"url","name":"docs","url":"https://mcp.example.test/sse","authorization_token":"sentinel-0015"}]"#,
    );
    let answer = dispatch
        .dispatch(data, Some(Arc::clone(&logging)))
        .await
        .unwrap();
    assert_eq!(text_of(&answer_of(answer)), Some("hello"));
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains("sentinel-0015"));
    let held = logging.lock().unwrap();
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    let message = &details["input"][0];
    assert_eq!(message["role"], "user");
    let content: JsonValue = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        content["mcp_servers"][0]["authorization_token"],
        "sent*****0015"
    );
    assert_eq!(content, details["additional_args"]["complete_input_dict"]);
    assert!(!details.to_string().contains("sentinel"));
}

#[tokio::test]
async fn gateway_logging_keeps_the_request_when_transport_fails() {
    let refused = RefusedPort::bind().unwrap();
    let base = format!("http://{}", refused.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let mut state = logging_state();
    state.request_logging.log_raw_request_response = true;
    state
        .callback_dynamic_params
        .insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    let logging = Arc::new(Mutex::new(state));
    let data = anthropic_request(&base, "");
    let failure = error_of(dispatch.dispatch(data, Some(Arc::clone(&logging))).await);
    assert_eq!(failure.status(), 500);
    let held = logging.lock().unwrap();
    let request = held.upstream_request.as_ref().unwrap();
    assert_eq!(request.url.as_str(), format!("{base}/v1/messages"));
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    assert_eq!(
        details["raw_request_typed_dict"]["raw_request_body"],
        "redacted-by-litellm"
    );
    assert_eq!(
        details["api_call_start_time"],
        details["first_api_call_start_time"]
    );
    assert!(details["first_api_call_start_time"].is_string());
    assert!(held.httpx_response.is_none());
}

#[rstest]
#[case::full(false)]
#[case::stream(true)]
#[tokio::test]
async fn gateway_logging_bad_status_is_a_failure(#[case] streaming: bool) {
    let upstream = serve(
        reply(
            "400 Bad Request",
            &[("content-type", "text/plain")],
            "bad input",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let data = anthropic_request(&base, &format!(r#","stream":{streaming}"#));
    let logging = Arc::new(Mutex::new(logging_state()));
    let failure = failure_of(dispatch.dispatch(data, Some(Arc::clone(&logging))).await);
    assert_eq!(failure.status, Some(400));
    let sent = upstream.finish().unwrap();
    let held = logging.lock().unwrap();
    assert_eq!(
        held.upstream_request.as_ref().unwrap().body,
        sent.body.as_bytes()
    );
    assert!(held.httpx_response.is_none());
}

#[tokio::test]
async fn gateway_logging_stream_records_headers_without_reading_the_body() {
    let upstream = serve(
        reply(
            "202 Accepted",
            &[("content-type", "text/event-stream")],
            STREAM,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let data = anthropic_request(&base, r#","stream":true"#);
    let logging = Arc::new(Mutex::new(logging_state()));
    let answer = dispatch
        .dispatch(data, Some(Arc::clone(&logging)))
        .await
        .unwrap();
    let MessagesOutcome::Stream { mut source, .. } = answer else {
        panic!("expected a stream");
    };
    assert_stream_response(&logging.lock().unwrap());
    source.items.next().await.unwrap().unwrap();
    let sent = upstream.finish().unwrap();
    let held = logging.lock().unwrap();
    assert_eq!(
        held.upstream_request.as_ref().unwrap().body,
        sent.body.as_bytes()
    );
}

fn assert_stream_response(state: &LoggingState) {
    let response = state.httpx_response.as_ref().unwrap();
    assert_eq!(response.status, 202);
    assert_eq!(response.headers["content-type"], "text/event-stream");
    assert!(response.body.is_empty());
}

#[rstest]
#[case::request(true)]
#[case::advisor(false)]
#[tokio::test]
async fn gateway_logging_host_transform_uses_the_supplied_state(#[case] supplied: bool) {
    let priced = MESSAGE.replace(r#""usage":"#, r#""cost":0.25,"usage":"#);
    let upstream = answering(&priced);
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"edenai/claude-3-haiku","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{base}","api_key":"sk-upstream"}}"#
    ));
    let logging = Arc::new(Mutex::new(logging_state()));
    let state = supplied.then(|| Arc::clone(&logging));
    let answer = dispatch.dispatch(data, state).await.unwrap();
    assert_eq!(text_of(&answer_of(answer)), Some("hello"));
    let sent = upstream.finish().unwrap();
    let held = logging.lock().unwrap();
    let cost: Json = serde_json::from_str("0.25").unwrap();
    assert_eq!(
        held.model_call_details.get("response_cost"),
        supplied.then_some(&cost)
    );
    if supplied {
        assert_eq!(
            held.upstream_request.as_ref().unwrap().body,
            sent.body.as_bytes()
        );
        assert_eq!(
            held.httpx_response.as_ref().unwrap().body,
            priced.as_bytes()
        );
    }
}

#[tokio::test]
async fn gateway_logging_records_pre_call_details_and_preserves_the_first_start() {
    let upstream = answering(MESSAGE);
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let mut state = logging_state();
    state.request_logging.log_raw_request_response = true;
    state.litellm_params.insert(
        "metadata".to_owned(),
        serde_json::from_str(r#"{"source":"test"}"#).unwrap(),
    );
    let first = Json::Text(state.start_time.to_rfc3339());
    state
        .model_call_details
        .insert("first_api_call_start_time".to_owned(), first.clone());
    let logging = Arc::new(Mutex::new(state));
    let data = anthropic_request(&base, "");
    let _answer = dispatch
        .dispatch(data, Some(Arc::clone(&logging)))
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    let held = logging.lock().unwrap();
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    assert_pre_call(&details, &base, &sent.body);
    assert_eq!(
        held.model_call_details.get("first_api_call_start_time"),
        Some(&first)
    );
}

fn assert_pre_call(details: &JsonValue, base: &str, sent: &str) {
    assert_eq!(details["input"][0]["role"], "user");
    assert_eq!(details["input"][0]["content"], sent);
    let args = &details["additional_args"];
    let body: JsonValue = serde_json::from_str(sent).unwrap();
    assert_eq!(args["complete_input_dict"], body);
    assert_eq!(args["api_base"], format!("{base}/v1/messages"));
    assert_eq!(args["headers"]["x-api-key"], "sk****am");
    assert_eq!(details["litellm_params"]["api_base"], args["api_base"]);
    assert_eq!(details["raw_request_typed_dict"]["raw_request_body"], body);
    assert!(details["litellm_params"]["metadata"]["raw_request"].is_string());
    assert!(details["api_call_start_time"].is_string());
    assert_ne!(
        details["api_call_start_time"],
        details["first_api_call_start_time"]
    );
}
