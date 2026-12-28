use super::usage::UsageRecord;
use super::{DONE, InputError, encode, events, failure::Failure};
use crate::stream_frames::{StreamReport, StreamUsageState};
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_http::{error::HttpError, proxy::stream::BodyStream};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat_choices::{
    stream::chunk_parser,
    wire::{StreamDelta, StreamReply},
};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_streaming::stream_chunk_shaping::records::{GenericChunk, JsonValue, Usage};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    records::{ChunkResponseObject, StreamChunk},
    usage_totals::{calculate_total_usage, record_usage_only_chunk},
};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use futures_util::{StreamExt as _, stream::BoxStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Number, from_slice, from_value, to_value, to_vec};
use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
use std::{error::Error as _, io, iter};
#[derive(Default, Serialize)]
pub(super) struct Frame<Delta, Tokens> {
    id: Option<String>,
    model: Option<String>,
    choices: [Choice<Delta>; 1],
    usage: Option<Tokens>,
}
#[derive(Default, Serialize)]
struct Choice<Delta> {
    delta: Delta,
    index: i64,
    finish_reason: Option<String>,
}
#[derive(Default, Serialize)]
pub(super) struct TextDelta {
    content: String,
    tool_calls: Option<[JsonValue; 1]>,
}
impl From<ConverseChunk> for Frame<ConverseDelta, ConverseUsage> {
    fn from(chunk: ConverseChunk) -> Self {
        let choice = Choice {
            delta: chunk.delta,
            index: chunk.index,
            finish_reason: chunk.finish_reason,
        };
        Self {
            id: Some(chunk.id),
            model: Some(chunk.model),
            choices: [choice],
            usage: chunk.usage,
        }
    }
}
impl From<GenericChunk> for Frame<TextDelta, Usage> {
    fn from(chunk: GenericChunk) -> Self {
        let mut frame = Self::default();
        let [choice] = &mut frame.choices;
        choice.delta.content = chunk.text;
        choice.delta.tool_calls = chunk.tool_use.map(|tool| [tool]);
        choice.index = chunk.index.unwrap_or_default();
        choice.finish_reason = chunk.is_finished.then_some(chunk.finish_reason);
        frame.usage = chunk.usage;
        frame
    }
}
type Reply = Result<StreamReply, Failure>;
pub(super) fn stop(model: String, clock: DecoderClock) -> Reply {
    let mut frame = Frame::<StreamDelta, Usage>::default();
    let [choice] = &mut frame.choices;
    choice.finish_reason = Some(String::from("stop"));
    frame.model = Some(model);
    let raw = to_value(frame).map_err(Failure::Encode)?;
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
        from_slice(&to_vec(reply).map_err(Failure::Encode)?).map_err(Failure::Decode)?;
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
    let counts = |usage: &Usage| UsageCounts {
        prompt: Some(usage.prompt_tokens),
        completion: Some(usage.completion_tokens),
        cache_creation: usage.extra.get(CACHE_CREATION).and_then(JsonValue::as_i64),
        cache_read: usage.extra.get(CACHE_READ).and_then(JsonValue::as_i64),
    };
    let earlier = shaper.chunks.first().and_then(|row| row.usage.as_ref());
    let previous = earlier.map(counts).unwrap_or_default();
    let incoming = chunk.usage.as_ref().map(counts).unwrap_or_default();
    let merged = absorb_usage_counts(previous, incoming);
    record_usage_only_chunk(shaper, chunk);
    let mut total = calculate_total_usage(&shaper.chunks);
    total.prompt_tokens = merged.prompt.unwrap_or(total.prompt_tokens);
    total.completion_tokens = merged.completion.unwrap_or(total.completion_tokens);
    total.total_tokens = total.prompt_tokens.saturating_add(total.completion_tokens);
    let creation = (CACHE_CREATION, merged.cache_creation);
    for (field, value) in [creation, (CACHE_READ, merged.cache_read)] {
        if let Some(count) = value {
            total
                .extra
                .insert(field.to_owned(), JsonValue::Number(Number::from(count)));
        }
    }
    shaper.chunks.truncate(1);
    if let Some(summary) = shaper.chunks.first_mut() {
        summary.usage = Some(total);
    }
}
pub(super) fn usage(chunk: StreamChunk, shaper: &mut ChunkShaper, clock: DecoderClock) -> Reply {
    let raw = to_value(chunk).map_err(Failure::Encode)?;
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

pub fn frame(event: &[u8], model: &str, include: bool, mode: UsageMode) -> Projection {
    match mode {
        UsageMode::Typed => typed_frame(event, model, include, &mut StreamUsageState::default()),
        UsageMode::Grafted => project(event, model, include, grafted_usage),
    }
}

fn grafted_usage(mut report: UsageRecord) -> serde_json::Result<Json> {
    report.fill_completion_details();
    from_value(to_value(report)?)
}

pub fn typed_frame(
    event: &[u8],
    model: &str,
    include: bool,
    state: &mut StreamUsageState,
) -> Projection {
    state.observe(&from_slice(event)?)?;
    project(event, model, include, |mut report| {
        state.apply(&mut report);
        from_value(without_nulls(to_value(report)?))
    })
}

fn project<U, Fill>(event: &[u8], model: &str, include_usage: bool, fill: Fill) -> Projection
where
    U: DeserializeOwned,
    Fill: FnOnce(U) -> serde_json::Result<Json>,
{
    let mut body: JsonObject = from_slice(event)?;
    let usage = body.shift_remove("usage");
    let mut extensions = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for delta in choices.iter_mut().filter_map(delta_fields) {
            extensions.push(delta.shift_remove("provider_specific_fields"));
            delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
        }
    }
    let Some(chunk) = Chunk::parse(&to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    let mut reply: JsonObject = from_slice(&to_vec(&chunk)?)?;
    if let Some(Json::List(choices)) = reply.get_mut("choices") {
        for (delta, extension) in choices.iter_mut().filter_map(delta_fields).zip(extensions) {
            if let Some(fields @ Json::Object(_)) = extension {
                delta.insert(String::from("provider_specific_fields"), fields);
            }
        }
    }
    if include_usage && let Some(raw @ Json::Object(_)) = usage {
        let projected = fill(from_slice(&to_vec(&raw)?)?)?;
        reply.insert(String::from("usage"), projected);
    }
    Ok(Some(Json::Object(reply)))
}
fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
}

