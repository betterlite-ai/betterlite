#![cfg(test)]

use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use futures_util::stream::BoxStream;
use secrecy::SecretString;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::route::Route;
use crate::endpoint::sse::SSEUsageParser;
use crate::relay::ReplyStream;
use crate::relay::sdk::{SdkCallError, SdkChunk};
use crate::relay::tests::{
    ENDPOINT_MODEL, SDK_KEY, TokenPrices, dec, endpoint_with, fixed_prices, object, sdk_setup,
    token_text,
};
use crate::relay::{RecordGate, StreamRecorder};

use super::stream_reply;

fn source(
    chunks: Vec<Result<SdkChunk, SdkCallError>>,
) -> BoxStream<'static, Result<SdkChunk, SdkCallError>> {
    stream::iter(chunks).boxed()
}

async fn drain(mut body: ReplyStream) -> Vec<u8> {
    let mut collected = Vec::new();
    while let Some(chunk) = body.next().await {
        collected.extend_from_slice(&chunk.unwrap());
    }
    collected
}

async fn drained_text(body: ReplyStream) -> String {
    String::from_utf8(drain(body).await).unwrap()
}

fn usage_chunk() -> SdkChunk {
    SdkChunk::Json(object(
        r#"{"usage":{"prompt_tokens":5,"completion_tokens":6}}"#,
    ))
}

fn sdk_error(error_type: &str, message: &str) -> SdkCallError {
    SdkCallError {
        error_type: String::from(error_type),
        message: String::from(message),
        status: Some(500),
    }
}

fn stream_recorder(endpoint: Arc<ModelEndpoint>, model: Option<String>) -> StreamRecorder {
    StreamRecorder {
        endpoint,
        model,
        parser: SSEUsageParser::default(),
        collected: Vec::new(),
        is_sse: true,
        cost: None,
        gate: RecordGate::Always,
    }
}

#[tokio::test]
async fn messages_chunks_pass_through_unchanged() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![
        Ok(SdkChunk::Bytes(Bytes::from_static(
            b"event: message_start\n\n",
        ))),
        Ok(SdkChunk::Text(String::from("raw text"))),
    ];
    let body = stream_reply(
        Route::Messages,
        source(chunks),
        stream_recorder(endpoint, None),
    );
    assert_eq!(drained_text(body).await, "event: message_start\n\nraw text");
}

#[tokio::test]
async fn a_chat_text_chunk_is_framed_and_followed_by_the_trailer() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(SdkChunk::Text(String::from("hello")))];
    let body = stream_reply(Route::Chat, source(chunks), stream_recorder(endpoint, None));
    assert_eq!(
        drained_text(body).await,
        "data: \"hello\"\n\ndata: [DONE]\n\n"
    );
}

#[tokio::test]
async fn a_chat_json_chunk_is_framed_without_an_event_line() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(SdkChunk::Json(object(r#"{"id":"chunk"}"#)))];
    let body = stream_reply(Route::Chat, source(chunks), stream_recorder(endpoint, None));
    assert_eq!(
        drained_text(body).await,
        "data: {\"id\":\"chunk\"}\n\ndata: [DONE]\n\n"
    );
}

#[tokio::test]
async fn a_responses_json_chunk_uses_its_type_as_the_event_line() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(SdkChunk::Json(object(
        r#"{"type":"response.output_text.delta","delta":"hi"}"#,
    )))];
    let body = stream_reply(
        Route::Responses,
        source(chunks),
        stream_recorder(endpoint, None),
    );
    assert_eq!(
        drained_text(body).await,
        "event: response.output_text.delta\ndata: {\"delta\":\"hi\",\"type\":\"response.output_text.delta\"}\n\n"
    );
}

#[tokio::test]
async fn a_finished_chat_stream_records_tokens_and_computed_cost() {
    let recorder = Arc::new(TokenPrices::new(dec("0.001")));
    let endpoint = endpoint_with(sdk_setup(), Arc::clone(&recorder));
    let chunks = vec![Ok(usage_chunk())];
    let body = stream_reply(
        Route::Chat,
        source(chunks),
        stream_recorder(Arc::clone(&endpoint), Some(String::from(ENDPOINT_MODEL))),
    );
    let output = drained_text(body).await;
    assert!(output.ends_with("data: [DONE]\n\n"));
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 5);
    assert_eq!(usage.output_tokens, 6);
    assert_eq!(usage.calls, 1);
    assert_eq!(endpoint.cost(), dec("0.011"));
    assert_eq!(recorder.models(), vec![String::from(ENDPOINT_MODEL)]);
}

#[tokio::test]
async fn a_stream_without_a_model_records_zero_cost() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(usage_chunk())];
    let body = stream_reply(
        Route::Chat,
        source(chunks),
        stream_recorder(Arc::clone(&endpoint), None),
    );
    drained_text(body).await;
    assert_eq!(endpoint.cost(), dec("0"));
    assert_eq!(endpoint.usage().calls, 1);
}

#[tokio::test]
async fn an_sdk_error_mid_stream_yields_one_sanitized_event_and_no_trailer() {
    let mut setup = sdk_setup();
    setup.api_key = Some(SecretString::from(SDK_KEY.to_owned()));
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let token = token_text(&endpoint);
    let message = format!("{SDK_KEY} and {token} exploded");
    let chunks = vec![Ok(usage_chunk()), Err(sdk_error("APIError", &message))];
    let body = stream_reply(
        Route::Chat,
        source(chunks),
        stream_recorder(Arc::clone(&endpoint), None),
    );
    let output = drained_text(body).await;
    assert_eq!(output.matches("event: error").count(), 1);
    assert!(!output.contains("[DONE]"));
    assert!(output.contains(r#""type":"APIError""#));
    assert_eq!(output.matches("***").count(), 2);
    assert!(!output.contains(SDK_KEY));
    assert!(!output.contains(token.as_str()));
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 5);
    assert_eq!(usage.output_tokens, 6);
    assert_eq!(usage.calls, 1);
}

#[tokio::test]
async fn a_dropped_stream_records_what_it_saw() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![Ok(usage_chunk()), Ok(SdkChunk::Text(String::from("later")))];
    let body = stream_reply(
        Route::Chat,
        source(chunks),
        stream_recorder(Arc::clone(&endpoint), None),
    );
    let mut stream = body;
    let first = stream.next().await.unwrap().unwrap();
    assert!(!first.is_empty());
    drop(stream);
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 5);
    assert_eq!(usage.output_tokens, 6);
    assert_eq!(usage.calls, 1);
}

#[tokio::test]
async fn an_unencodable_chunk_yields_a_type_error_event_and_stops() {
    let endpoint = endpoint_with(sdk_setup(), fixed_prices("0.001"));
    let chunks = vec![
        Ok(SdkChunk::Bytes(Bytes::from_static(b"raw"))),
        Ok(SdkChunk::Text(String::from("after"))),
    ];
    let body = stream_reply(
        Route::Chat,
        source(chunks),
        stream_recorder(Arc::clone(&endpoint), None),
    );
    let output = drained_text(body).await;
    assert!(output.starts_with("event: error\ndata: "));
    assert!(output.contains(r#""type":"TypeError""#));
    assert!(!output.contains("after"));
    assert!(!output.contains("[DONE]"));
    assert_eq!(endpoint.usage().calls, 1);
}
