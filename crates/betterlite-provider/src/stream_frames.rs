use std::fmt::Display;
use std::sync::{Mutex, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::{ChatRequest, response::ChatUsage};
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::provider_chunk_decode::chunk::{ProviderChunk, ProviderKind};
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup, StreamWrapper, UsageDelivery, WrapperError, tier_envelope,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject as ShapingJsonObject, JsonValue, StreamChunk, StreamOptions,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use futures_util::stream::{self, BoxStream, Stream, StreamExt as _};
use uuid::Uuid;

use crate::bedrock_dispatch::frames::projection::root_fields::StreamIdentity;
use crate::bedrock_dispatch::frames::projection::{UsageMode, delta_fields, typed_frame};

mod reasoning;
pub mod reported_usage;

// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

struct Frames {
    wrapper: StreamWrapper,
    model: String,
    include_usage: bool,
    provider: String,
}

// What one CustomStreamWrapper loop reads beside its chunks; a custom_provider_map handler's chunks take the custom kind.
pub struct WrapperSource<'call> {
    pub provider: &'call str,
    pub kind: ProviderKind,
    pub request: &'call ChatRequest,
    pub model: &'call str,
}

// The CustomStreamWrapper loop every provider whose chunks are not OpenAI frames needs; provider names it in the logs.
pub(crate) fn frames<S, E>(
    chunks: S,
    provider: &'static str,
    request: &ChatRequest,
    model: &str,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
    E: Display + 'static,
{
    WrapperSource {
        provider,
        kind: ProviderKind::Builtin,
        request,
        model,
    }
    .frames(chunks)
}

impl WrapperSource<'_> {
    #[must_use]
    pub fn frames<S, E>(self, chunks: S) -> BoxStream<'static, Result<Vec<u8>, HttpError>>
    where
        S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
        E: Display + 'static,
    {
        let options = self.request.stream_options.as_ref();
        let include_usage = options.is_some_and(|given| given.include_usage == Some(true));
        let setup = StreamSetup {
            model: self.model.to_owned(),
            stream_options: options.map(|given| StreamOptions {
                include_usage: given.include_usage == Some(true),
            }),
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: ShapingJsonObject::new(),
            repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        let mut wrapper = StreamWrapper::new(self.provider, setup);
        wrapper.decode.kind = self.kind;
        if self.request.retain_stream_usage {
            wrapper.usage_delivery = UsageDelivery::AsReported;
        }
        let frames = Frames {
            wrapper,
            model: self.model.to_owned(),
            include_usage: include_usage || self.request.retain_stream_usage,
            provider: self.provider.to_owned(),
        };
        encode_frames(chunks, frames)
    }
}

fn encode_frames<S, E>(chunks: S, initial: Frames) -> BoxStream<'static, Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
    E: Display + 'static,
{
    let state = (Some(chunks), initial);
    stream::try_unfold(state, |(mut source, mut frames)| async move {
        while let Some(upstream) = &mut source {
            let chunk = match upstream.next().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(error)) => return Err(failed(&frames.provider, &error, "source")),
                None => break,
            };
            let written = match frames.wrapper.push(&chunk) {
                Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => break,
                Ok(Some(written)) => written,
                Ok(None) => continue,
                Err(error) => return Err(failed(&frames.provider, &error, "shaped")),
            };
            if let Some(bytes) = frame(&frames, &written, "written")? {
                return Ok(Some((bytes, (source, frames))));
            }
        }
        drop(source);
        while let Some(result) = frames.wrapper.finish() {
            let ended = result.map_err(|error| failed(&frames.provider, &error, "ended"))?;
            if let Some(bytes) = frame(&frames, &ended, "ended")? {
                return Ok(Some((bytes, (None, frames))));
            }
        }
        Ok(None)
    })
    .boxed()
}

fn frame(frames: &Frames, chunk: &StreamChunk, stage: &str) -> Result<Option<Vec<u8>>, HttpError> {
    let counted = matches!(frames.wrapper.usage_delivery, UsageDelivery::ClosingTotal)
        .then(|| reasoning::with_reasoning_details(chunk, &frames.wrapper.shaper.chunks))
        .flatten();
    let served = match frames.wrapper.usage_delivery {
        UsageDelivery::AsReported => chunk.extra.get("service_tier").and_then(JsonValue::as_str),
        UsageDelivery::ClosingTotal => None,
    };
    let source = counted.as_ref().unwrap_or(chunk);
    let projected = chat_chunk(source, &frames.model, frames.include_usage);
    let encoded = projected.and_then(|frame| match served {
        Some(tier) => {
            let fields = frame.map(serde_json::from_value).transpose()?;
            tier_envelope(chunk, tier, fields).map(Some)
        }
        None => frame.as_ref().map(serde_json::to_string).transpose(),
    });
    let text = encoded.map_err(|error| failed(&frames.provider, &error, stage))?;
    Ok(text.map(|data| format!("data: {data}\n\n").into_bytes()))
}

