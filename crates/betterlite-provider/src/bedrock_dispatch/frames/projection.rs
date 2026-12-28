use super::failure::Failure;
use super::usage::UsageRecord;
use crate::stream_frames::StreamUsageState;
use crate::stream_frames::reported_usage::{Frame as ReportedFrame, Incoming, Projected};
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::chat_choices::{
    stream::chunk_parser,
    wire::{StreamDelta, StreamReply},
};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_streaming::stream_chunk_shaping::records::{GenericChunk, JsonValue, Usage};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    records::{ChunkResponseObject, StreamChunk},
    usage_totals::record_usage_only_chunk,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use serde::Serialize;
use serde::de::DeserializeOwned;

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
    fn from(mut chunk: ConverseChunk) -> Self {
        if !chunk.provider_specific_fields.is_empty() {
            chunk
                .delta
                .provider_specific_fields
                .get_or_insert_default()
                .extend(chunk.provider_specific_fields);
        }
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
#[rustfmt::skip]
pub(super) fn apply_identity(reply: &mut StreamReply, shaper: &mut ChunkShaper) {
    // A private opening report cannot set the id of the first visible choice.
    if reply.choices.is_empty() && shaper.response_id.is_none() {
        return;
    }
    let id = shaper.response_id.get_or_insert_with(|| reply.id.clone());
    reply.id.clone_from(id);
    reply.created = *shaper.created.get_or_insert(reply.created);
}
pub(super) fn visible(shaper: &mut ChunkShaper, reply: &mut StreamReply) -> Result<bool, Failure> {
    let mut chunk: StreamChunk =
        serde_json::from_slice(&serde_json::to_vec(reply).map_err(Failure::Encode)?)
            .map_err(Failure::Decode)?;
    let delta = chunk
        .choices
        .first()
        .map_or_else(Default::default, |choice| choice.delta.clone());
    let finishes = reply
        .choices
        .iter()
        .any(|choice| choice.finish_reason.is_some());
    let emit =
        finishes || is_chunk_non_empty(shaper, &delta, &chunk, &ChunkResponseObject::default());
    let opening = !shaper.progress.sent_first_chunk;
    if emit {
        strip_role_from_delta(shaper, &mut chunk);
        let role = chunk
            .choices
            .first()
            .and_then(|choice| choice.delta.role.clone());
        if let Some(choice) = reply.choices.first_mut() {
            choice.delta.role = role;
        }
    }
    if !emit && opening && delta.content.is_some() && shaper.chunks.is_empty() {
        record_usage_only_chunk(shaper, chunk);
        return Ok(false);
    }
    // A split reasoning tag stays private, but the next choice must already carry its billing input.
    let send = emit || reply.usage.is_some();
    if send && let Some(mut held) = shaper.chunks.pop().and_then(|row| row.usage) {
        if let Some(mut current) = chunk.usage {
            current.cost = current.cost.or(held.cost);
            held = current;
        }
        reply.usage = Some(serde_json::to_value(held).map_err(Failure::Encode)?);
    }
    Ok(send)
}

pub(super) fn usage(
    chunk: StreamChunk,
    shaper: &mut ChunkShaper,
    clock: DecoderClock,
) -> Result<StreamReply, Failure> {
    let raw = serde_json::to_value(chunk).map_err(Failure::Encode)?;
    let mut reply = chunk_parser(&raw, clock.next_id, clock.now)?;
    apply_identity(&mut reply, shaper);
    Ok(reply)
}

// The typed delta rejects every key outside its seven, so a provider's other ones leave the relayed chunk.
#[rustfmt::skip]
const TYPED_DELTA_KEYS: [&str; 7] = ["role", "content", "refusal", "tool_calls", "function_call", "reasoning_content", "thinking_blocks"];

// Bedrock's usage carries details the typed reader rejects, so that origin lifts it aside and grafts it back after the parse.
#[derive(Clone, Copy, Debug)]
pub enum UsageMode {
    Typed,
    Grafted,
}

pub fn frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
    mode: UsageMode,
) -> Result<Option<Json>, ChunkError> {
    let mut state = StreamUsageState::default();
    match mode {
        UsageMode::Typed => typed_frame(event, model, include_usage, &mut state),
        UsageMode::Grafted => project::<UsageRecord>(event, model, include_usage, &state),
    }
}

pub fn typed_frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
    state: &mut StreamUsageState,
) -> Result<Option<Json>, ChunkError> {
    let observed: StreamRecord = serde_json::from_slice(event)?;
    state.observe(&observed);
    project::<ChatUsage>(event, model, include_usage, state)
}

trait UsageDetails {
    fn fill_details(&mut self, state: &StreamUsageState);
}

impl UsageDetails for ChatUsage {
    fn fill_details(&mut self, state: &StreamUsageState) {
        state.apply(self);
    }
}

impl UsageDetails for UsageRecord {
    fn fill_details(&mut self, _state: &StreamUsageState) {
        self.fill_completion_details();
    }
}

fn project<U>(
    event: &[u8],
    model: &str,
    include_usage: bool,
    state: &StreamUsageState,
) -> Result<Option<Json>, ChunkError>
where
    U: DeserializeOwned + UsageDetails + Serialize,
{
    let incoming: Incoming<U> = serde_json::from_slice(event)?;
    let Some(mut projected) = parse_body(incoming.body, model, include_usage)? else {
        return Ok(None);
    };
    let body = projected.render(UsageMode::Typed)?;
    if include_usage && let Some(mut usage) = incoming.usage {
        usage.tokens.fill_details(state);
        return Ok(Some(serde_json::from_slice(&serde_json::to_vec(
            &ReportedFrame { body, usage },
        )?)?));
    }
    Ok(Some(Json::Object(body)))
}

pub(crate) fn parse_body(
    mut body: JsonObject,
    model: &str,
    include_usage: bool,
) -> Result<Option<Projected>, ChunkError> {
    let mut meaningful = false;
    let mut extensions = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for delta in choices.iter_mut().filter_map(delta_fields) {
            let kept: JsonObject = delta
                .extract_if(.., |key, value| {
                    !matches!(value, Json::Null)
                        && matches!(
                            key.as_str(),
                            "provider_specific_fields"
                                | "annotations"
                                | "images"
                                | "audio"
                                | "reasoning_items"
                        )
                })
                .collect();
            delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
            meaningful |= delta.values().chain(kept.values()).any(nonempty);
            extensions.push(kept);
        }
    }
    let Some(chunk) = Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    meaningful |= chunk.choices.iter().any(|choice| choice.logprobs.is_some());
    Ok(Some(Projected {
        chunk,
        extensions,
        meaningful,
    }))
}

fn nonempty(value: &Json) -> bool {
    match value {
        Json::Object(fields) => !fields.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Text(text) => !text.is_empty(),
        Json::Null | Json::Number(_) | Json::Bool(_) => false,
    }
}

pub(crate) fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
}
