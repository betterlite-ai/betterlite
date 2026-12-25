use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_logging::http_analytics_loggers::clock::WallClock;
use betterlite_logging::otel::content_projections::{
    RelayedChunk, StreamOutputAssembler as _, stream_output,
};
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, Utc};

use crate::app::callbacks::telemetry::stream_output::LangfuseStreamAssembler;

struct FixedClock;

impl WallClock for FixedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }
}

fn assembler() -> LangfuseStreamAssembler {
    LangfuseStreamAssembler {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        clock: Arc::new(FixedClock),
    }
}

// arbitrary_precision numbers only reach the untagged OTel value through a JSON value
fn value(text: &str) -> OtelModelValue {
    let json: Json = serde_json::from_str(text).unwrap();
    serde_json::to_value(json)
        .and_then(serde_json::from_value)
        .unwrap()
}

fn frame(kind: &str, data: &str) -> Vec<u8> {
    format!("event: {kind}\ndata: {data}\n\n").into_bytes()
}

fn anthropic_frames(opened: bool) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    if opened {
        frames.push(frame(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#,
        ));
    }
    frames.push(frame(
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    ));
    for part in ["Hello ", "Alice"] {
        let data = format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{part}"}}}}"#
        );
        frames.push(frame("content_block_delta", &data));
    }
    frames.push(frame(
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    ));
    frames.push(frame(
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}"#,
    ));
    frames.push(frame("message_stop", r#"{"type":"message_stop"}"#));
    frames
}

fn chat_chunks() -> Vec<OtelModelValue> {
    [
        r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"content":"Alice"},"finish_reason":null}]}"#,
        r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    ]
    .into_iter()
    .map(value)
    .collect()
}

fn first_message(assembled: &OtelModelValue) -> &BTreeMap<String, OtelModelValue> {
    let choices = assembled.as_object().unwrap().get("choices").unwrap();
    let choice = choices.as_array().unwrap().first().unwrap();
    choice
        .as_object()
        .unwrap()
        .get("message")
        .unwrap()
        .as_object()
        .unwrap()
}

#[test]
fn raw_anthropic_frames_assemble_into_the_assistant_message() {
    let assembled = assembler().assemble_sse(&anthropic_frames(true)).unwrap();
    let message = first_message(&assembled);
    assert_eq!(
        message.get("content").and_then(OtelModelValue::as_str),
        Some("Hello Alice")
    );
}

// LiteLLM's stream_output renders the assembled message, which Langfuse stamps on the root observation
#[test]
fn a_raw_stream_renders_its_assembled_message_as_the_root_output() {
    let chunks: Vec<RelayedChunk> = anthropic_frames(true)
        .into_iter()
        .map(RelayedChunk::Raw)
        .collect();
    let rendered = stream_output(&chunks, &BTreeMap::new(), &assembler()).unwrap();
    let output = value(&rendered);
    let message = output.as_array().unwrap().first().unwrap();
    let fields = message.as_object().unwrap();
    assert_eq!(
        fields.get("content").and_then(OtelModelValue::as_str),
        Some("Hello Alice")
    );
    assert_eq!(
        fields.get("role").and_then(OtelModelValue::as_str),
        Some("assistant")
    );
}

// assemble_anthropic_sse_stream gives None for a stream no message_start opened
#[test]
fn a_raw_stream_without_message_start_assembles_nothing() {
    assert!(assembler().assemble_sse(&anthropic_frames(false)).is_none());
}

#[test]
fn chat_chunks_assemble_with_the_request_messages() {
    let messages = [value(r#"{"role":"user","content":"hi"}"#)];
    let assembled = assembler()
        .assemble_chat(&chat_chunks(), Some(&messages))
        .unwrap();
    let message = first_message(&assembled);
    assert_eq!(
        message.get("content").and_then(OtelModelValue::as_str),
        Some("Hello Alice")
    );
    assert_eq!(
        assembled
            .as_object()
            .unwrap()
            .get("id")
            .and_then(OtelModelValue::as_str),
        Some("chatcmpl-1")
    );
}

#[test]
fn no_chat_chunks_assemble_nothing() {
    assert!(assembler().assemble_chat(&[], None).is_none());
}
