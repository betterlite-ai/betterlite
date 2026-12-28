use std::fmt::Display;
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::response_synthetic_events::chunks::payload_bytes;
use betterlite_http::{
    error::HttpError, proxy::limits::TransportLimits, proxy::stream::BodyStream,
};
use betterlite_openai::{chat::ChatRequest, text_completion_stream::chat_chunk};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, ProviderKind},
    error::ProviderChunkError,
    wrapper::{StreamSetup, StreamWrapper, WrapperError},
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, StreamChunk, StreamOptions};
use betterlite_streaming::stream_usage_assembly::{
    accumulate::{UsageCounts, absorb_usage_counts},
    wire::{CompletionTokensDetails, PromptTokensDetails},
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use serde::{Deserialize, Serialize, de::Error as _};
use serde_json::Error as JsonError;
use uuid::Uuid;

use crate::bedrock_dispatch::frames::projection::{Projection, typed_frame};
use crate::openai_dispatch::ReportedCost;

mod reasoning;
// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;
const RESPONSE_LIMIT: usize = TransportLimits::DEFAULT.body_bytes;

// What one CustomStreamWrapper loop reads beside its chunks; a custom_provider_map handler's chunks take the custom kind.
pub struct WrapperSource<'call> {
    pub provider: &'call str,
    pub kind: ProviderKind,
    pub request: &'call ChatRequest,
    pub model: &'call str,
}

pub(crate) fn frames<S, E>(chunks: S, name: &str, request: &ChatRequest, model: &str) -> BodyStream
where
    S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
    E: Display + 'static,
{
    WrapperSource {
        provider: name,
        kind: ProviderKind::Builtin,
        request,
        model,
    }
    .frames(chunks)
}

impl WrapperSource<'_> {
    fn wrapper(&self) -> StreamWrapper {
        let options = self.request.stream_options.as_ref();
        let setup = StreamSetup {
            model: self.model.to_owned(),
            stream_options: options.map(|given| StreamOptions {
                include_usage: given.include_usage == Some(true),
            }),
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: JsonObject::new(),
            repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        let mut wrapper = StreamWrapper::new(self.provider, setup);
        wrapper.decode.kind = self.kind;
        wrapper
    }

    #[must_use]
    pub fn frames<S, E>(self, chunks: S) -> BodyStream
    where
        S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
        E: Display + 'static,
    {
        let mut wrapper = self.wrapper();
        let model = self.model.to_owned();
        let provider = self.provider.to_owned();
        Box::pin(async_stream::stream! {
            let mut remaining = RESPONSE_LIMIT;
            let mut input = chunks.map_err(|error| failed(&provider, &error, "source"));
            while let Some(item) = input.next().await {
                let result = item.and_then(|chunk| push(&mut wrapper, &chunk, &mut remaining, &provider));
                let shaped = match result {
                    Ok(Continue(Some(value))) => value,
                    Ok(Continue(None)) => continue,
                    Ok(Break(())) => break,
                    Err(error) => { yield Err(error); return; }
                };
                match frame(&wrapper, &shaped, &model) {
                    Ok(Some(bytes)) => yield Ok(bytes),
                    Ok(None) => {}
                    Err(error) => { yield Err(failed(&provider, &error, "written")); return; }
                }
            }
            drop(input);
            while let Some(ended) = wrapper.finish() {
                let result = ended.and_then(|chunk| frame(&wrapper, &chunk, &model).map_err(WrapperError::Usage));
                match result {
                    Ok(Some(bytes)) => yield Ok(bytes),
                    Ok(None) => {}
                    Err(error) => { yield Err(failed(&provider, &error, "ended")); return; }
                }
            }
        })
    }
}

fn push(
    wrapper: &mut StreamWrapper,
    chunk: &ProviderChunk,
    remaining: &mut usize,
    provider: &str,
) -> Result<ControlFlow<(), Option<StreamChunk>>, HttpError> {
    let bytes = match chunk {
        ProviderChunk::Bytes(data) => data.len(),
        ProviderChunk::Text(text) => text.len(),
        ProviderChunk::Json(value) => payload_bytes(value),
        ProviderChunk::Generic(value) => payload_bytes(value),
    };
    let limit = RESPONSE_LIMIT;
    if bytes > *remaining {
        return Err(HttpError::TooLarge { limit });
    }
    let previous = wrapper.shaper.chunks.len();
    let result = wrapper.push(chunk);
    // A usage-only event can inherit a full response ID without emitting a frame.
    let added = wrapper.shaper.chunks.iter().skip(previous);
    let cost = added.fold(0_usize, |sum, entry| {
        sum.saturating_add(size_of::<StreamChunk>().max(payload_bytes(entry)))
    });
    *remaining = remaining
        .checked_sub(bytes.max(cost))
        .ok_or(HttpError::TooLarge { limit })?;
    match result {
        Ok(value) => Ok(Continue(value)),
        Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => Ok(Break(())),
        Err(error) => Err(failed(provider, &error, "shaped")),
    }
}

fn frame(
    wrapper: &StreamWrapper,
    chunk: &StreamChunk,
    model: &str,
) -> serde_json::Result<Option<Vec<u8>>> {
    let include_usage = wrapper.decode.options.send_stream_usage;
    let counted = reasoning::with_reasoning_details(chunk, &wrapper.shaper.chunks);
    let value = chat_chunk(counted.as_ref().unwrap_or(chunk), model, include_usage)?;
    let encoded = value.as_ref().map(serde_json::to_string).transpose()?;
    Ok(encoded.map(|text| format!("data: {text}\n\n").into_bytes()))
}

