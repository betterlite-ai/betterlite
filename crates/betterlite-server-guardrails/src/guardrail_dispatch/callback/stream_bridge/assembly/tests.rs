#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::presidio_response::wire::{ChatModelResponse, Content};
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly as _;
use serde_json::value::RawValue;

use super::GuardStreamAssembly;
use super::records::{AssemblyFailure, converted_chunks};
use crate::guardrail_dispatch::tests::test_ports::stream_parts;

fn assembly() -> GuardStreamAssembly {
    GuardStreamAssembly {
        parts: stream_parts(),
        now: 1_700_000_000,
    }
}

fn raw(text: &str) -> Box<RawValue> {
    RawValue::from_string(text.to_owned()).unwrap()
}

fn frame(kind: &str, data: &str) -> Vec<u8> {
    format!("event: {kind}\ndata: {data}\n\n").into_bytes()
}

fn anthropic_frames(parts: &[&str]) -> Vec<Vec<u8>> {
    let mut frames = vec![
        frame(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#,
        ),
        frame(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
    ];
    for part in parts {
        let quoted = serde_json::to_string(part).unwrap();
        let data = format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{quoted}}}}}"#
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

fn joined_frames(frames: &[Vec<u8>]) -> String {
    let mut joined = String::new();
    for frame in frames {
        joined.push_str(&String::from_utf8(frame.clone()).unwrap());
    }
    joined
}

fn chat_chunks() -> Vec<Box<RawValue>> {
    vec![
        raw(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "},"finish_reason":null}]}"#,
        ),
        raw(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{"content":"Alice"},"finish_reason":null}]}"#,
        ),
        raw(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-test","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
        ),
    ]
}

#[test]
fn assembly_is_anthropic_sse_stream_recognizes_anthropic_frames() {
    let assembler = assembly();
    let stream = joined_frames(&anthropic_frames(&["Hello"]));
    assert!(assembler.is_anthropic_sse_stream(stream.as_bytes()));
    assert!(!assembler.is_anthropic_sse_stream(
        b"data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\"}\n\n"
    ));
    assert!(!assembler.is_anthropic_sse_stream(b"plain bytes"));
}

