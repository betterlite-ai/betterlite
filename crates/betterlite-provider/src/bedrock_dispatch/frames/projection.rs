use super::{DONE, encode, events, failure::Failure, usage::UsageRecord};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::proxy::{limits::TransportLimits, stream::BodyStream};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat_choices::{
    stream::{chunk_parser, rename_reasoning},
    wire::{StreamDelta, StreamReply},
};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::Shape;
use betterlite_streaming::provider_chunk_decode::wrapper::{StreamWrapper as Reader, WrapperError};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    StreamShapeError::Repetition,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    records::{ChunkResponseObject, GenericChunk, JsonValue, StreamChunk, Usage},
    tokens::finish_reason_handler,
    usage_totals::{calculate_total_usage, record_usage_only_chunk},
};
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::stream_usage_assembly::wire::Usage as Totals;
use betterlite_streaming::streamed_response_assembly::records::Chunk as Record;
use futures_util::{Stream, TryStreamExt as _};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Number, from_slice, from_value, to_value, to_vec};
use std::{io, sync::Arc};

use crate::openai_dispatch::Options;
use crate::stream_frames::{ReportedUsage, StreamUsageState as State, UsageEvent as Event, reader};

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
    let emit = reply.choices.iter().any(|row| row.finish_reason.is_some())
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
    let previous = earlier.map(reported).unwrap_or_default();
    let incoming = chunk.usage.as_ref().map(reported).unwrap_or_default();
    let counts = absorb_usage_counts(previous, incoming);
    record_usage_only_chunk(shaper, chunk);
    let mut total = calculate_total_usage(&shaper.chunks);
    total.prompt_tokens = counts.prompt.unwrap_or(total.prompt_tokens);
    total.completion_tokens = counts.completion.unwrap_or(total.completion_tokens);
    total.total_tokens = total.prompt_tokens.saturating_add(total.completion_tokens);
    let writes = (CACHE_CREATION, counts.cache_creation);
    for (name, count) in [writes, (CACHE_READ, counts.cache_read)] {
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
pub(super) fn usage(chunk: StreamChunk, shaper: &mut ChunkShaper, clock: DecoderClock) -> Reply {
    let raw = to_value(chunk).map_err(Failure::Encode)?;
    let mut reply = chunk_parser(&raw, clock.next_id, clock.now)?;
    apply_identity(&mut reply, shaper);
    Ok(reply)
}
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
        UsageMode::Typed => typed_frame(event, model, include, &mut State::default()),
        UsageMode::Grafted => project(event, model, include, UsageRecord::fill_completion_details),
    }
}
pub fn typed_frame(event: &[u8], model: &str, include: bool, state: &mut State) -> Projection {
    state.observe(&from_slice(event)?);
    project::<Totals, _>(event, model, include, |usage| state.apply(usage))
}
fn shape(row: &mut Event, feed: &mut Reader, out: &mut Vec<Record>) -> Result<bool, WrapperError> {
    for choice in &mut row.choices {
        if choice.delta.reasoning_content.is_none() {
            rename_reasoning(&mut choice.delta);
        }
    }
    let bytes = to_vec(row)?;
    let index = feed.shaper.chunks.len();
    let visible = feed.push(&ProviderChunk::Json(from_slice(&bytes)?))?;
    let history = &mut feed.shaper.chunks;
    if feed.decode.options.send_stream_usage {
        let mut record: Record = from_slice(&bytes)?;
        let extras = history.get(index).map(|item| &item.extra);
        let tier = extras.and_then(|fields| fields.get("service_tier"));
        record.service_tier = tier.and_then(|value| value.as_str().map(str::to_owned));
        out.push(record);
    }
    history.drain(..history.len().saturating_sub(2));
    row.usage = None;
    if let Some(chunk) = &visible {
        row.choices = from_slice(&to_vec(&chunk.choices)?)?;
    }
    Ok(visible.is_some())
}

