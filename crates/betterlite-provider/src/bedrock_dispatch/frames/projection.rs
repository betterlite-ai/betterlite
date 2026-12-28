use super::failure::Failure;
use super::usage::UsageRecord;
use crate::openai_dispatch::ReportedUsage;
use crate::stream_frames::{StreamTokens, StreamUsageState};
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
    usage_totals::{calculate_total_usage, record_usage_only_chunk},
};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use serde::{Serialize, de::Error as _};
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
#[rustfmt::skip]
pub(super) fn apply_identity(reply: &mut StreamReply, shaper: &mut ChunkShaper) {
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
    if reply.usage.take().is_some() {
        record_usage_summary(shaper, chunk);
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

pub type Projection = Result<Option<Json>, ChunkError>;
pub fn frame(event: &[u8], model: &str, include_usage: bool, mode: UsageMode) -> Projection {
    let mut state = StreamUsageState::default();
    match mode {
        UsageMode::Typed => typed_frame(event, model, include_usage, &mut state),
        UsageMode::Grafted => project(event, model, include_usage, grafted_usage),
    }
}
fn grafted_usage(raw: JsonObject) -> serde_json::Result<Option<Json>> {
    let mut usage: UsageRecord = serde_json::from_slice(&serde_json::to_vec(&raw)?)?;
    usage.fill_completion_details();
    serde_json::from_value(serde_json::to_value(usage)?).map(Some)
}
pub fn typed_frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
    state: &mut StreamUsageState,
) -> Projection {
    let chunk: StreamRecord = serde_json::from_slice(event)?;
    state.observe(&chunk);
    project(event, model, include_usage, |raw| {
        if raw.is_empty() && state.cost.is_none() {
            return Err(serde_json::Error::missing_field("prompt_tokens"));
        }
        let report: ReportedUsage<StreamTokens> =
            serde_json::from_slice(&serde_json::to_vec(&raw)?)?;
        if let Some(cost) = report.cost {
            state.cost = Some(cost);
            // LiteLLM saves interim prices for the closing usage and sends just the text delta.
            if chunk.choices.into_iter().any(|choice| {
                let text = choice.delta.and_then(|delta| delta.content);
                choice.finish_reason.is_none() && text.is_some_and(|part| !part.is_empty())
            }) {
                return Ok(None);
            }
        }
        let mut usage = ChatUsage::from(report.tokens);
        state.apply(&mut usage);
        if let Some(cost) = &state.cost {
            let value = serde_json::to_value(cost)?;
            usage.passthrough.insert(String::from("cost"), value);
        }
        serde_json::from_value(serde_json::to_value(usage)?).map(Some)
    })
}

fn project<F>(event: &[u8], model: &str, include_usage: bool, project_usage: F) -> Projection
where
    F: FnOnce(JsonObject) -> serde_json::Result<Option<Json>>,
{
    let mut body: JsonObject = serde_json::from_slice(event)?;
    let usage = body.shift_remove("usage");
    let Some(mut reply) = parse_body(body, model, include_usage)? else {
        return Ok(None);
    };
    if include_usage
        && let Some(Json::Object(raw)) = usage
        && let Some(projected) = project_usage(raw)?
    {
        reply.insert(String::from("usage"), projected);
    }
    Ok(Some(Json::Object(reply)))
}

fn parse_body(
    mut body: JsonObject,
    model: &str,
    include_usage: bool,
) -> Result<Option<JsonObject>, ChunkError> {
    let mut extensions = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for delta in choices.iter_mut().filter_map(delta_fields) {
            extensions.push(delta.shift_remove("provider_specific_fields"));
            delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
        }
    }
    let Some(chunk) = Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&chunk)?)?;
    if let Some(Json::List(choices)) = reply.get_mut("choices") {
        for (delta, extension) in choices.iter_mut().filter_map(delta_fields).zip(extensions) {
            if let Some(fields @ Json::Object(_)) = extension {
                delta.insert(String::from("provider_specific_fields"), fields);
            }
        }
    }
    Ok(Some(reply))
}
fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
}
