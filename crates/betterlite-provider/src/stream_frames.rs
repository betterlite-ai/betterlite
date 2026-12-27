use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime as Runtime;
use crate::bedrock_dispatch::frames::projection::{Projection, typed_frame};
use crate::openai_dispatch::{Options, ReportedCost};
use betterlite_http::{error::HttpError, proxy::stream::BodyStream};
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::modality_cost::pricing::{price_for_key, service_tier_cost_key as tier_key};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat_choices::wire::StreamChoice;
use betterlite_openai::{chat::ChatRequest, text_completion_stream::chat_chunk};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, ProviderKind},
    error::ProviderChunkError,
    wrapper::{StreamSetup, StreamWrapper, WrapperError},
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{StreamChunk, StreamOptions, Usage};
use betterlite_streaming::stream_usage_assembly::{UsageTokenCounter, wire};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use std::sync::{Mutex, PoisonError};
use std::{collections::BTreeMap, fmt::Display, io};
use uuid::Uuid;

mod reasoning;
// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

pub struct WrapperSource<'call> {
    pub provider: &'call str,
    pub kind: ProviderKind,
    pub request: &'call ChatRequest,
    pub model: &'call str,
}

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
        let given = self.request.stream_options.as_ref();
        let options = given.map(|input| StreamOptions {
            include_usage: input.include_usage == Some(true),
        });
        let mut stream = reader(self.provider, self.model.to_owned(), options);
        stream.decode.kind = self.kind;
        let provider = self.provider.to_owned();
        async_stream::try_stream! {
            let mut source = chunks.map_err(|error| failed(&provider, &error, "source"));
            while let Some(input) = source.next().await {
                let item = match stream.push(&input?) {
                    Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => break,
                    result => result.map_err(|error| failed(&provider, &error, "shaped"))?,
                };
                if let Some(chunk) = item
                    && let Some(bytes) = frame(&stream, &chunk).map_err(|error| failed(&provider, &error, "written"))?
                {
                    yield bytes;
                }
            }
            while let Some(ended) = stream.finish() {
                let chunk = ended.map_err(|error| failed(&provider, &error, "ended"))?;
                if let Some(bytes) = frame(&stream, &chunk).map_err(|error| failed(&provider, &error, "ended"))? {
                    yield bytes;
                }
            }
        }.boxed()
    }
}

pub(crate) fn reader(name: &str, model: String, flags: Option<StreamOptions>) -> StreamWrapper {
    let setup = StreamSetup {
        model,
        stream_options: flags,
        merge_reasoning_in_choices: false,
        is_function_call: false,
        base_hidden_params: BTreeMap::new(),
        repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    StreamWrapper::new(name, setup)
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
    server_tool_use: Option<wire::ServerToolUse>,
    inference_geo: Option<String>,
    speed: Option<String>,
}
#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct UsageEvent {
    pub(crate) id: String,
    pub(crate) object: String,
    pub(crate) created: i64,
    pub(crate) model: String,
    pub(crate) service_tier: Option<String>,
    pub(crate) choices: Vec<StreamChoice>,
    pub(crate) usage: Option<ReportedUsage<Usage>>,
    pub(crate) error: Option<Json>,
    #[serde(flatten)]
    pub(crate) extra: JsonObject,
}
impl UsageEvent {
    pub(crate) async fn summarize(
        &mut self,
        mut options: Options,
        chunks: &mut [StreamRecord],
        reported: Option<ReportedCost>,
        runtime: Option<&Runtime>,
    ) -> io::Result<()> {
        let fallback;
        let counter: &dyn UsageTokenCounter = if let Some(shared) = runtime {
            &shared.counter
        } else {
            fallback = CollectedCounter::bundled().ok_or(io::ErrorKind::NotFound)?;
            &fallback
        };
        let images = options.take_images();
        let (model, messages) = (&options.model, options.messages.as_deref());
        let head = chunks.first_mut();
        let upstream = head.and_then(|row| row.model.replace(model.clone()));
        let prompt = match counter.count_messages(model, messages).await {
            Ok(text @ 1..) => text.saturating_add(images),
            Ok(_) | Err(_) => 0,
        };
        let estimate = || Ok(prompt);
        let request = Request {
            chunks: Some(chunks),
            messages: None,
            count_prompt_tokens: Some(&estimate),
            logging: None,
            costs: &NoCosts,
            counter,
            metadata: None,
            now: 0,
        };
        let hooks = silent_hooks().map_err(io::Error::other)?;
        let built = stream_chunk_builder(&request, &hooks).await;
        let Some(Response::Chat(chat)) = built.map_err(io::Error::other)? else {
            return Err(io::Error::other("missing streamed chat reply"));
        };
        let tokens = serde_json::from_slice(&serde_json::to_vec(&chat.usage)?)?;
        let names = [upstream.as_deref().unwrap_or_default(), model];
        let cost = match (runtime, reported) {
            (None, value) | (_, value @ Some(ReportedCost::Number(_))) => value,
            (Some(shared), value) => price(shared, names, &chat).or(value),
        };
        self.service_tier = chat.service_tier;
        self.usage = Some(ReportedUsage { tokens, cost });
        Ok(())
    }
}

fn price(runtime: &Runtime, names: [&str; 2], chat: &ChatResponse) -> Option<ReportedCost> {
    let usage = &chat.usage;
    let tier = chat.service_tier.as_deref();
    let entry = names
        .into_iter()
        .find_map(|name| runtime.catalog.entries.get(name))?;
    let prices = serde_json::from_slice(&serde_json::to_vec(&entry.prices.values).ok()?).ok()?;
    let rate = |key| price_for_key(&prices, &tier_key(key, tier)).ok().flatten();
    let rates = (
        rate("input_cost_per_token")?,
        rate("output_cost_per_token")?,
        rate("cache_read_input_token_cost"),
        rate("cache_creation_input_token_cost"),
    );
    let empty = wire::PromptTokensDetails::default();
    let details = usage.prompt_tokens_details.as_ref().unwrap_or(&empty);
    let billed = CustomTokenUsage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        cached_tokens: details.cached_tokens.unwrap_or_default(),
        cache_creation_tokens: details.cache_creation_tokens.unwrap_or_default(),
    };
    let (prompt, completion) = custom_cost(billed, Some(rates), None, None).ok()??;
    let total = prompt.checked_add(completion)?;
    (total > Decimal::ZERO).then_some(ReportedCost::Number(total))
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
        if self.reasoning.is_empty() {
            return (!self.non_text).then_some(0);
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

    pub fn project_frame(&self, event: &[u8], model: &str, include_usage: bool) -> Projection {
        typed_frame(
            event,
            model,
            include_usage,
            &mut self.usage.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}
