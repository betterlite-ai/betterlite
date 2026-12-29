use std::collections::VecDeque;
use std::pin::{Pin, pin};
use std::time::Duration;

use betterlite_http::proxy::limits::TransportLimits;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup as WrapperStreamSetup, StreamWrapper, WrapperError,
};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use futures_util::future::{Either, select};
use futures_util::{Stream, StreamExt as _, stream};
use http::HeaderMap;
use tokio::time::{Instant, sleep_until};

use super::call::{SentCompletion, TextCompletionCall};
use super::error::{ErrorSource, TextCompletionError, TextCompletionFailure};
use super::logging::CompletionLogger;
use super::sdk::{ByteStream, SdkError, status_error};
use super::stream_setup;
use crate::stream::SseParser;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::response::TextUsage;
use uuid::Uuid;

pub type StreamSetup = WrapperStreamSetup;
pub const TEXT_COMPLETION_PROVIDER: &str = "text-completion-openai";
pub type ProviderStream<E> = Pin<Box<dyn Stream<Item = Result<StreamChunk, E>> + Send>>;
pub type CompletionStream = ProviderStream<TextCompletionError>;

#[derive(Debug)]
pub enum PumpError {
    Chunk(ProviderChunkError),
    Usage(serde_json::Error),
    Sdk(Box<SdkError>),
}

pub struct StreamState<E> {
    pub limits: Option<ReadLimits>,
    reports: Option<Reports>,
    bytes: ByteStream,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
    wrapper: StreamWrapper,
    phase: Phase,
    wrap: fn(PumpError) -> E,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Reading,
    Done,
    Failed,
}

type Item<E> = Result<StreamChunk, E>;

struct Reports {
    counts: UsageCounts,
    remaining: usize,
    bytes: usize,
}

fn provider_chunk(data: &[u8], reports: Option<&mut Reports>) -> Result<ProviderChunk, PumpError> {
    let value: JsonValue = serde_json::from_slice(data)
        .map_err(|source| PumpError::Chunk(ProviderChunkError::InvalidChunk { source }))?;
    if let JsonValue::Object(fields) = &value {
        if let Some(JsonValue::Object(error)) = fields.get("error") {
            let message = error
                .get("message")
                .and_then(JsonValue::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("text completion stream failed");
            return Err(PumpError::Sdk(Box::new(SdkError::Other {
                message: message.to_owned(),
            })));
        }
        // Capture reports before StreamWrapper strips usage for the caller.
        if let (Some(history), Some(JsonValue::Object(usage))) = (reports, fields.get("usage")) {
            let limit = || {
                PumpError::Sdk(Box::new(SdkError::Other {
                    message: "the text stream exceeds the buffer limit of 4096 chunks or 16 MiB"
                        .to_owned(),
                }))
            };
            history.remaining = history.remaining.checked_sub(1).ok_or_else(limit)?;
            history.bytes = history.bytes.checked_sub(data.len()).ok_or_else(limit)?;
            let incoming = UsageCounts {
                prompt: usage.get("prompt_tokens").and_then(JsonValue::as_i64),
                completion: usage.get("completion_tokens").and_then(JsonValue::as_i64),
                cache_creation: None,
                cache_read: None,
            };
            history.counts = absorb_usage_counts(history.counts, incoming);
        }
    }
    Ok(ProviderChunk::Json(Box::new(value)))
}

fn wrapper_error<E>(wrap: fn(PumpError) -> E, error: WrapperError) -> E {
    match error {
        WrapperError::Chunk(chunk) => wrap(PumpError::Chunk(chunk)),
        WrapperError::Usage(usage) => wrap(PumpError::Usage(usage)),
    }
}

fn process_payload<E>(state: &mut StreamState<E>, payload: &[u8]) -> Option<Item<E>> {
    let wrap = state.wrap;
    let chunk = match provider_chunk(payload, state.reports.as_mut()) {
        Ok(chunk) => chunk,
        Err(error) => return Some(Err(wrap(error))),
    };
    state
        .wrapper
        .push(&chunk)
        .map_err(|error| wrapper_error(wrap, error))
        .transpose()
}

#[derive(Clone, Copy)]
pub struct ReadLimits {
    pub deadline: Instant,
    pub idle: Duration,
}

enum Advance<E> {
    Next,
    Item(Box<Item<E>>),
    Closing,
}

async fn advance<E>(state: &mut StreamState<E>) -> Advance<E> {
    if state.phase == Phase::Done {
        return Advance::Closing;
    }
    if let Some(payload) = state.pending.pop_front() {
        if payload.trim_ascii() == b"[DONE]" {
            state.phase = Phase::Done;
            return Advance::Next;
        }
        return process_payload(state, &payload)
            .map_or(Advance::Next, |item| Advance::Item(Box::new(item)));
    }
    let source = state.bytes.next();
    let item = if let Some(bounds) = state.limits {
        // Poll the deadline first because the HTTP adapter flattens body errors into SDK errors.
        let idle = Instant::now().checked_add(bounds.idle);
        let end = idle.map_or(bounds.deadline, |limit| limit.min(bounds.deadline));
        let finished = state.wrapper.decode.received_finish_reason.is_some();
        let timeout = || status_error(408, HeaderMap::new(), b"Request timed out.");
        match select(pin!(sleep_until(end)), source).await {
            Either::Left(_) => Some(Err(timeout())),
            Either::Right((Some(Err(SdkError::Other { .. })), _)) if finished => None,
            Either::Right((data, _)) => data,
        }
    } else {
        source.await
    };
    let Some(read) = item else {
        // The SDK only delivers blank-line-delimited events. Discard any partial frame.
        state.phase = Phase::Done;
        return Advance::Closing;
    };
    match read.and_then(|bytes| state.parser.push(&bytes).map_err(SdkError::Sse)) {
        Ok(events) => {
            state.pending.extend(events);
            Advance::Next
        }
        Err(error) => Advance::Item(Box::new(Err((state.wrap)(PumpError::Sdk(Box::new(error)))))),
    }
}

pub async fn next_chunk<E>(state: &mut StreamState<E>) -> Option<Item<E>> {
    let wrap = state.wrap;
    loop {
        if state.phase == Phase::Failed {
            return None;
        }
        let item = match advance(state).await {
            Advance::Next => continue,
            Advance::Item(item) => *item,
            Advance::Closing => state
                .wrapper
                .finish()
                .map(|chunk| chunk.map_err(|error| wrapper_error(wrap, error)))?,
        };
        if item.is_err() {
            state.phase = Phase::Failed;
        }
        return Some(item);
    }
}

#[must_use]
pub fn provider_stream<E>(
    provider: &str,
    bytes: ByteStream,
    setup: StreamSetup,
    wrap: fn(PumpError) -> E,
) -> ProviderStream<E>
where
    E: Send + 'static,
{
    let state = pump(provider, bytes, setup, wrap);
    Box::pin(stream::unfold(state, |mut source| async move {
        let item = next_chunk(&mut source).await?;
        Some((item, source))
    }))
}

impl<E> StreamState<E> {
    #[must_use]
    pub fn into_history(self) -> Vec<StreamChunk> {
        // A text delta can carry the finish reason that only the later closing chunk displays.
        let mut chunks = self.wrapper.shaper.chunks;
        let last = chunks
            .iter_mut()
            .rev()
            .find_map(|chunk| chunk.choices.first_mut());
        if let (Some(choice), Some(reason)) = (last, self.wrapper.decode.received_finish_reason) {
            choice.finish_reason = Some(reason);
        }
        chunks
    }

    #[must_use]
    pub fn usage(&self) -> Option<TextUsage> {
        let counts = self.reports.as_ref()?.counts;
        let prompt_tokens = counts.prompt?;
        let completion_tokens = counts.completion?;
        Some(TextUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
        })
    }
}