// Only the upstream reader sees both a provider's final report and the end marker.
pub fn consolidate(
    body: BodyStream,
    request: &[u8],
    runtime: Option<Arc<AnthropicRuntime>>,
) -> impl Stream<Item = io::Result<Vec<u8>>> + Send + use<> {
    let mut input = events(body).map_err(io::Error::other);
    let mut options = from_slice::<Options>(request).unwrap_or_default();
    async_stream::try_stream! {
        let mut stream = reader("openai", options.model.clone(), options.stream_options.take());
        let (mut chunks, mut cost, mut summary) = (Vec::new(), None, None);
        let mut remaining = TransportLimits::DEFAULT.body_bytes;
        while let Some(bytes) = input.try_next().await? {
            let mut row: Event = from_slice(&bytes)?;
            if row.error.is_some() {
                yield encode(&row).map_err(io::Error::other)?;
                return;
            }
            if stream.decode.options.send_stream_usage {
                remaining = remaining.checked_sub(bytes.len().max(size_of::<Record>()))
                    .ok_or_else(|| io::Error::other("chat stream exceeds the response limit"))?;
                if let Some(usage) = &mut row.usage {
                    if usage.tokens.prompt_tokens > 0 { options.messages = None; }
                    cost = usage.cost.take().or(cost);
                }
            }
            match shape(&mut row, &mut stream, &mut chunks) {
                Ok(true) => yield encode(&row).map_err(io::Error::other)?,
                Ok(false) => {}
                Err(WrapperError::Chunk(Shape { source: Repetition { .. } })) => {
                    // The proxy classifies OpenAI errors by message and hides the repeated content.
                    let error = ErrorObject {
                        message: String::from("The server had an error processing your request."),
                        error_type: WireField::Text(String::from("internal_server_error")),
                        param: WireField::Null,
                        code: WireField::Text(String::from("500")),
                    };
                    yield encode(&ErrorResponse { error }).map_err(io::Error::other)?;
                    return;
                }
                Err(error) => Err(io::Error::other(error))?,
            }
            summary = Some(row);
        }
        if let Some(mut last) = summary {
            if !stream.shaper.progress.sent_last_chunk {
                last.choices = from_slice(&to_vec(&finish_reason_handler(&mut stream.shaper).choices)?)?;
                last.service_tier = None;
                yield encode(&last).map_err(io::Error::other)?;
            }
            if stream.decode.options.send_stream_usage {
                last.choices.clear();
                last.summarize(options, &mut chunks, cost, runtime.as_deref()).await?;
                yield encode(&last).map_err(io::Error::other)?;
            }
        }
        yield DONE.to_vec();
    }
}

fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
}
fn project<Tokens: DeserializeOwned + Serialize, Fill: FnOnce(&mut Tokens)>(
    event: &[u8],
    model: &str,
    include_usage: bool,
    fill: Fill,
) -> Projection {
    let mut body: JsonObject = from_slice(event)?;
    let usage = body.shift_remove("usage").filter(|_| include_usage);
    let mut extensions = Vec::new();
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for delta in choices.iter_mut().filter_map(delta_fields) {
            extensions.push(delta.shift_remove("provider_specific_fields"));
            delta.retain(|name, _| TYPED_DELTA_KEYS.contains(&name.as_str()));
        }
    }
    let Some(chunk) = Chunk::parse(&to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    let mut reply: JsonObject = from_slice(&to_vec(&chunk)?)?;
    if let Some(Json::List(choices)) = reply.get_mut("choices") {
        for (choice, extra) in choices.iter_mut().zip(extensions) {
            if let (Some(delta), Some(fields @ Json::Object(_))) = (delta_fields(choice), extra) {
                delta.insert(String::from("provider_specific_fields"), fields);
            }
        }
    }
    if let Some(raw @ Json::Object(_)) = usage {
        let mut parsed: ReportedUsage<Tokens> = from_slice(&to_vec(&raw)?)?;
        fill(&mut parsed.tokens);
        let projected = from_value(without_nulls(to_value(parsed)?))?;
        reply.insert(String::from("usage"), projected);
    }
    Ok(Some(Json::Object(reply)))
}
