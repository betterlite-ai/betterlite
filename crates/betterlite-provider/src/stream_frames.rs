use std::collections::BTreeMap;
use std::fmt::Display;
use std::io;
use std::sync::{Mutex, PoisonError};

use betterlite_http::{error::HttpError, proxy::stream::BodyStream};
use betterlite_models::{
    cost_breakdown::CostBreakdown, decisions::Json, model_registration::JsonObject,
};
use betterlite_openai::{
    chat::ChatRequest, stream::chunk::ChunkError, text_completion_stream::chat_chunk,
};
use betterlite_streaming::collected_assembly::{
    assemble_collected,
    counter::{CollectedCounter, count_messages},
};
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, ProviderKind},
    error::ProviderChunkError,
    wrapper::{StreamSetup, StreamWrapper, WrapperError},
};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkShaper,
    creation::system_instant,
    decision::{is_chunk_non_empty, strip_role_from_delta},
    extras::has_special_delta_content,
    records::{ChunkResponseObject, StreamChoice, StreamChunk, StreamOptions, Usage},
};
use betterlite_streaming::stream_usage_assembly::wire;
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_streaming::streamed_response_assembly::response::Response;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_with::{As, FromInto, skip_serializing_none};
use uuid::Uuid;

use crate::bedrock_dispatch::frames::projection::typed_frame;
use crate::openai_dispatch::{Options, QuotedCost};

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
        let setup = StreamSetup {
            model: self.model.to_owned(),
            stream_options: options.map(|given| StreamOptions {
                include_usage: given.include_usage == Some(true),
            }),
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: BTreeMap::new(),
            repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        let mut wrapper = StreamWrapper::new(self.provider, setup);
        wrapper.decode.kind = self.kind;
        let provider = self.provider.to_owned();
        async_stream::try_stream! {
            let mut source = chunks.map_err(|error| failed(&provider, &error, "source"));
            while let Some(input) = source.next().await {
                let item = match wrapper.push(&input?) {
                    Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => break,
                    result => result.map_err(|error| failed(&provider, &error, "shaped"))?,
                };
                if let Some(chunk) = item
                    && let Some(bytes) = frame(&wrapper, &chunk).map_err(|error| failed(&provider, &error, "written"))?
                {
                    yield bytes;
                }
            }
            while let Some(ended) = wrapper.finish() {
                let chunk = ended.map_err(|error| failed(&provider, &error, "ended"))?;
                if let Some(bytes) = frame(&wrapper, &chunk).map_err(|error| failed(&provider, &error, "ended"))? {
                    yield bytes;
                }
            }
        }.boxed()
    }
}

fn frame(wrapper: &StreamWrapper, chunk: &StreamChunk) -> serde_json::Result<Option<Vec<u8>>> {
    let counted = reasoning::with_reasoning_details(chunk, &wrapper.shaper.chunks);
    let current = counted.as_ref().unwrap_or(chunk);
    let decode = &wrapper.decode;
    let Some(value) = chat_chunk(current, &decode.model, decode.options.send_stream_usage)? else {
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

#[derive(Deserialize, Serialize)]
pub(crate) struct Totals {
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    prompt_tokens_details: Option<wire::PromptTokensDetails>,
    completion_tokens_details: Option<wire::CompletionTokensDetails>,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
}

#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct UsageEvent {
    pub(crate) id: String,
    pub(crate) object: String,
    pub(crate) created: i64,
    pub(crate) model: String,
    pub(crate) choices: Vec<StreamChoice>,
    pub(crate) usage: Option<ReportedUsage<Usage>>,
    pub(crate) error: Option<Json>,
    #[serde(flatten)]
    pub(crate) extra: JsonObject,
}

impl UsageEvent {
    pub(crate) fn shape(&mut self, shaper: &mut ChunkShaper) -> bool {
        let mut chunk = StreamChunk::default();
        chunk.choices.append(&mut self.choices);
        for choice in &mut chunk.choices {
            if let Some(reason) = choice.finish_reason.take() {
                shaper.received_finish_reason = Some(reason);
            }
        }
        let visible = chunk.choices.first().is_some_and(|choice| {
            let response = ChunkResponseObject::default();
            is_chunk_non_empty(shaper, &choice.delta, &chunk, &response)
        }) || has_special_delta_content(&chunk);
        if visible {
            strip_role_from_delta(shaper, &mut chunk);
            self.choices = chunk.choices;
        }
        visible
    }
}

pub(crate) fn assemble_usage(
    options: &Options,
    chunks: &[StreamRecord],
    cost: Option<ReportedCost>,
) -> io::Result<ReportedUsage<Usage>> {
    let counter =
        CollectedCounter::bundled().ok_or_else(|| io::Error::other("missing chat tokenizer"))?;
    let built = assemble_collected(chunks, &counter, 0).map_err(io::Error::other)?;
    let Some(Response::Chat(mut chat)) = built else {
        return Err(io::Error::other("missing streamed chat reply"));
    };
    if chunks.iter().all(|chunk| chunk.usage.is_none()) {
        let prompt =
            count_messages(&counter, &chat.model, options.messages.as_deref()).unwrap_or(0);
        chat.usage.prompt_tokens = prompt;
        chat.usage.total_tokens = prompt.saturating_add(chat.usage.completion_tokens);
    }
    let tokens = serde_json::from_slice(&serde_json::to_vec(&chat.usage)?)?;
    Ok(ReportedUsage { tokens, cost })
}

pub(crate) fn delta_fields(choice: &mut Json) -> Option<&mut JsonObject> {
    if let Json::Object(fields) = choice
        && let Some(Json::Object(delta)) = fields.get_mut("delta")
    {
        return Some(delta);
    }
    None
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
            self.non_text |= delta.carries_more_than_text();
            if first_reasoning && let Some(text) = delta.reasoning_content.as_deref() {
                self.reasoning.push_str(text);
            }
        }
    }

    pub(crate) fn apply(&self, usage: &mut Totals) {
        let Some(reasoning) = self.reasoning_tokens() else {
            return;
        };
        let capped = reasoning.min(usage.completion_tokens);
        let text = usage.completion_tokens.saturating_sub(capped);
        let details = usage.completion_tokens_details.get_or_insert_default();
        if details.reasoning_tokens.is_none() {
            details.reasoning_tokens = Some(capped);
            details.text_tokens = details.text_tokens.or(Some(text));
        }
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        if !self.non_text {
            return Some(0);
        }
        if self.reasoning.is_empty() {
            return None;
        }
        let counter = CollectedCounter::bundled()?;
        let tokens = counter.engine.encode(&self.reasoning).ok()?;
        i64::try_from(tokens.len()).ok()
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
