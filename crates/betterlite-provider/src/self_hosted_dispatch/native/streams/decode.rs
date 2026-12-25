use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::{
    GenericChunk, JsonObject, JsonValue, StreamChoice, StreamChunk, StreamDelta, Usage,
};
use serde_json::Number;

use crate::ollama_chat::stream::chunk::{
    DeltaToolCall, OllamaStreamChunk, StreamChoice as OllamaChoice, StreamDelta as ChatDelta,
};
use crate::ollama_chat::usage::Usage as ChatUsage;
use crate::ollama_generate::stream::{GenerateDoneChunk, GenerateStreamChunk};
use crate::triton::stream::StreamChunk as TritonStreamChunk;

use super::StreamError;

// Either stream member's chunk, whose fields both write the same OpenAI chunk.
pub(super) enum WireChunk {
    Generated(GenerateStreamChunk),
    Chat(OllamaStreamChunk),
}

pub(super) fn chunk_json(chunk: WireChunk) -> Result<JsonValue, StreamError> {
    let converted = normalized(chunk);
    let choices = converted
        .choices
        .into_iter()
        .map(|choice| StreamChoice {
            index: i64::from(choice.index),
            delta: delta(choice.delta),
            finish_reason: choice.finish_reason,
            logprobs: None,
            extra: JsonObject::new(),
        })
        .collect();
    let response = StreamChunk {
        id: converted.id,
        object: converted.object,
        created: converted.created,
        model: converted.model,
        system_fingerprint: None,
        choices,
        usage: converted.usage.map(usage),
        provider_specific_fields: None,
        hidden_params: JsonObject::new(),
        extra: JsonObject::new(),
    };
    let wire = serde_json::to_string(&response)?;
    Ok(serde_json::from_str(&wire)?)
}

fn normalized(input: WireChunk) -> OllamaStreamChunk {
    match input {
        WireChunk::Generated(generated) => OllamaStreamChunk {
            id: generated.id,
            object: generated.object,
            created: generated.created,
            model: generated.model.unwrap_or_default(),
            choices: generated
                .choices
                .into_iter()
                .map(|choice| OllamaChoice {
                    index: choice.index,
                    delta: choice.delta,
                    finish_reason: choice.finish_reason,
                })
                .collect(),
            usage: generated.usage,
        },
        WireChunk::Chat(chat) => chat,
    }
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

// NDJSON terminal counts and Triton metadata share the generic chunk representation.
pub(super) enum NativeChunk {
    Wire(WireChunk),
    Done(GenerateDoneChunk),
    Triton(TritonStreamChunk),
}

pub(super) fn provider_chunk(chunk: NativeChunk) -> Result<ProviderChunk, StreamError> {
    let (text, is_finished, finish_reason, usage, index) = match chunk {
        NativeChunk::Wire(wire) => return Ok(ProviderChunk::Json(Box::new(chunk_json(wire)?))),
        NativeChunk::Done(done) => (
            done.text,
            done.is_finished,
            done.finish_reason,
            done.usage.map(usage),
            None,
        ),
        NativeChunk::Triton(triton) => (
            triton.text,
            triton.is_finished,
            triton.finish_reason,
            None,
            Some(triton.index),
        ),
    };
    Ok(ProviderChunk::Generic(Box::new(GenericChunk {
        text,
        tool_use: None,
        is_finished,
        finish_reason,
        usage,
        index,
        provider_specific_fields: None,
    })))
}

mod tests;
