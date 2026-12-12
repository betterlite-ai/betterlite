use super::failure::Failure;
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_openai::chat_choices::{
    stream::chunk_parser,
    wire::{StreamDelta, StreamReply},
};
use betterlite_streaming::stream_chunk_shaping::records::{GenericChunk, JsonValue, Usage};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Frame<Delta, Tokens> {
    id: Option<String>,
    model: Option<String>,
    choices: [Choice<Delta>; 1],
    usage: Option<Tokens>,
}

#[derive(Serialize)]
struct Choice<Delta> {
    delta: Delta,
    index: i64,
    finish_reason: Option<String>,
}

#[derive(Serialize)]
pub(super) struct TextDelta {
    content: String,
    tool_calls: Option<[JsonValue; 1]>,
}

impl From<ConverseChunk> for Frame<ConverseDelta, ConverseUsage> {
    fn from(chunk: ConverseChunk) -> Self {
        Self {
            id: Some(chunk.id),
            model: Some(chunk.model),
            choices: [Choice {
                delta: chunk.delta,
                index: chunk.index,
                finish_reason: chunk.finish_reason,
            }],
            usage: chunk.usage,
        }
    }
}

impl From<GenericChunk> for Frame<TextDelta, Usage> {
    fn from(chunk: GenericChunk) -> Self {
        Self {
            id: None,
            model: None,
            choices: [Choice {
                delta: TextDelta {
                    content: chunk.text,
                    tool_calls: chunk.tool_use.map(|tool| [tool]),
                },
                index: chunk.index.unwrap_or_default(),
                finish_reason: chunk.is_finished.then_some(chunk.finish_reason),
            }],
            usage: chunk.usage,
        }
    }
}

pub(super) fn stop(model: String, clock: DecoderClock) -> Result<StreamReply, Failure> {
    let frame = Frame::<_, Usage> {
        id: None,
        model: Some(model),
        choices: [Choice {
            delta: StreamDelta::default(),
            index: 0,
            finish_reason: Some(String::from("stop")),
        }],
        usage: None,
    };
    let raw = serde_json::to_value(frame).map_err(Failure::Encode)?;
    chunk_parser(&raw, clock.next_id, clock.now).map_err(Failure::Chunk)
}