fn pump<E>(
    provider: &str,
    bytes: ByteStream,
    setup: StreamSetup,
    wrap: fn(PumpError) -> E,
) -> StreamState<E> {
    StreamState {
        limits: None,
        reports: None,
        bytes,
        parser: SseParser::default(),
        pending: VecDeque::new(),
        wrapper: StreamWrapper::new(provider, setup),
        phase: Phase::Reading,
        wrap,
    }
}

pub(crate) fn tracked_stream(
    call: &TextCompletionCall,
    sent: SentCompletion,
    logger: &dyn CompletionLogger,
) -> Result<StreamState<TextCompletionError>, TextCompletionFailure> {
    let SentCompletion::Stream(bytes) = sent else {
        return Err(TextCompletionFailure::invalid(
            "expected a streamed text completion".to_owned(),
        ));
    };
    let setup = stream_setup(&call.context, logger, system_instant, Uuid::new_v4);
    let provider = TEXT_COMPLETION_PROVIDER;
    let mut state = pump(provider, bytes, setup, text_completion_error);
    state.reports = Some(Reports {
        counts: UsageCounts::default(),
        remaining: 4096,
        bytes: TransportLimits::DEFAULT.body_bytes,
    });
    Ok(state)
}

#[must_use]
pub fn completion_stream(bytes: ByteStream, setup: StreamSetup) -> CompletionStream {
    provider_stream(
        TEXT_COMPLETION_PROVIDER,
        bytes,
        setup,
        text_completion_error,
    )
}

// handler.py wraps every iteration failure in OpenAIError, so the text path maps each pump error to ErrorSource.
#[must_use]
pub fn text_completion_error(error: PumpError) -> TextCompletionError {
    let source = match error {
        PumpError::Chunk(source) => ErrorSource::Chunk(source),
        PumpError::Usage(source) => ErrorSource::Serialize(source),
        PumpError::Sdk(source) => ErrorSource::Sdk(source),
    };
    TextCompletionError::wrapped(source)
}
