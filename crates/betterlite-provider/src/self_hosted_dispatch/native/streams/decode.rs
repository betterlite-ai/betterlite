use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject, JsonValue, StreamChoice, StreamChunk, StreamDelta, Usage,
};
use serde_json::Number;

use crate::ollama_chat::stream::chunk::{
    DeltaToolCall, OllamaStreamChunk, StreamDelta as ChatDelta,
};
use crate::ollama_chat::usage::Usage as ChatUsage;
use crate::ollama_generate::stream::GenerateStreamChunk;

use super::StreamError;

// Either stream member's chunk, whose fields both write the same OpenAI chunk.
pub(super) enum WireChunk {
    Generated(GenerateStreamChunk),
    Chat(OllamaStreamChunk),
}

pub(super) fn chunk_json(chunk: WireChunk) -> Result<JsonValue, StreamError> {
    let (id, object, created, model, choices, counts) = match chunk {
        WireChunk::Generated(chunk) => (
            chunk.id,
            chunk.object,
            chunk.created,
            chunk.model.unwrap_or_default(),
            chunk
                .choices
                .into_iter()
                .map(|choice| (choice.index, choice.delta, choice.finish_reason))
                .collect::<Vec<_>>(),
            chunk.usage,
        ),
        WireChunk::Chat(chunk) => (
            chunk.id,
            chunk.object,
            chunk.created,
            chunk.model,
            chunk
                .choices
                .into_iter()
                .map(|choice| (choice.index, choice.delta, choice.finish_reason))
                .collect(),
            chunk.usage,
        ),
    };
    let choices = choices
        .into_iter()
        .map(|(index, value, finish_reason)| StreamChoice {
            index: i64::from(index),
            delta: delta(value),
            finish_reason,
            logprobs: None,
            extra: JsonObject::new(),
        })
        .collect();
    let chunk = StreamChunk {
        id,
        object,
        created,
        model,
        system_fingerprint: None,
        choices,
        usage: counts.map(usage),
        provider_specific_fields: None,
        hidden_params: JsonObject::new(),
        extra: JsonObject::new(),
    };
    let wire = serde_json::to_string(&chunk)?;
    Ok(serde_json::from_str(&wire)?)
}

fn delta(value: ChatDelta) -> StreamDelta {
    StreamDelta {
        content: value.content,
        role: None,
        function_call: None,
        tool_calls: value.tool_calls.map(tool_calls),
        audio: None,
        images: None,
        annotations: None,
        reasoning_content: value.reasoning_content,
        thinking_blocks: None,
        provider_specific_fields: None,
        extra: JsonObject::new(),
    }
}

// The OpenAI delta tool-call shape LiteLLM's chunk serializes.
fn tool_calls(calls: Vec<DeltaToolCall>) -> JsonValue {
    JsonValue::Array(
        calls
            .into_iter()
            .map(|call| {
                let mut fields = JsonObject::new();
                if let Some(id) = call.id {
                    fields.insert(String::from("id"), JsonValue::String(id));
                }
                fields.insert(String::from("type"), JsonValue::String(call.kind));
                fields.insert(
                    String::from("index"),
                    JsonValue::Number(Number::from(call.index)),
                );
                let mut function = JsonObject::new();
                if let Some(name) = call.function.name {
                    function.insert(String::from("name"), JsonValue::String(name));
                }
                function.insert(
                    String::from("arguments"),
                    JsonValue::String(call.function.arguments),
                );
                fields.insert(String::from("function"), JsonValue::Object(function));
                JsonValue::Object(fields)
            })
            .collect(),
    )
}

pub(super) fn usage(value: ChatUsage) -> Usage {
    Usage {
        prompt_tokens: i64::try_from(value.prompt_tokens).unwrap_or(i64::MAX),
        completion_tokens: i64::try_from(value.completion_tokens).unwrap_or(i64::MAX),
        total_tokens: i64::try_from(value.total_tokens).unwrap_or(i64::MAX),
        cost: None,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        extra: JsonObject::new(),
    }
}