fn failed(provider: &str, error: &dyn Display, stage: &'static str) -> HttpError {
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    HttpError::Timeout
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct StreamReport<Count> {
    prompt_tokens: Count,
    completion_tokens: Count,
    total_tokens: Count,
    cost: Option<ReportedCost>,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    #[serde(rename = "prompt_cache_hit_tokens")]
    cache_hits: Option<i64>,
    reasoning_tokens: Option<i64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
    completion_tokens_details: Option<CompletionTokensDetails>,
}

impl StreamReport<Option<i64>> {
    pub(crate) fn absorb(&mut self, incoming: Self) {
        let reported = |row: &Self| UsageCounts {
            prompt: row.prompt_tokens,
            completion: row.completion_tokens,
            cache_creation: row.cache_creation_input_tokens,
            cache_read: row.cache_read_input_tokens,
        };
        let counts = absorb_usage_counts(reported(self), reported(&incoming));
        let prompt = counts.prompt.unwrap_or_default();
        let completion = counts.completion.unwrap_or_default();
        self.prompt_tokens = Some(prompt);
        self.completion_tokens = Some(completion);
        self.total_tokens = Some(prompt.saturating_add(completion));
        self.cache_creation_input_tokens = counts.cache_creation;
        self.cache_read_input_tokens = counts.cache_read;
        self.cache_hits = incoming.cache_hits.or(self.cache_hits);
        self.reasoning_tokens = incoming.reasoning_tokens.or(self.reasoning_tokens);
        if let Some(price) = incoming.cost {
            self.cost = Some(price);
        }
        if let Some(mut details) = incoming.prompt_tokens_details {
            let old = self.prompt_tokens_details.take();
            let earlier = old.and_then(|prior| prior.cache_creation_token_details);
            details.cache_creation_token_details = details.cache_creation_token_details.or(earlier);
            self.prompt_tokens_details = Some(details);
        }
        if let Some(details) = incoming.completion_tokens_details {
            self.completion_tokens_details = Some(details);
        }
    }
}

#[derive(Debug, Default)]
pub struct StreamUsageState {
    non_text: bool,
    reasoning: String,
}

impl StreamUsageState {
    pub fn observe(&mut self, chunk: &StreamRecord) -> serde_json::Result<()> {
        let first = chunk.choices.first().and_then(|row| row.delta.as_ref());
        let collect = first.is_some_and(|delta| delta.reasoning_content.is_some());
        for delta in chunk.choices.iter().filter_map(|row| row.delta.as_ref()) {
            self.non_text |= delta.carries_more_than_text();
            if collect && let Some(text) = delta.reasoning_content.as_deref() {
                if self.reasoning.len().saturating_add(text.len()) > RESPONSE_LIMIT {
                    return Err(JsonError::custom("streamed reasoning too large"));
                }
                self.reasoning.push_str(text);
            }
        }
        Ok(())
    }

    pub(crate) fn apply(&self, usage: &mut StreamReport<i64>) {
        let prompt = &mut usage.prompt_tokens_details;
        *prompt = prompt.take().map(PromptTokensDetails::mirrored);
        let hits = usage.cache_read_input_tokens.or(usage.cache_hits);
        if let Some(read) = hits {
            prompt.get_or_insert_default().cached_tokens = Some(read);
        }
        if let Some(write) = usage.cache_creation_input_tokens {
            let details = prompt.get_or_insert_default();
            details.cache_write_tokens = Some(write);
            details.cache_creation_tokens = Some(write);
        }
        let completion = usage.completion_tokens;
        let output = &mut usage.completion_tokens_details;
        let reported = output.as_ref().and_then(|row| row.reasoning_tokens);
        if let Some(count) = usage.reasoning_tokens.take() {
            let details = output.get_or_insert_default();
            details.reasoning_tokens.get_or_insert(count);
            let text = completion
                .saturating_sub(count)
                .saturating_sub(details.image_tokens.unwrap_or_default())
                .saturating_sub(details.audio_tokens.unwrap_or_default());
            details.text_tokens.get_or_insert(text.max(0));
        } else if reported.is_none()
            && let Some(count) = self.reasoning_tokens()
        {
            let capped = count.min(completion);
            let details = output.get_or_insert_default();
            details.reasoning_tokens = Some(capped);
            let text = completion.saturating_sub(capped);
            details.text_tokens.get_or_insert(text);
        }
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        if self.reasoning.is_empty() {
            return (!self.non_text).then_some(0);
        }
        let counter = CollectedCounter::bundled()?;
        i64::try_from(counter.engine.encode(&self.reasoning).ok()?.len()).ok()
    }
}

#[derive(Debug)]
pub struct ProviderOrigin {
    pub slug: String,
    pub usage: Mutex<StreamUsageState>,
}
impl ProviderOrigin {
    #[must_use]
    pub fn new(name: &str) -> Self {
        let slug = String::from(name);
        let usage = Mutex::new(StreamUsageState::default());
        Self { slug, usage }
    }

    pub fn project_frame(&self, event: &[u8], model: &str, include: bool) -> Projection {
        typed_frame(
            event,
            model,
            include,
            &mut self.usage.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}
