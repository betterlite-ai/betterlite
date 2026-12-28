use crate::bedrock_dispatch::frames::projection::ReportedUsage;
use crate::openai_dispatch::{Image, Options, ReportedCost};
use crate::prepared::{body::convert, deployment::StreamContext};
use betterlite_core::cost::usage::tiers::resolve_billable_service_tier;
use betterlite_http::{error::HttpError, proxy::stream::BodyStream};
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::{GenericCostRequest, generic_cost_per_token};
use betterlite_models::tool_fees::{ports::ToolPriceSource as _, scalar::web_search_rate};
use betterlite_models::tool_signals::kwargs::get_web_search_options;
use betterlite_models::tool_signals::response::{ToolBillingResponse, includes_web_search_call};
use betterlite_models::{cost_usage::CostUsage, decisions::Json, model_registration::JsonObject};
use betterlite_openai::text_completion_stream::{chat_chunk, without_nulls};
use betterlite_openai::{chat::ChatRequest, chat_choices::wire::StreamChoice};
use betterlite_prompts::media::{inline::RemoteMediaFetcher as Fetch, limits::MAX_REMOTE_URLS};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::provider_chunk_decode::chunk::{ProviderChunk, ProviderKind};
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup, StreamWrapper, WrapperError,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject as ShapingJsonObject, StreamChunk, StreamOptions,
};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, Usage};
use betterlite_streaming::stream_usage_assembly::{UsageTokenCounter, wire};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::image::settings::Settings;
use betterlite_tokenizer::image::tokens::{self, Mode, calculate_img_tokens};
use chrono::DateTime;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{fmt::Display, io, sync::Mutex};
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
    pub(crate) fn reader(name: &str, model: String, flags: Option<StreamOptions>) -> StreamWrapper {
        let setup = StreamSetup {
            model,
            stream_options: flags,
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: ShapingJsonObject::new(),
            repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        StreamWrapper::new(name, setup)
    }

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
        let mut stream = Self::reader(self.provider, self.model.to_owned(), options);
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
fn frame(wrapper: &StreamWrapper, chunk: &StreamChunk) -> serde_json::Result<Option<Vec<u8>>> {
    let counted = reasoning::with_reasoning_details(chunk, &wrapper.shaper.chunks);
    let current = counted.as_ref().unwrap_or(chunk);
    let decode = &wrapper.decode;
    let value = chat_chunk(current, &decode.model, decode.options.send_stream_usage)?;
    let encoded = value.as_ref().map(serde_json::to_string).transpose()?;
    Ok(encoded.map(|text| format!("data: {text}\n\n").into_bytes()))
}
fn failed(provider: &str, error: &dyn Display, stage: &'static str) -> HttpError {
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    HttpError::Timeout
}
#[serde_with::skip_serializing_none]
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Event {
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
pub(crate) async fn image_tokens<F: Fetch>(urls: Vec<Image>, src: Option<&F>) -> Option<i64> {
    let mut sum = 0_i64;
    let mut remaining = 0..MAX_REMOTE_URLS;
    for Image { mut url, detail } in urls {
        let remote = url.starts_with("https://") || url.starts_with("http://");
        let fetch = remote && detail == Mode::High && remaining.next().is_some();
        if let Some(source) = src.filter(|_| fetch) {
            url = source.convert_url(&url).await.ok()?;
        }
        let base = tokens::DEFAULT_BASE_TOKENS;
        let tokens = calculate_img_tokens(&url, detail, base, false, &Settings::default());
        sum = sum.saturating_add(i64::try_from(tokens.unwrap_or(base)).unwrap_or_default());
    }
    Some(sum)
}
impl Event {
    pub(crate) async fn summarize(
        &mut self,
        mut options: Options,
        chunks: &[StreamRecord],
        reported: Option<ReportedCost>,
        context: Option<&StreamContext>,
    ) -> io::Result<()> {
        let fallback = context.is_none().then(CollectedCounter::bundled).flatten();
        let counter: &dyn UsageTokenCounter = match context {
            Some(shared) => &shared.runtime.counter,
            None => fallback.as_ref().ok_or(io::ErrorKind::NotFound)?,
        };
        let fetcher = context.map(|shared| &shared.runtime.fetcher);
        let prompt = options.prompt(counter, fetcher, chunks).await;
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
        let cost = match (context, reported) {
            (None, value) | (_, value @ Some(ReportedCost::Number(_))) => value,
            (Some(shared), value) => price(shared, &options, &chat).or(value),
        };
        self.choices.clear();
        self.service_tier = chat.service_tier;
        self.usage = Some(ReportedUsage { tokens, cost });
        Ok(())
    }
}
fn counters(source: &wire::Usage) -> Option<(CostUsage, PromptExtras)> {
    let mut usage: CostUsage = convert(source).ok()?;
    usage.completion_details = convert(&source.completion_tokens_details).ok()?;
    let mut extras = PromptExtras::default();
    if let Some(info) = &source.prompt_tokens_details {
        usage.prompt_details = Some(convert(info).ok()?);
        usage.cache_read_tokens = info.cached_tokens;
        extras.cache_write_tokens = info.cache_write_tokens;
        extras.cache_creation_tokens = info.cache_creation_tokens;
        extras.cache_creation_token_details = convert(&info.cache_creation_token_details).ok()?;
        let fields = &info.extra;
        extras.cached_tokens_details = convert(fields.get("cached_tokens_details")).ok()?;
        extras.character_count = convert(fields.get("character_count")).ok()?;
        extras.image_count = convert(fields.get("image_count")).ok()?;
        extras.query_count = convert(fields.get("query_count")).ok()?;
        extras.audio_length_seconds = convert(fields.get("audio_length_seconds")).ok()?;
        extras.video_length_seconds = convert(fields.get("video_length_seconds")).ok()?;
    }
    Some((usage, extras))
}
fn price(context: &StreamContext, options: &Options, chat: &ChatResponse) -> Option<ReportedCost> {
    let (usage, extras) = counters(&chat.usage)?;
    let body = without_nulls(serde_json::to_value(chat).ok()?);
    let response = ToolBillingResponse::Chat(serde_json::from_value(body).ok()?);
    let search = get_web_search_options(&convert(options).ok()?).ok()?;
    let served = chat.hidden_params.get("provider_response_model");
    let model = served.and_then(JsonValue::as_str).unwrap_or(&chat.model);
    let runtime = &context.runtime;
    let requested = options.service_tier.as_deref();
    let tier = resolve_billable_service_tier(requested, chat.service_tier.as_deref());
    let region: Option<String> = convert(context.residency).ok()?;
    let catalog = &runtime.stream_prices.catalog;
    let fallback = [(catalog, model), (catalog, options.model.as_str())];
    let first = context.pricing.iter().map(|(map, key)| (map, key.as_str()));
    for (source, name) in first.chain(fallback) {
        let input = GenericCostRequest {
            model: name,
            custom_llm_provider: Some("openai"),
            usage: &usage,
            prompt_extras: &extras,
            supplied_pricing: None,
            service_tier: tier.as_deref(),
            data_residency: region.as_deref(),
            vertex_location: None,
            moment: DateTime::from_timestamp(chat.created, 0)?,
        };
        if let Ok(cost) = generic_cost_per_token(&input, source.as_ref(), &runtime.database) {
            let tokens = cost.prompt_cost.checked_add(cost.completion_cost)?;
            let info = includes_web_search_call(&response)
                .then(|| source.model_info(name, Some("openai")).ok())
                .flatten();
            let fees = web_search_rate(search.as_ref(), info.as_ref()).ok()?;
            let total = runtime.adjust(tokens.checked_add(fees)?)?;
            return (total > Decimal::ZERO).then_some(ReportedCost::Number(total));
        }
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
    pub(crate) fn apply(&self, usage: &mut wire::Usage) {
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
        let engine = CollectedCounter::bundled()?.engine;
        i64::try_from(engine.encode(&self.reasoning).ok()?.len()).ok()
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
}
