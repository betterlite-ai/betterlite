use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_sdk::router_passthrough::RouterPassthroughCalls;
use bytes::Bytes;
use futures_util::StreamExt as _;
use indexmap::IndexMap;

use super::support::{JSON_HEADERS, SSE_HEADERS, installed, object, two_deployments, upstream};
use crate::app::inference::router_calls::router_calls;
use crate::app::pass_through::llm_pipeline::router_hop::RouterHop;
use crate::passthrough_route_helpers::router_relay::{
    RouterPassthrough as _, RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"relayed","choices":[]}"#;
const FRAMES: &str = "data: {\"id\":\"one\"}\n\ndata: [DONE]\n\n";

fn hop(state: &Arc<ServerState>) -> RouterHop {
    RouterHop {
        calls: RouterPassthroughCalls {
            generic: router_calls(state).unwrap().generic,
        },
    }
}

fn call(model: &str, stream: bool) -> RouterPassthroughCall {
    let mut body = object(r#"{"messages": []}"#);
    body.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    // vLLM treats even an explicit false as streaming when the key is present.
    if stream {
        body.insert("stream".to_owned(), JsonValue::Bool(true));
    }
    RouterPassthroughCall {
        model: model.to_owned(),
        method: "POST".to_owned(),
        endpoint: "chat/completions".to_owned(),
        request_query_params: IndexMap::from([("trace".to_owned(), "on".to_owned())]),
        request_headers: IndexMap::from([("x-pass-x-client".to_owned(), "relay".to_owned())]),
        json: Some(JsonValue::Object(body)),
        stream,
        litellm_metadata: IndexMap::new(),
    }
}

#[tokio::test]
async fn hop_a_full_reply_is_buffered_with_the_relay_arguments() {
    let primary = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let reply = hop(&state).passthrough_route(call("primary", false)).await;
    let Ok(RouterPassthroughReply::Buffered(answer)) = reply else {
        panic!("a whole upstream body is no buffered reply");
    };
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, Bytes::from_static(ANSWER.as_bytes()));
    let sent = primary.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
    assert!(sent.line.contains("trace=on"), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.lines()
            .any(|line| line.trim_end() == "x-client: relay"),
        "{}",
        sent.head
    );
    assert!(!head.contains("x-pass-x-client"), "{}", sent.head);
    assert!(sent.body.contains("primary-model"), "{}", sent.body);
}

#[tokio::test]
async fn hop_a_stream_reply_is_a_status_stream() {
    let primary = upstream("200 OK", &SSE_HEADERS, FRAMES);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let reply = hop(&state).passthrough_route(call("primary", true)).await;
    let Ok(RouterPassthroughReply::StatusStream {
        status,
        headers,
        stream,
    }) = reply
    else {
        panic!("a streamed upstream body is no status stream");
    };
    assert_eq!(status, 200);
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    assert_eq!(
        content_type.map(|(_, value)| value.as_str()),
        Some("text/event-stream")
    );
    let chunks: Vec<Vec<u8>> = stream.map(Result::unwrap).collect().await;
    assert_eq!(chunks.concat(), FRAMES.as_bytes());
}

#[tokio::test]
async fn hop_an_error_status_is_the_upstream_status() {
    let primary = upstream(
        "429 Too Many Requests",
        &JSON_HEADERS,
        r#"{"error":"slow"}"#,
    );
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let reply = hop(&state).passthrough_route(call("primary", false)).await;
    let Err(RouterPassthroughError::UpstreamStatus(answer)) = reply else {
        panic!("an upstream 429 is no upstream status error");
    };
    assert_eq!(answer.status, 429);
    assert_eq!(answer.body, Bytes::from_static(br#"{"error":"slow"}"#));
}

#[tokio::test]
async fn hop_any_other_error_is_its_text() {
    let primary = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let reply = hop(&state)
        .passthrough_route(call("no-such-model", false))
        .await;
    let Err(RouterPassthroughError::Other(text)) = reply else {
        panic!("a model no provider resolves is no plain error");
    };
    assert!(!text.is_empty());
}
