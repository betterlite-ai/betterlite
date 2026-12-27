use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Mutex, PoisonError};

use betterlite_http::{error::HttpError, proxy::stream::BodyStream};
use betterlite_models::{
    cost_breakdown::CostBreakdown, decisions::Json, model_registration::JsonObject,
};
use betterlite_openai::chat::{ChatRequest, response::ChatUsage};
use betterlite_openai::stream::chunk::ChunkError;
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, ProviderKind},
    error::ProviderChunkError,
    wrapper::{StreamSetup, StreamWrapper, WrapperError},
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject as ShapingJsonObject, StreamChunk, StreamOptions,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_with::{As, FromInto};
use uuid::Uuid;

use crate::bedrock_dispatch::frames::projection::typed_frame;
use crate::openai_dispatch::QuotedCost;

mod reasoning;

// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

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
) -> BodyStream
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
    pub fn frames<S, E>(self, chunks: S) -> BodyStream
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
        wrapped(chunks, wrapper, self.provider.to_owned(), include_usage)
    }
}

fn wrapped<S, E>(
    chunks: S,
    mut wrapper: StreamWrapper,
    provider: String,
    include_usage: bool,
) -> BodyStream
where
    S: Stream<Item = Result<ProviderChunk, E>> + Send + Unpin + 'static,
    E: Display + 'static,
{
    async_stream::try_stream! {
        let mut source = chunks.map_err(|error| failed(&provider, &error, "source"));
        while let Some(input) = source.next().await {
            let item = match wrapper.push(&input?) {
                Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => break,
                result => result.map_err(|error| failed(&provider, &error, "shaped"))?,
            };
            if let Some(chunk) = item
                && let Some(bytes) = frame(&wrapper, &chunk, include_usage)
                    .map_err(|error| failed(&provider, &error, "written"))?
            {
                yield bytes;
            }
        }
        // The wrapper can yield a finish reason and then usage on separate polls.
        while let Some(ended) = wrapper.finish() {
            let chunk = ended.map_err(|error| failed(&provider, &error, "ended"))?;
            if let Some(bytes) = frame(&wrapper, &chunk, include_usage)
                .map_err(|error| failed(&provider, &error, "ended"))?
            {
                yield bytes;
            }
        }
    }
    .boxed()
}

fn frame(
    wrapper: &StreamWrapper,
    chunk: &StreamChunk,
    include_usage: bool,
) -> serde_json::Result<Option<Vec<u8>>> {
    let counted = reasoning::with_reasoning_details(chunk, &wrapper.shaper.chunks);
    let current = counted.as_ref().unwrap_or(chunk);
    let Some(value) = chat_chunk(current, &wrapper.decode.model, include_usage)? else {
        return Ok(None);
    };
    let text = serde_json::to_string(&value)?;
    Ok(Some(format!("data: {text}\n\n").into_bytes()))
}

fn failed(provider: &str, error: &dyn Display, stage: &'static str) -> HttpError {
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    HttpError::Timeout
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ReportedCost {
    Text(#[serde(deserialize_with = "As::<FromInto<String>>::deserialize")] QuotedCost),
    Number(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal),
    Breakdown(Box<CostBreakdown>),
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ReportedUsage<Tokens> {
    #[serde(flatten)]
    pub(crate) tokens: Tokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<ReportedCost>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct UsageEvent {
    #[serde(default)]
    pub(crate) choices: Vec<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usage: Option<Report>,
    #[serde(flatten)]
    pub(crate) fields: JsonObject,
}

impl UsageEvent {
    pub(crate) fn visible(&self) -> bool {
        self.choices.iter().any(|choice| {
            if matches!(choice.get("finish_reason"), Some(Json::Text(_))) {
                return true;
            }
            if matches!(choice.get("logprobs"), Some(Json::Object(_))) {
                return true;
            }
            let Some(Json::Object(delta)) = choice.get("delta") else {
                return true;
            };
            delta.values().any(|value| match value {
                Json::Null => false,
                Json::Text(text) => !text.is_empty(),
                Json::Object(_) | Json::Bool(_) | Json::Number(_) | Json::List(_) => true,
            })
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Report {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    prompt_tokens_details: Option<BTreeMap<String, Option<u64>>>,
    completion_tokens_details: Option<BTreeMap<String, Option<u64>>>,
    cost: Option<ReportedCost>,
}

impl Report {
    pub(crate) fn merged(mut self, earlier: Self) -> Self {
        if self.prompt_tokens == 0 {
            self.prompt_tokens = earlier.prompt_tokens;
        }
        if self.completion_tokens == 0 {
            self.completion_tokens = earlier.completion_tokens;
        }
        self.total_tokens = self.prompt_tokens.saturating_add(self.completion_tokens);
        self.prompt_tokens_details = self.prompt_tokens_details.or(earlier.prompt_tokens_details);
        self.completion_tokens_details = self
            .completion_tokens_details
            .or(earlier.completion_tokens_details);
        self.cost = self.cost.or(earlier.cost);
        self
    }
}

#[derive(Debug, Default)]
pub struct StreamUsageState {
    non_text: bool,
    reasoning: String,
}

impl StreamUsageState {
    pub fn observe(&mut self, chunk: &StreamRecord) {
        let first = chunk.choices.first().and_then(|row| row.delta.as_ref());
        let first_reasoning = first.is_some_and(|delta| delta.reasoning_content.is_some());
        for delta in chunk.choices.iter().filter_map(|row| row.delta.as_ref()) {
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
