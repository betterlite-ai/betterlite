use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use crate::provider_chunk_decode::chunk::{
    DecodeState, ProviderChunk, ProviderKind, RequestOptions,
};
use crate::provider_chunk_decode::creator::chunk_creator;
use crate::provider_chunk_decode::error::ProviderChunkError;
use crate::stream_chunk_shaping::ChunkShaper;
use crate::stream_chunk_shaping::creation::{StreamInstant, build_chunk};
use crate::stream_chunk_shaping::records::{
    ChunkArguments, JsonObject, JsonValue, StreamChoice, StreamChunk, StreamDelta, StreamOptions,
};
use crate::stream_chunk_shaping::tokens::{check_send_stream_usage, finish_reason_handler};
use crate::stream_chunk_shaping::usage_totals::calculate_total_usage;

#[derive(Debug, Error)]
pub enum WrapperError {
    #[error(transparent)]
    Chunk(#[from] ProviderChunkError),
    #[error(transparent)]
    Usage(#[from] serde_json::Error),
}

pub struct StreamSetup {
    pub model: String,
    pub stream_options: Option<StreamOptions>,
    pub merge_reasoning_in_choices: bool,
    pub is_function_call: bool,
    pub base_hidden_params: JsonObject,
    pub repeated_chunk_limit: usize,
    pub now: fn() -> StreamInstant,
    pub next_id: fn() -> Uuid,
}

#[derive(Debug, Clone, Copy)]
pub enum UsageDelivery {
    ClosingTotal,
    AsReported,
}

// Everything CustomStreamWrapper keeps between chunks, minus the bytes it reads.
pub struct StreamWrapper {
    pub shaper: ChunkShaper,
    pub decode: DecodeState,
    pub has_stream_options: bool,
    pub sent_stream_usage: bool,
    pub usage_delivery: UsageDelivery,
}

impl StreamWrapper {
    #[must_use]
    pub fn new(provider: &str, setup: StreamSetup) -> Self {
        let mut shaper = ChunkShaper::new(
            setup.model.clone(),
            Some(provider.to_owned()),
            setup.merge_reasoning_in_choices,
            setup.base_hidden_params,
        );
        shaper.now = setup.now;
        shaper.next_id = setup.next_id;
        let decode = DecodeState {
            model: setup.model,
            kind: ProviderKind::Builtin,
            received_finish_reason: None,
            intermittent_finish_reason: None,
            sent_first_chunk: false,
            complete_response: String::new(),
            completion_stream: None,
            options: RequestOptions {
                send_stream_usage: check_send_stream_usage(setup.stream_options.as_ref()),
                is_function_call: setup.is_function_call,
            },
            repeated_chunk_limit: setup.repeated_chunk_limit,
            next_id: setup.next_id,
        };
        Self {
            shaper,
            decode,
            has_stream_options: setup.stream_options.is_some(),
            sent_stream_usage: false,
            usage_delivery: UsageDelivery::ClosingTotal,
        }
    }

    pub fn push(&mut self, chunk: &ProviderChunk) -> Result<Option<StreamChunk>, WrapperError> {
        let next = self.shaper.chunks.len();
        let shaped = chunk_creator(&mut self.shaper, &mut self.decode, chunk)?;
        if matches!(self.usage_delivery, UsageDelivery::AsReported) {
            // The shaper already records usage-only updates when there is no visible delta.
            self.shaper.chunks.extend(shaped);
            let delivered = self.shaper.chunks.get(next).cloned();
            // Repetition detection only reads the last two shaped records.
            let excess = self.shaper.chunks.len().saturating_sub(2);
            drop(self.shaper.chunks.drain(..excess));
            return Ok(delivered);
        }
        let Some(transformed) = shaped else {
            return Ok(None);
        };
        self.record(transformed)
    }

    // The closing chunks: the finish reason when none went out yet, then the usage chunk when asked for.
    pub fn finish(&mut self) -> Option<Result<StreamChunk, WrapperError>> {
        if self.shaper.progress.sent_last_chunk {
            if matches!(self.usage_delivery, UsageDelivery::AsReported) {
                return None;
            }
            if self.sent_stream_usage || !self.decode.options.send_stream_usage {
                return None;
            }
            self.sent_stream_usage = true;
            let mut response = build_chunk(&mut self.shaper, ChunkArguments::default(), None);
            response.usage = Some(calculate_total_usage(&self.shaper.chunks));
            return Some(Ok(response));
        }
        self.shaper.progress.sent_last_chunk = true;
        let mut chunk = finish_reason_handler(&mut self.shaper);
        if !self.has_stream_options
            && let Err(error) = self.attach_usage(&mut chunk)
        {
            return Some(Err(error));
        }
        Some(Ok(chunk))
    }

    // The wrapper keeps every chunk for the totals and sends provider usage only in its closing chunk.
    fn record(&mut self, mut chunk: StreamChunk) -> Result<Option<StreamChunk>, WrapperError> {
        self.shaper.chunks.push(chunk.clone());
        let had_usage = chunk.usage.take().is_some();
        if had_usage && is_stripped_chunk_empty(&chunk) {
            return Ok(None);
        }
        if self.shaper.progress.sent_last_chunk && !self.has_stream_options {
            self.attach_usage(&mut chunk)?;
        }
        Ok(Some(chunk))
    }

    // The running total goes on the chunk's hidden params, where litellm's wrapper puts it.
    fn attach_usage(&self, chunk: &mut StreamChunk) -> Result<(), WrapperError> {
        let usage: JsonValue = serde_json::to_value(calculate_total_usage(&self.shaper.chunks))
            .and_then(serde_json::from_value)
            .map_err(WrapperError::Usage)?;
        chunk.hidden_params.insert("usage".to_owned(), usage);
        Ok(())
    }
}

#[derive(Serialize)]
struct TierEnvelope<'frame> {
    id: &'frame str,
    object: &'frame str,
    created: i64,
    model: &'frame str,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_fingerprint: Option<&'frame str>,
    choices: Vec<TierChoice<'frame>>,
    service_tier: &'frame str,
}

#[derive(Serialize)]
struct TierChoice<'frame> {
    index: i64,
    delta: TierDelta<'frame>,
}

