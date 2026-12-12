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

impl<Delta, Tokens> Frame<Delta, Tokens> {
    const fn new(
        id: Option<String>,
        model: Option<String>,
        choice: Choice<Delta>,
        usage: Option<Tokens>,
    ) -> Self {
        Self {
            id,
            model,
            choices: [choice],
            usage,
        }
    }
}

impl From<ConverseChunk> for Frame<ConverseDelta, ConverseUsage> {
    fn from(chunk: ConverseChunk) -> Self {
        let choice = Choice {
            delta: chunk.delta,
            index: chunk.index,
            finish_reason: chunk.finish_reason,
        };
        Self::new(Some(chunk.id), Some(chunk.model), choice, chunk.usage)
    }
}

impl From<GenericChunk> for Frame<TextDelta, Usage> {
    fn from(chunk: GenericChunk) -> Self {
        let delta = TextDelta {
            content: chunk.text,
            tool_calls: chunk.tool_use.map(|tool| [tool]),
        };
        let index = chunk.index.unwrap_or_default();
        let finish_reason = chunk.is_finished.then_some(chunk.finish_reason);
        Self::new(
            None,
            None,
            Choice {
                delta,
                index,
                finish_reason,
            },
            chunk.usage,
        )
    }
}

pub(super) fn stop(model: String, clock: DecoderClock) -> Result<StreamReply, Failure> {
    let choice = Choice {
        delta: StreamDelta::default(),
        index: 0,
        finish_reason: Some(String::from("stop")),
    };
    let frame = Frame::<_, Usage>::new(None, Some(model), choice, None);
    let raw = serde_json::to_value(frame).map_err(Failure::Encode)?;
    chunk_parser(&raw, clock.next_id, clock.now).map_err(Failure::Chunk)
}
