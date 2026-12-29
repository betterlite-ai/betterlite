use std::fmt::Display;
use std::sync::{Mutex, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::{ChatRequest, response::ChatUsage};
use betterlite_openai::stream::chunk::ChunkError;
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
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream, Stream};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{bedrock_dispatch::frames::projection::typed_frame, openai_dispatch::ReportedUsage};

mod reasoning;
pub mod reported_usage;

// litellm.constants.REPEATED_CHUNK_LIMIT: the wrapper fails a model that repeats a chunk this many times.
const REPEATED_CHUNK_LIMIT: usize = 100;

pub(crate) type Incoming<T> = Report<JsonObject, Option<ReportedUsage<T>>>;
#[derive(Deserialize, Serialize)]
pub(crate) struct Report<Body, Tokens> {
    #[serde(flatten)]
    pub(crate) body: Body,
    pub(crate) usage: Tokens,
}

enum Source<S> {
    Reading(S),
    Finishing,
    Done,
}

struct Frames<S> {
    source: Source<S>,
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
            source: Source::Reading(chunks),
            wrapper,
            model: self.model.to_owned(),
            include_usage: include_usage || self.request.retain_stream_usage,
            provider: self.provider.to_owned(),
        };
        stream::unfold(frames, |mut state| async move {
            let item = next_frame(&mut state).await;
            item.map(|frame| (frame, state))
        })
        .boxed()
    }
}

async fn next_frame<S, E>(frames: &mut Frames<S>) -> Option<Result<Vec<u8>, HttpError>>
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
    E: Display,
{
    loop {
        match step(frames).await {
            Step::Frame(bytes) => return Some(Ok(bytes)),
            Step::Fail(error) => return Some(Err(error)),
            Step::Retry => {}
            Step::End => return None,
        }
    }
}

enum Step {
    Frame(Vec<u8>),
    Retry,
    End,
    Fail(HttpError),
}

async fn step<S, E>(frames: &mut Frames<S>) -> Step
where
    S: Stream<Item = Result<ProviderChunk, E>> + Unpin,
    E: Display,
{
    let source = match &mut frames.source {
        Source::Reading(stream) => stream,
        Source::Finishing => return ending(frames),
        Source::Done => return Step::End,
    };
    let chunk = match source.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(error)) => return failed(frames, &error, "source"),
        None => return ending(frames),
    };
    match frames.wrapper.push(&chunk) {
        Ok(Some(written)) => frame(frames, &written, "written"),
        Ok(None) => Step::Retry,
        // CustomStreamWrapper treats the wrapper's StopIteration as the end of the source and finalizes.
        Err(WrapperError::Chunk(ProviderChunkError::StopIteration)) => ending(frames),
        Err(error) => failed(frames, &error, "shaped"),
    }
}

fn frame<S>(frames: &mut Frames<S>, chunk: &StreamChunk, stage: &'static str) -> Step {
    let counted = matches!(frames.wrapper.usage_delivery, UsageDelivery::ClosingTotal)
        .then(|| reasoning::with_reasoning_details(chunk, &frames.wrapper.shaper.chunks))
        .flatten();
    let served = match frames.wrapper.usage_delivery {
        UsageDelivery::AsReported => chunk.extra.get("service_tier").and_then(JsonValue::as_str),
        UsageDelivery::ClosingTotal => None,
    };
    let projected = chat_chunk(
        counted.as_ref().unwrap_or(chunk),
        &frames.model,
        frames.include_usage,
    );
    let encoded = projected.and_then(|frame| match served {
        Some(tier) => {
            let fields = frame.map(serde_json::from_value).transpose()?;
            tier_envelope(chunk, tier, fields).map(Some)
        }
        None => frame.as_ref().map(serde_json::to_string).transpose(),
    });
    match encoded {
        Ok(Some(text)) => Step::Frame(format!("data: {text}\n\n").into_bytes()),
        Ok(None) => Step::Retry,
        Err(error) => failed(frames, &error, stage),
    }
}

fn ending<S>(frames: &mut Frames<S>) -> Step {
    // The wrapper can yield a finish reason and then usage on separate polls.
    let Some(ended) = frames.wrapper.finish() else {
        frames.source = Source::Done;
        return Step::End;
    };
    frames.source = Source::Finishing;
    match ended {
        Ok(chunk) => frame(frames, &chunk, "ended"),
        Err(error) => failed(frames, &error, "ended"),
    }
}

fn failed<S>(frames: &mut Frames<S>, error: &dyn Display, stage: &'static str) -> Step {
    let provider = &frames.provider;
    tracing::warn!(message = %error, stage, "the {provider} provider stream failed");
    frames.source = Source::Done;
    Step::Fail(HttpError::Timeout)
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
