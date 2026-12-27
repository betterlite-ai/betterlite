use super::{failure::Failure, usage::UsageRecord};
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_models::{
    cost_breakdown::CostBreakdown, decisions::Json, model_registration::JsonObject,
};
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::chat_choices::{
    stream::chunk_parser,
    wire::{StreamDelta, StreamReply},
};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    records::{ChunkResponseObject, GenericChunk, JsonValue, StreamChunk, Usage},
    usage_totals::{calculate_total_usage, record_usage_only_chunk},
};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::records::{
    Chunk as StreamRecord, Delta as ObservedDelta,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Number;

use crate::stream_frames::StreamUsageState;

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
        let delta = TextDelta {
            content: chunk.text,
            tool_calls: chunk.tool_use.map(|tool| [tool]),
        };
        Self {
            id: None,
            model: None,
            choices: [Choice {
                delta,
                index: chunk.index.unwrap_or_default(),
                finish_reason: chunk.is_finished.then_some(chunk.finish_reason),
            }],
            usage: chunk.usage,
        }
    }
}

pub(super) fn stop(model: String, clock: DecoderClock) -> Result<StreamReply, Failure> {
    let frame = Frame {
        id: None,
        model: Some(model),
        choices: [Choice {
            delta: StreamDelta::default(),
            index: 0,
            finish_reason: Some(String::from("stop")),
        }],
        usage: None::<Usage>,
    };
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
    let finishes = reply.choices.iter().any(|row| row.finish_reason.is_some());
    let emit = finishes
        || chunk.choices.first().is_some_and(|choice| {
            let response = ChunkResponseObject::default();
            is_chunk_non_empty(shaper, &choice.delta, &chunk, &response)
        });
    if emit {
        strip_role_from_delta(shaper, &mut chunk);
        if let Some((source, target)) = chunk.choices.first_mut().zip(reply.choices.first_mut()) {
            target.delta.role = source.delta.role.take();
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
    let reported = |usage: &Usage| UsageCounts {
        prompt: Some(usage.prompt_tokens),
        completion: Some(usage.completion_tokens),
        cache_creation: usage.extra.get(CACHE_CREATION).and_then(JsonValue::as_i64),
        cache_read: usage.extra.get(CACHE_READ).and_then(JsonValue::as_i64),
    };
    let earlier = shaper.chunks.first().and_then(|first| first.usage.as_ref());
    let counts = absorb_usage_counts(
        earlier.map(reported).unwrap_or_default(),
        chunk.usage.as_ref().map(reported).unwrap_or_default(),
    );
    record_usage_only_chunk(shaper, chunk);
    let mut total = calculate_total_usage(&shaper.chunks);
    total.prompt_tokens = counts.prompt.unwrap_or(total.prompt_tokens);
    total.completion_tokens = counts.completion.unwrap_or(total.completion_tokens);
    total.total_tokens = total.prompt_tokens.saturating_add(total.completion_tokens);
    for (name, count) in [
        (CACHE_CREATION, counts.cache_creation),
        (CACHE_READ, counts.cache_read),
    ] {
        if let Some(value) = count {
            let counter = JsonValue::Number(Number::from(value));
            total.extra.insert(name.to_owned(), counter);
        }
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

// The strict OpenAI delta rejects LiteLLM's provider fields, so they bypass the typed parse.
const PROVIDER_FIELDS: &str = "provider_specific_fields";
#[rustfmt::skip]
const TYPED_DELTA_KEYS: [&str; 7] = ["role", "content", "refusal", "tool_calls", "function_call", "reasoning_content", "thinking_blocks"];

// Bedrock's usage carries details the typed reader rejects, so that origin lifts it aside and grafts it back after the parse.
#[derive(Clone, Copy, Debug)]
pub enum UsageMode {
    Typed,
    Grafted,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ReportedCost {
    Text(#[serde(with = "serde_with::As::<serde_with::DisplayFromStr>")] Decimal),
    Number(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal),
    Breakdown(Box<CostBreakdown>),
}

#[derive(Deserialize, Serialize)]
struct ReportedUsage<Tokens> {
    #[serde(flatten)]
    tokens: Tokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<ReportedCost>,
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
        UsageMode::Grafted => project::<UsageRecord, _>(event, model, include_usage, |mut row| {
            row.tokens.fill_completion_details();
            Some(row)
        }),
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
    let mut deltas = observed.choices.iter().filter_map(|row| row.delta.as_ref());
    if deltas.any(|delta| delta != &ObservedDelta::default()) {
        return project::<JsonObject, _>(event, model, include_usage, |usage| {
            if let Some(cost) = usage.cost {
                state.cost = Some(cost);
            }
            None
        });
    }
    project::<ChatUsage, _>(event, model, include_usage, |mut usage| {
        state.apply(&mut usage.tokens);
        usage.cost = usage.cost.or_else(|| state.cost.take());
        Some(usage)
    })
}

fn project<Tokens, Fill>(
    event: &[u8],
    model: &str,
    include_usage: bool,
    emit_usage: Fill,
) -> Result<Option<Json>, ChunkError>
where
    Tokens: DeserializeOwned + Serialize,
    Fill: FnOnce(ReportedUsage<Tokens>) -> Option<ReportedUsage<Tokens>>,
{
    let mut body: JsonObject = serde_json::from_slice(event)?;
    let usage = body.shift_remove("usage").filter(|_| include_usage);
    let mut provider_fields = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for (position, choice) in choices.iter_mut().enumerate() {
            let Some(delta) = delta_fields(choice) else {
                continue;
            };
            let extra = delta.shift_remove_entry(PROVIDER_FIELDS);
            if let Some((name, value @ Json::Object(_))) = extra {
                provider_fields.push((position, name, value));
            }
            delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
        }
    }
    let Some(chunk) = Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&chunk)?)?;
    if let Some(Json::List(choices)) = reply.get_mut("choices") {
        for (position, name, value) in provider_fields {
            if let Some(delta) = choices.get_mut(position).and_then(delta_fields) {
                delta.insert(name, value);
            }
        }
    }
    if let Some(raw @ Json::Object(_)) = usage {
        let parsed = serde_json::from_slice(&serde_json::to_vec(&raw)?)?;
        if let Some(output) = emit_usage(parsed) {
            let projected = serde_json::from_slice(&serde_json::to_vec(&output)?)?;
            reply.insert(String::from("usage"), projected);
        }
    }
    Ok(Some(Json::Object(reply)))
}

fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    let Json::Object(fields) = choice else {
        return None;
    };
    let Json::Object(delta) = fields.get_mut("delta")? else {
        return None;
    };
    Some(delta)
}
