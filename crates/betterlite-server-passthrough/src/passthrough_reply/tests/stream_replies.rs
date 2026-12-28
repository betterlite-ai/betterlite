use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use futures_util::StreamExt as _;
use futures_util::stream;

use super::support::{
    EVENT_STREAM, Fixture, RecordingHooks, Success, body_of, delta_frame, header_of, holds, pairs,
    request, value,
};
use crate::passthrough_reply::stream::{ReplyBody, StreamedReply, stream_reply};

fn chunked(parts: Vec<Vec<u8>>) -> ReplyBody {
    ReplyBody::Stream(stream::iter(parts.into_iter().map(|part| Ok(Bytes::from(part)))).boxed())
}

fn custom_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-call-id", HeaderValue::from_static("call-1"));
    headers.insert("content-length", HeaderValue::from_static("99"));
    headers
}

fn streamed(status: u16, body: ReplyBody) -> StreamedReply {
    StreamedReply {
        status,
        headers: pairs(&[("Content-Encoding", "gzip"), ("x-amzn-requestid", "req-1")]),
        body,
    }
}

fn bedrock(endpoint: &str) -> Fixture {
    Fixture::new(
        request("bedrock", endpoint),
        RecordingHooks::answering(Success::Echo, &[]),
    )
}

#[tokio::test]
async fn stream_relays_with_the_merged_headers_and_media_type() {
    let fixture = bedrock("/model/claude/invoke-with-response-stream");
    let upstream = streamed(201, chunked(vec![b"one".to_vec(), b"two".to_vec()]));
    let answer = stream_reply(&fixture.scope(true), upstream, &custom_headers())
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 201);
    assert_eq!(header_of(&answer, "content-type"), Some(EVENT_STREAM));
    assert_eq!(header_of(&answer, "x-amzn-requestid"), Some("req-1"));
    assert_eq!(header_of(&answer, "x-litellm-call-id"), Some("call-1"));
    assert_eq!(header_of(&answer, "content-encoding"), None);
    assert_eq!(body_of(answer).await, Bytes::from_static(b"onetwo"));
    assert_eq!(fixture.hook.calls(), 0);
}

#[tokio::test]
async fn stream_relays_a_rewritable_endpoint_without_a_running_guardrail() {
    let fixture = bedrock("/model/claude/converse-stream");
    let frame = delta_frame("Hello");
    let upstream = streamed(200, chunked(vec![frame.clone()]));
    let answer = stream_reply(&fixture.scope(false), upstream, &custom_headers())
        .await
        .unwrap();
    assert_eq!(body_of(answer).await, Bytes::from(frame));
    assert_eq!(fixture.hook.calls(), 0);
}

#[tokio::test]
async fn stream_buffers_and_rewrites_a_rewritable_endpoint() {
    let fixture = bedrock("/model/claude/converse-stream");
    let frame = delta_frame("Hello");
    let (head, tail) = frame.split_at(10);
    let upstream = streamed(206, chunked(vec![head.to_vec(), tail.to_vec()]));
    let answer = stream_reply(&fixture.scope(true), upstream, &custom_headers())
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 200);
    assert_eq!(header_of(&answer, "content-type"), Some(EVENT_STREAM));
    assert_eq!(header_of(&answer, "x-litellm-call-id"), Some("call-1"));
    assert_eq!(header_of(&answer, "content-length"), None);
    assert_eq!(header_of(&answer, "x-amzn-requestid"), None);
    assert!(holds(&body_of(answer).await, "World"));
    assert_eq!(fixture.hook.calls(), 1);
}

#[tokio::test]
async fn stream_other_providers_relay_without_a_media_type() {
    let fixture = Fixture::new(
        request("openai", "/v1/responses"),
        RecordingHooks::answering(Success::Echo, &[]),
    );
    let upstream = streamed(200, chunked(vec![b"data: {}\n\n".to_vec()]));
    let answer = stream_reply(&fixture.scope(true), upstream, &HeaderMap::new())
        .await
        .unwrap();
    assert_eq!(header_of(&answer, "content-type"), None);
    assert_eq!(header_of(&answer, "x-amzn-requestid"), Some("req-1"));
}

#[tokio::test]
async fn stream_full_body_answers_through_the_buffered_reply() {
    let fixture = Fixture::new(
        request("openai", "/v1/responses"),
        RecordingHooks::answering(Success::Answer(value(r#"{"answer": "changed"}"#)), &[]),
    );
    let upstream = StreamedReply {
        status: 200,
        headers: pairs(&[("content-type", "application/json")]),
        body: ReplyBody::Full(Bytes::from_static(b"{\"answer\": \"original\"}")),
    };
    let answer = stream_reply(&fixture.scope(true), upstream, &custom_headers())
        .await
        .unwrap();
    assert_eq!(
        body_of(answer).await,
        Bytes::from_static(b"{\"answer\":\"changed\"}")
    );
    assert_eq!(
        fixture.hooks.bodies(),
        vec![value(r#"{"answer": "original"}"#)]
    );
}

#[tokio::test]
async fn stream_full_body_streams_when_the_buffered_reply_declines() {
    let fixture = bedrock("/model/claude/converse-stream");
    let upstream = streamed(202, ReplyBody::Full(Bytes::from_static(b"whole")));
    let answer = stream_reply(&fixture.scope(false), upstream, &custom_headers())
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 202);
    assert_eq!(header_of(&answer, "content-type"), None);
    assert_eq!(header_of(&answer, "x-litellm-call-id"), Some("call-1"));
    assert_eq!(header_of(&answer, "content-encoding"), None);
    assert_eq!(body_of(answer).await, Bytes::from_static(b"whole"));
    assert!(fixture.hooks.bodies().is_empty());
}
