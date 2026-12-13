use super::failure::Failure;
use betterlite_bedrock::{
    converse_events::response::{ConverseChunk, ConverseDelta},
    converse_usage::Usage as ConverseUsage,
    invoke_events::DecoderClock,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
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
use serde::Serialize;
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
        // Keep only the running summary, including details omitted from later cumulative counters.
        record_usage_only_chunk(shaper, chunk);
        let total = calculate_total_usage(&shaper.chunks);
        shaper.chunks.truncate(1);
        if let Some(summary) = shaper.chunks.first_mut() {
            summary.usage = Some(total);
        }
    }
    Ok(emit)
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

fn projected(
    event: &[u8],
    model: &str,
    include_usage: bool,
) -> Result<Option<JsonObject>, ChunkError> {
    let mut body: JsonObject = serde_json::from_slice(event)?;
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for choice in choices {
            let Json::Object(fields) = choice else {
                continue;
            };
            if let Some(Json::Object(delta)) = fields.get_mut("delta") {
                delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
            }
        }
    }
    let Some(chunk) = Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(&serde_json::to_vec(&chunk)?)?))
}

// One relayed event as the chunk the client parses.
#[must_use]
pub fn relayed(event: &[u8], model: &str, include_usage: bool) -> Result<Option<Json>, ChunkError> {
    Ok(projected(event, model, include_usage)?.map(Json::Object))
}

// Bedrock's usage carries details the typed reader rejects, so it is kept aside and grafted back after the parse.
#[must_use]
pub fn bedrock_frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
) -> Result<Option<Json>, ChunkError> {
    let mut body: JsonObject = serde_json::from_slice(event)?;
    let usage = body.shift_remove("usage");
    let Some(mut frame) = projected(&serde_json::to_vec(&body)?, model, include_usage)? else {
        return Ok(None);
    };
    if include_usage && let Some(Json::Object(mut fields)) = usage {
        fill_completion_details(&mut fields);
        frame.insert(String::from("usage"), Json::Object(fields));
    }
    Ok(Some(Json::Object(frame)))
}

// The typed chunk reader adds the two completion counters a Bedrock usage object can leave out.
fn fill_completion_details(fields: &mut JsonObject) {
    let Some(Json::Number(tokens)) = fields.get("completion_tokens") else {
        return;
    };
    if matches!(
        fields.get("completion_tokens_details"),
        None | Some(Json::Null)
    ) {
        let text_tokens = tokens.as_u64().unwrap_or_default();
        let details = JsonObject::from([
            (
                String::from("reasoning_tokens"),
                Json::Number(Number::from(0_u8)),
            ),
            (
                String::from("text_tokens"),
                Json::Number(Number::from(text_tokens)),
            ),
        ]);
        fields.insert(
            String::from("completion_tokens_details"),
            Json::Object(details),
        );
    }
}
