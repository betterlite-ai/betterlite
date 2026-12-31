use super::{failure::Failure, usage::UsageRecord};
use crate::openai_dispatch::{Incoming, Report};
use crate::stream_frames::{Projected, StreamUsageState};
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::chat_choices::stream::chunk_parser;
use betterlite_openai::chat_choices::wire::{StreamDelta, StreamReply};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    extras::has_special_delta_content,
    records::{ChunkResponseObject, GenericChunk, JsonValue, StreamChunk, Usage},
    usage_totals::{calculate_total_usage, record_usage_only_chunk},
};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Number;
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
            let fields = chunk.delta.provider_specific_fields.get_or_insert_default();
            fields.extend(chunk.provider_specific_fields);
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
    let emit = has_special_delta_content(&chunk)
        || reply
            .choices
            .iter()
            .any(|choice| choice.finish_reason.is_some())
        || is_chunk_non_empty(shaper, &delta, &chunk, &ChunkResponseObject::default());
    if emit {
        strip_role_from_delta(shaper, &mut chunk);
        if let Some((source, choice)) = chunk.choices.first().zip(reply.choices.first_mut()) {
            choice.delta.role.clone_from(&source.delta.role);
        }
    } else {
        reply.choices.clear();
    }
    if reply.usage.is_some() {
        record_usage_summary(shaper, chunk);
        return Ok(true);
    }
    Ok(emit)
}
const CACHE_CREATION: &str = "cache_creation_input_tokens";
const CACHE_READ: &str = "cache_read_input_tokens";
// LiteLLM's streamed usage keeps the counts and cache counters an earlier event reported, so the summary starts from them.
fn record_usage_summary(shaper: &mut ChunkShaper, chunk: StreamChunk) {
    let earlier = shaper
        .chunks
        .first()
        .and_then(|summary| summary.usage.as_ref());
    let previous = earlier.map(|usage| UsageCounts {
        prompt: Some(usage.prompt_tokens),
        completion: Some(usage.completion_tokens),
        cache_creation: usage.extra.get(CACHE_CREATION).and_then(JsonValue::as_i64),
        cache_read: usage.extra.get(CACHE_READ).and_then(JsonValue::as_i64),
    });
    let incoming = chunk.usage.as_ref().map(|usage| UsageCounts {
        prompt: Some(usage.prompt_tokens),
        completion: Some(usage.completion_tokens),
        cache_creation: usage.extra.get(CACHE_CREATION).and_then(JsonValue::as_i64),
        cache_read: usage.extra.get(CACHE_READ).and_then(JsonValue::as_i64),
    });
    let counts = absorb_usage_counts(previous.unwrap_or_default(), incoming.unwrap_or_default());
    record_usage_only_chunk(shaper, chunk);
    let mut total = calculate_total_usage(&shaper.chunks);
    total.prompt_tokens = counts.prompt.unwrap_or(total.prompt_tokens);
    total.completion_tokens = counts.completion.unwrap_or(total.completion_tokens);
    total.total_tokens = total.prompt_tokens.saturating_add(total.completion_tokens);
    if let Some(count) = counts.cache_creation {
        total.extra.insert(
            String::from(CACHE_CREATION),
            JsonValue::Number(Number::from(count)),
        );
    }
    if let Some(count) = counts.cache_read {
        total.extra.insert(
            String::from(CACHE_READ),
            JsonValue::Number(Number::from(count)),
        );
    }
    shaper.chunks.truncate(1);
    if let Some(summary) = shaper.chunks.first_mut() {
        summary.usage = Some(total);
    }
}
pub(super) fn usage(
    chunk: StreamChunk,
    shaper: &mut ChunkShaper,
    clock: DecoderClock,
) -> Result<StreamReply, Failure> {
    let raw = serde_json::to_value(chunk).map_err(Failure::Encode)?;
    let mut reply = chunk_parser(&raw, clock.next_id, clock.now)?;
    reply.service_tier = None;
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
        let report = Report { body, usage };
        return Ok(Some(serde_json::from_slice(&serde_json::to_vec(&report)?)?));
    }
    Ok(Some(Json::Object(body)))
}

fn extensions_of(delta: &mut JsonObject) -> JsonObject {
    let extracted = delta.extract_if(.., |key, value| {
        matches!(
            key.as_str(),
            "provider_specific_fields" | "annotations" | "images" | "audio" | "reasoning_items"
        ) && !matches!(value, Json::Null)
    });
    extracted.collect()
}
pub(crate) fn parse_body(
    mut body: JsonObject,
    model: &str,
    include_usage: bool,
) -> Result<Option<Projected>, ChunkError> {
    let mut extensions = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for delta in choices.iter_mut().filter_map(delta_fields) {
            extensions.push(extensions_of(delta));
            delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
        }
    }
    let Some(chunk) = Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    Ok(Some(Projected { chunk, extensions }))
}
pub(crate) fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
}