fn failed(provider: &str, error: &dyn Display, stage: &str) -> HttpError {
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    HttpError::Timeout
}

#[derive(Debug, Default)]
pub struct StreamUsageState {
    non_text: bool,
    reasoning: String,
}

impl StreamUsageState {
    pub fn observe(&mut self, chunk: &StreamRecord) {
        let first_reasoning = chunk
            .choices
            .first()
            .and_then(|choice| choice.delta.as_ref())
            .and_then(|delta| delta.reasoning_content.as_deref())
            .is_some();
        for choice in &chunk.choices {
            let Some(delta) = choice.delta.as_ref() else {
                continue;
            };
            if delta.carries_more_than_text() {
                self.non_text = true;
            }
            if first_reasoning && let Some(text) = delta.reasoning_content.as_deref() {
                self.reasoning.push_str(text);
            }
        }
    }

    pub fn apply(&self, usage: &mut ChatUsage) {
        let Some(reasoning) = self.reasoning_tokens() else {
            return;
        };
        let capped = reasoning.min(usage.completion_tokens);
        let text = usage.completion_tokens.saturating_sub(capped);
        let details = usage.completion_tokens_details.get_or_insert_default();
        if details.get("reasoning_tokens").is_none_or(Option::is_none) {
            details.insert(String::from("reasoning_tokens"), Some(capped));
            if details.get("text_tokens").is_none_or(Option::is_none) {
                details.insert(String::from("text_tokens"), Some(text));
            }
        }
    }

    fn reasoning_tokens(&self) -> Option<u64> {
        if !self.non_text {
            return Some(0);
        }
        if self.reasoning.is_empty() {
            return None;
        }
        let counter = CollectedCounter::bundled()?;
        let tokens = counter.engine.encode(&self.reasoning).ok()?;
        u64::try_from(tokens.len()).ok()
    }
}

#[derive(Debug)]
pub struct ProviderOrigin {
    pub slug: String,
    pub usage: Mutex<StreamUsageState>,
}

impl ProviderOrigin {
    #[must_use]
    pub fn new(slug: &str) -> Self {
        Self {
            slug: slug.to_owned(),
            usage: Mutex::new(StreamUsageState::default()),
        }
    }

    pub fn project_frame(
        &self,
        event: &[u8],
        model: &str,
        include_usage: bool,
    ) -> Result<Option<Json>, ChunkError> {
        typed_frame(
            event,
            model,
            include_usage,
            &mut self.usage.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}

pub(crate) struct Projected {
    pub(crate) chunk: Chunk,
    pub(crate) extensions: Vec<JsonObject>,
    pub(crate) provider_fields: Option<JsonObject>,
    pub(crate) root: JsonObject,
    pub(crate) identity: StreamIdentity,
}

impl Projected {
    pub(crate) fn render(&mut self, mode: UsageMode) -> Result<JsonObject, ChunkError> {
        let mut reply = self.identity.render(&self.chunk)?;
        let Some(Json::List(choices)) = reply.get_mut("choices") else {
            return Ok(reply);
        };
        let provider = "provider_specific_fields";
        let grafted = matches!(mode, UsageMode::Grafted);
        let mut metadata = self.provider_fields.take();
        let mut trace = None;
        let deltas = choices.iter_mut().filter_map(delta_fields);
        for (delta, mut extension) in deltas.zip(self.extensions.drain(..)) {
            if grafted
                && let Some(Json::Object(fields)) = extension.get_mut(provider)
                && fields.contains_key("trace")
            {
                metadata.get_or_insert_default().extend(fields.clone());
                trace = fields.shift_remove_entry("trace");
            }
            if grafted
                && matches!(extension.get(provider), Some(Json::Object(fields)) if fields.is_empty())
            {
                extension.shift_remove(provider);
            }
            delta.extend(extension);
        }
        reply.extend(trace.into_iter().chain(self.root.drain(..)));
        if let Some(fields) = metadata {
            reply.insert(provider.to_owned(), Json::Object(fields));
        }
        Ok(reply)
    }
}

fn for_log(event: &[u8], body: Option<&JsonObject>, model: &str) -> serde_json::Result<JsonObject> {
    let mut raw: JsonObject = serde_json::from_slice(event)?;
    if let Some(fields) = body {
        raw.extend(fields.clone());
    } else {
        raw.shift_remove("service_tier");
        raw.insert("model".to_owned(), Json::Text(model.to_owned()));
    }
    Ok(raw)
}