#[tokio::test]
async fn assembly_stream_chunk_builder_assembles_chat_chunks() {
    let messages = raw(r#"[{"role":"user","content":"hi"}]"#);
    let built = assembly()
        .stream_chunk_builder(&chat_chunks(), Some(messages.as_ref()))
        .await
        .unwrap()
        .expect("a chat response");
    let choices = built.choices.as_deref().expect("choices");
    assert_eq!(choices.len(), 1);
    let choice = choices.first().expect("one choice");
    let message = choice.message.as_ref().expect("message");
    let Some(Content::Text(text)) = message.content.as_ref() else {
        panic!("expected text content");
    };
    assert_eq!(text, "Hello Alice");
    assert_eq!(
        built.extra.get("id").map(|raw| raw.get()),
        Some("\"chatcmpl-1\"")
    );
    assert_eq!(
        built.extra.get("model").map(|raw| raw.get()),
        Some("\"gpt-test\"")
    );
    let usage = built.extra.get("usage").map_or("", |raw| raw.get());
    assert!(usage.contains("\"total_tokens\""));
}

#[tokio::test]
async fn assembly_stream_chunk_builder_counts_request_messages_for_prompt() {
    let chunks = vec![
        raw(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "},"finish_reason":null}]}"#,
        ),
        raw(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Alice"},"finish_reason":"stop"}]}"#,
        ),
    ];
    let messages = raw(r#"[{"role":"user","content":"hello"}]"#);
    let built = assembly()
        .stream_chunk_builder(&chunks, Some(messages.as_ref()))
        .await
        .unwrap()
        .expect("a chat response");
    let usage: JsonValue =
        serde_json::from_str(built.extra.get("usage").expect("usage").get()).unwrap();
    assert_eq!(
        usage.get("prompt_tokens").and_then(JsonValue::as_i64),
        Some(8)
    );
}

#[tokio::test]
async fn assembly_stream_chunk_builder_handles_empty_text_and_bad_input() {
    let assembler = assembly();
    assert!(
        assembler
            .stream_chunk_builder(&[], None)
            .await
            .unwrap()
            .is_none()
    );
    let text = vec![raw(
        r#"{"id":"chatcmpl-text","object":"text_completion","created":1700000000,"model":"gpt-test","choices":[{"index":0,"text":"Hello"}]}"#,
    )];
    assert!(
        assembler
            .stream_chunk_builder(&text, None)
            .await
            .unwrap()
            .is_none()
    );
    let chunks = chat_chunks();
    let bad_input = [raw("\"not a chunk\"")];
    let bad_chunk = assembler.stream_chunk_builder(&bad_input, None).await;
    assert!(matches!(bad_chunk, Err(AssemblyFailure::Chunk { .. })));
    let bad_messages = raw("42");
    let wrong_messages = assembler
        .stream_chunk_builder(&chunks, Some(bad_messages.as_ref()))
        .await;
    assert!(matches!(
        wrong_messages,
        Err(AssemblyFailure::Messages { .. })
    ));
    let null_messages = raw("null");
    let built = assembler
        .stream_chunk_builder(&chunks, Some(null_messages.as_ref()))
        .await
        .unwrap();
    assert!(built.is_some());
}

fn complete_response() -> ChatModelResponse {
    serde_json::from_str(
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"gpt-test","choices":[{"index":0,"message":{"role":"assistant","content":"Hello Alice"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    )
    .unwrap()
}

fn converted_fields(assembler: &GuardStreamAssembly) -> (JsonValue, JsonValue) {
    let response = complete_response();
    let chunk = assembler.convert_to_streaming(&response).unwrap();
    let parsed: JsonValue = serde_json::from_str(chunk.get()).unwrap();
    let JsonValue::Object(fields) = parsed else {
        panic!("expected a chunk object");
    };
    let Some(JsonValue::Array(choices)) = fields.get("choices") else {
        panic!("expected choices");
    };
    let Some(JsonValue::Object(choice)) = choices.first() else {
        panic!("expected a choice object");
    };
    let delta = choice.get("delta").cloned().expect("delta");
    (JsonValue::Object(fields), delta)
}

#[test]
fn assembly_convert_to_streaming_reconstructs_chunk() {
    let (chunk, _delta) = converted_fields(&assembly());
    assert_eq!(
        chunk.get("object"),
        Some(&JsonValue::String("chat.completion.chunk".to_owned()))
    );
    assert_eq!(
        chunk.get("id"),
        Some(&JsonValue::String("chatcmpl-1".to_owned()))
    );
    assert_eq!(
        chunk.get("model"),
        Some(&JsonValue::String("gpt-test".to_owned()))
    );
    assert_eq!(
        chunk.get("created").and_then(JsonValue::as_i64),
        Some(1_700_000_000_i64)
    );
    let Some(JsonValue::Array(choices)) = chunk.get("choices") else {
        panic!("expected choices");
    };
    let Some(JsonValue::Object(choice)) = choices.first() else {
        panic!("expected a choice object");
    };
    assert_eq!(
        choice.get("finish_reason"),
        Some(&JsonValue::String("stop".to_owned()))
    );
    assert_eq!(choice.get("index").and_then(JsonValue::as_u64), Some(0));
}

#[test]
fn assembly_convert_to_streaming_keeps_message_fields_in_delta() {
    let (_chunk, delta) = converted_fields(&assembly());
    let JsonValue::Object(fields) = delta else {
        panic!("expected a delta object");
    };
    assert_eq!(
        fields.get("role"),
        Some(&JsonValue::String("assistant".to_owned()))
    );
    assert_eq!(
        fields.get("content"),
        Some(&JsonValue::String("Hello Alice".to_owned()))
    );
}

#[tokio::test]
async fn assembly_assemble_anthropic_sse_stream_restores_identity() {
    let assembler = assembly();
    let stream = assembler
        .assemble_anthropic_sse_stream(&anthropic_frames(&["Hello ", "Alice"]))
        .await
        .expect("assembled stream");
    assert_eq!(
        stream.extra.get("id").map(|raw| raw.get()),
        Some("\"msg_1\"")
    );
    assert_eq!(
        stream.extra.get("model").map(|raw| raw.get()),
        Some("\"claude-test\"")
    );
    let choices = stream.choices.as_deref().expect("choices");
    let choice = choices.first().expect("one choice");
    let message = choice.message.as_ref().expect("message");
    let Some(Content::Text(text)) = message.content.as_ref() else {
        panic!("expected text content");
    };
    assert_eq!(text, "Hello Alice");
    assert!(assembler.assemble_anthropic_sse_stream(&[]).await.is_none());
    let openai = b"data: {\"id\":\"chatcmpl-1\"}\n\n".to_vec();
    assert!(
        assembler
            .assemble_anthropic_sse_stream(&[openai])
            .await
            .is_none()
    );
}

#[tokio::test]
async fn assembly_model_response_text_reads_message_content() {
    let assembler = assembly();
    let response: ChatModelResponse = serde_json::from_str(
        r#"{"id":"chatcmpl-1","model":"gpt-test","choices":[{"message":{"content":"Hello "}},{"message":{"content":"Alice"}}]}"#,
    )
    .unwrap();
    assert_eq!(assembler.model_response_text(&response), "Hello Alice");
    let empty: ChatModelResponse =
        serde_json::from_str(r#"{"id":"chatcmpl-2","model":"gpt-test","choices":[]}"#).unwrap();
    assert_eq!(assembler.model_response_text(&empty), "");
    let missing_id: ChatModelResponse = serde_json::from_str(r#"{"choices":[]}"#).unwrap();
    assert_eq!(assembler.model_response_text(&missing_id), "");
}

#[tokio::test]
async fn assembly_anthropic_sse_chunks_replays_frames() {
    let assembler = assembly();
    let response: ChatModelResponse = serde_json::from_str(
        r#"{"id":"chatcmpl-1","model":"gpt-test","choices":[{"message":{"content":"Hello Alice"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
    )
    .unwrap();
    let frames = assembler.anthropic_sse_chunks(&response).unwrap();
    assert_eq!(frames.len(), 6);
    let text = joined_frames(&frames);
    assert!(text.contains("event: message_start"));
    assert!(text.contains("Hello Alice"));
    assert!(text.contains("event: message_stop"));
    let bad_tools: ChatModelResponse = serde_json::from_str(
        r#"{"id":"x","choices":[{"message":{"tool_calls":[{"id":"t","function":{"name":"f","arguments":"[1]"}}]}}]}"#,
    )
    .unwrap();
    let failed = assembler.anthropic_sse_chunks(&bad_tools);
    assert!(matches!(failed, Err(AssemblyFailure::Sse(_))));
    let no_id: ChatModelResponse = serde_json::from_str(r#"{"choices":[]}"#).unwrap();
    let record_failed = assembler.anthropic_sse_chunks(&no_id);
    assert!(matches!(record_failed, Err(AssemblyFailure::Record { .. })));
}

#[test]
fn assembly_converted_chunks_reads_events() {
    let frames = anthropic_frames(&["Hello ", "Alice"]);
    let stream = joined_frames(&frames);
    let events = parsed_sse_events(&stream);
    assert_eq!(events.len(), frames.len());
    let assembler = assembly();
    let chunks = converted_chunks(&events, assembler.parts.as_ref(), assembler.now)
        .expect("converted chunks");
    assert_eq!(chunks.len(), events.len());
    let first = chunks.first().expect("first chunk");
    assert_eq!(first.object.as_deref(), Some("chat.completion.chunk"));
    assert_eq!(first.created, Some(1_700_000_000_i64));
    assert!(
        first
            .id
            .as_deref()
            .is_some_and(|id| id.starts_with("chatcmpl-"))
    );
    assert!(converted_chunks(&[], assembler.parts.as_ref(), assembler.now).is_none());
}
