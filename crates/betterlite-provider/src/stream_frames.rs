use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::bedrock_dispatch::frames::projection::{Projection, typed_frame};
use crate::openai_dispatch::{Image, Options, ReportedCost, ReportedUsage};
use betterlite_core::api::response_synthetic_events::chunks::payload_bytes;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{limits::TransportLimits, stream::BodyStream};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat_choices::stream::rename_reasoning;
use betterlite_openai::text_completion_stream::chat_chunk;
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
    JsonObject as ShapingJsonObject, JsonValue, StreamChunk, StreamOptions, Usage,
};
use betterlite_streaming::stream_usage_assembly::{UsageTokenCounter, wire};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_streaming::streamed_response_assembly::response::Response;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::image::settings::Settings;
use betterlite_tokenizer::image::tokens::{self, Mode, calculate_img_tokens};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use serde::{Deserialize, Serialize};
use std::fmt::Display;
use std::io;
use std::sync::{Mutex, PoisonError};
use uuid::Uuid;
mod reasoning;
// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;
const RESPONSE_LIMIT: usize = TransportLimits::DEFAULT.body_bytes;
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
        let mut wrapper = Self::reader(self.provider, self.model.to_owned(), options);
        wrapper.decode.kind = self.kind;
        let provider = self.provider.to_owned();
        Box::pin(async_stream::stream! {
            let mut remaining = RESPONSE_LIMIT;
            let mut source = chunks.map_err(|error| failed(&provider, &error, "source"));
            while let Some(input) = source.next().await {
                let chunk = match input.and_then(|item| charge(item, &mut remaining)) {
                    Ok(chunk) => chunk,
                    Err(error) => { yield Err(error); return; }
                };
                let shaped = match wrapper.push(&chunk) {
                    Ok(Some(shaped)) => shaped,
                    Ok(None) => continue,
                    Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => break,
                    Err(error) => { yield Err(failed(&provider, &error, "shaped")); return; }
                };
                match frame(&wrapper, &shaped) {
                    Ok(Some(bytes)) => yield Ok(bytes),
                    Ok(None) => {}
                    Err(error) => { yield Err(failed(&provider, &error, "written")); return; }
                }
            }
            drop(source);
            while let Some(ended) = wrapper.finish() {
                let result = ended.and_then(|chunk| frame(&wrapper, &chunk).map_err(WrapperError::Usage));
                if let Err(error) = result { yield Err(failed(&provider, &error, "ended")); return; }
                if let Ok(Some(bytes)) = result { yield Ok(bytes); }
            }
        })
    }
}
fn charge(chunk: ProviderChunk, remaining: &mut usize) -> Result<ProviderChunk, HttpError> {
    let bytes = match &chunk {
        ProviderChunk::Bytes(data) => data.len(),
        ProviderChunk::Text(text) => text.len(),
        ProviderChunk::Json(value) => payload_bytes(value),
        ProviderChunk::Generic(value) => payload_bytes(value),
    };
    let cost = bytes.max(size_of::<StreamChunk>());
    *remaining = remaining.checked_sub(cost).ok_or(HttpError::TooLarge {
        limit: RESPONSE_LIMIT,
    })?;
    Ok(chunk)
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
pub(crate) async fn image_tokens<F>(urls: Vec<Image>, src: Option<&F>) -> Option<i64>
where
    F: Fetch + Sync,
{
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
    pub(crate) fn shape(
        &mut self,
        feed: &mut StreamWrapper,
        out: &mut Vec<StreamRecord>,
    ) -> Result<bool, WrapperError> {
        for choice in &mut self.choices {
            if choice.delta.reasoning_content.is_none() {
                rename_reasoning(&mut choice.delta);
            }
        }
        let bytes = serde_json::to_vec(self)?;
        let index = feed.shaper.chunks.len();
        let visible = feed.push(&ProviderChunk::Json(serde_json::from_slice(&bytes)?))?;
        let history = &mut feed.shaper.chunks;
        if feed.decode.options.send_stream_usage {
            let mut record: StreamRecord = serde_json::from_slice(&bytes)?;
            let shaped = history.get(index);
            record.model = Some(feed.decode.model.clone());
            record.hidden_params = shaped.map(|item| JsonValue::Object(item.hidden_params.clone()));
            let tier = shaped.and_then(|item| item.extra.get("service_tier"));
            record.service_tier = tier.and_then(JsonValue::as_str).map(str::to_owned);
            out.push(record);
        }
        history.drain(..history.len().saturating_sub(2));
        self.usage = None;
        if let Some(chunk) = &visible {
            self.choices = serde_json::from_slice(&serde_json::to_vec(&chunk.choices)?)?;
        }
        Ok(visible.is_some())
    }
    pub(crate) async fn summarize(
        &mut self,
        mut options: Options,
        chunks: &[StreamRecord],
        reported: Option<ReportedCost>,
        runtime: Option<&AnthropicRuntime>,
    ) -> io::Result<()> {
        let fallback = runtime.is_none().then(CollectedCounter::bundled).flatten();
        let counter: &dyn UsageTokenCounter = match runtime {
            Some(shared) => &shared.counter,
            None => fallback.as_ref().ok_or(io::ErrorKind::NotFound)?,
        };
        let fetcher = runtime.map(|shared| &shared.fetcher);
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
        self.choices.clear();
        self.service_tier = chat.service_tier;
        self.usage = Some(ReportedUsage {
            tokens,
            cost: reported,
        });
        Ok(())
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

    pub fn project_frame(&self, event: &[u8], model: &str, include: bool) -> Projection {
        typed_frame(
            event,
            model,
            include,
            &mut self.usage.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}