#[derive(Serialize)]
struct TierDelta<'frame> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'frame str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'frame str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_specific_fields: Option<&'frame JsonObject>,
}

// Keep provider metadata nested so an "error" field cannot turn a tier update into a stream failure.
pub fn tier_envelope(
    chunk: &StreamChunk,
    tier: &str,
    projected: Option<JsonObject>,
) -> serde_json::Result<String> {
    if let Some(mut fields) = projected {
        fields.insert(
            "service_tier".to_owned(),
            JsonValue::String(tier.to_owned()),
        );
        preserve_tier_fields(chunk, &mut fields);
        return serde_json::to_string(&fields);
    }
    let choices = chunk
        .choices
        .iter()
        .map(|choice| TierChoice {
            index: choice.index,
            delta: TierDelta {
                role: choice.delta.role.as_deref(),
                content: choice.delta.content.as_deref(),
                provider_specific_fields: choice.delta.provider_specific_fields.as_ref(),
            },
        })
        .collect();
    serde_json::to_string(&TierEnvelope {
        id: &chunk.id,
        object: &chunk.object,
        created: chunk.created,
        model: &chunk.model,
        system_fingerprint: chunk.system_fingerprint.as_deref(),
        choices,
        service_tier: tier,
    })
}

fn preserve_tier_fields(chunk: &StreamChunk, projected: &mut JsonObject) {
    let Some(JsonValue::Array(choices)) = projected.get_mut("choices") else {
        return;
    };
    for (choice, original) in choices.iter_mut().zip(&chunk.choices) {
        if let JsonValue::Object(fields) = choice
            && let Some(JsonValue::Object(delta)) = fields.get_mut("delta")
            && let Some(metadata) = &original.delta.provider_specific_fields
        {
            let provider_fields = JsonValue::Object(metadata.clone());
            delta.insert("provider_specific_fields".to_owned(), provider_fields);
        }
    }
}

// is_model_response_stream_empty once the usage is stripped: a chunk with any field that still carries data goes out.
#[must_use]
pub fn is_stripped_chunk_empty(chunk: &StreamChunk) -> bool {
    if chunk
        .provider_specific_fields
        .as_ref()
        .is_some_and(|fields| !fields.is_empty())
    {
        return false;
    }
    if chunk.extra.values().any(value_is_meaningful) {
        return false;
    }
    !chunk.choices.iter().any(choice_is_meaningful)
}

fn choice_is_meaningful(choice: &StreamChoice) -> bool {
    if choice.finish_reason.is_some() || choice.logprobs.is_some() || choice.index != 0 {
        return true;
    }
    if delta_is_meaningful(&choice.delta) {
        return true;
    }
    choice.extra.values().any(value_is_meaningful)
}

fn delta_is_meaningful(delta: &StreamDelta) -> bool {
    let checks = [
        delta
            .content
            .as_deref()
            .is_some_and(|text| !text.is_empty()),
        delta.role.as_deref().is_some_and(|role| !role.is_empty()),
        delta
            .function_call
            .as_ref()
            .is_some_and(value_is_meaningful),
        delta.tool_calls.as_ref().is_some_and(value_is_meaningful),
        delta.audio.as_ref().is_some_and(value_is_meaningful),
        delta.images.as_ref().is_some_and(value_is_meaningful),
        delta.annotations.as_ref().is_some_and(value_is_meaningful),
        delta
            .reasoning_content
            .as_deref()
            .is_some_and(|text| !text.is_empty()),
        delta
            .thinking_blocks
            .as_ref()
            .is_some_and(value_is_meaningful),
        delta
            .provider_specific_fields
            .as_ref()
            .is_some_and(|fields| !fields.is_empty()),
    ];
    checks.into_iter().any(|flag| flag) || delta.extra.values().any(value_is_meaningful)
}

// _has_meaningful_content: None and the empty JSON values carry nothing, any other value does.
fn value_is_meaningful(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(_) | JsonValue::Number(_) => true,
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(fields) => !fields.is_empty(),
    }
}

mod tests;