#[derive(Deserialize, Serialize)]
struct ChatEvent {
    #[serde(default)]
    choices: Vec<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<StreamReport<Option<i64>>>,
    #[serde(flatten)]
    fields: JsonObject,
}

fn disconnected(error: &InputError) -> bool {
    let InputError::Read(HttpError::Request(request)) = error else {
        return false;
    };
    if request.is_timeout() {
        return false;
    }
    // A decoder returns its own I/O error directly. A broken HTTP body wraps the socket error.
    iter::successors(request.source(), |&cause| cause.source())
        .skip(1)
        .find_map(|source| source.downcast_ref::<io::Error>())
        .is_some_and(|failure| {
            matches!(
                failure.kind(),
                UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted
            )
        })
}

#[must_use]
pub fn consolidate(body: BodyStream) -> BoxStream<'static, io::Result<Vec<u8>>> {
    Box::pin(async_stream::stream! {
        let mut input = events(body);
        let mut finished = false;
        let mut summary = None;
        let mut totals = StreamReport::default();
        while let Some(item) = input.next().await {
            if finished && item.as_ref().is_err_and(disconnected) {
                break;
            }
            let parsed = item.map_err(io::Error::other)
                .and_then(|bytes| from_slice::<ChatEvent>(&bytes).map_err(io::Error::from));
            let mut event = match parsed {
                Ok(value) => value,
                Err(error) => { yield Err(error); return; }
            };
            if !matches!(event.fields.get("error"), None | Some(Json::Null)) {
                yield encode(&event).map_err(io::Error::other);
                return;
            }
            finished |= event.choices.iter().any(|choice| {
                matches!(choice.get("finish_reason"), Some(Json::Text(reason)) if !reason.is_empty())
            });
            let report = event.usage.take();
            if !event.choices.is_empty() || report.is_none() {
                yield encode(&event).map_err(io::Error::other);
            }
            if let Some(usage) = report {
                totals.absorb(usage);
                event.choices.clear();
                summary = Some(event);
            }
        }
        if let Some(mut last) = summary {
            last.usage = Some(totals);
            yield encode(&last).map_err(io::Error::other);
        }
        yield Ok(DONE.to_vec());
    })
}
