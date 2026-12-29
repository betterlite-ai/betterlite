use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_http::proxy::limits::TransportLimits;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup as WrapperStreamSetup, StreamWrapper, WrapperError,
};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use futures_util::{Stream, StreamExt as _, stream};

use super::call::{SentCompletion, TextCompletionCall};
use super::error::{ErrorSource, TextCompletionError, TextCompletionFailure};
use super::logging::CompletionLogger;
use super::sdk::{ByteStream, SdkError};
use super::stream_setup;
use crate::stream::SseParser;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_usage_assembly::accumulate::{UsageCounts, absorb_usage_counts};
use betterlite_streaming::streamed_response_assembly::response::TextUsage;
use uuid::Uuid;

// clippy::pub_use is denied and no expect may be added, so an alias keeps the moved type nameable here
pub type StreamSetup = WrapperStreamSetup;

// The provider name completion_stream shapes its chunks under.
pub const TEXT_COMPLETION_PROVIDER: &str = "text-completion-openai";

pub type ProviderStream<E> = Pin<Box<dyn Stream<Item = Result<StreamChunk, E>> + Send>>;

// The OpenAI SDK stops after the [DONE] event, so later payloads are never shaped
pub type CompletionStream = ProviderStream<TextCompletionError>;

// What the pump can meet while it reads: a chunk it cannot shape, usage it cannot write, or a byte read that failed.
#[derive(Debug)]
pub enum PumpError {
    Chunk(ProviderChunkError),
    Usage(serde_json::Error),
    Sdk(Box<SdkError>),
}

pub struct StreamState<E> {
    reports: Option<Reports>,
    disconnected: Option<Arc<AtomicBool>>,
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

fn provider_chunk(
    payload: &[u8],
    reports: Option<&mut Reports>,
) -> Result<ProviderChunk, PumpError> {
    let value: JsonValue = serde_json::from_slice(payload)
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
            history.bytes = history.bytes.checked_sub(payload.len()).ok_or_else(limit)?;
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
// None means the payload shaped no chunk and the next one is read; Some carries the item to yield.
fn process_payload<E>(state: &mut StreamState<E>, payload: &[u8]) -> Option<Item<E>> {
    let wrap = state.wrap;
    let chunk = match provider_chunk(payload, state.reports.as_mut()) {
        Ok(chunk) => chunk,
        Err(error) => return Some(Err(wrap(error))),
    };
    let index = state.wrapper.shaper.chunks.len();
    let item = state
        .wrapper
        .push(&chunk)
        .map_err(|error| wrapper_error(wrap, error))
        .transpose();
    // The text decoder keeps only totals, but assembly also reads token details and cost.
    if state.disconnected.is_some()
        && let Some(record) = state.wrapper.shaper.chunks.get_mut(index)
        && record.usage.is_some()
    {
        match chunk.openai_chunk() {
            Ok(raw) => record.usage = raw.usage,
            Err(error) => return Some(Err(wrap(PumpError::Chunk(error)))),
        }
    }
    item
}
// A read without complete events still advances the byte stream.
fn absorb<E>(state: &mut StreamState<E>, read: Result<Vec<u8>, SdkError>) -> Result<(), E> {
    let wrap = state.wrap;
    let bytes = read.map_err(|error| wrap(PumpError::Sdk(Box::new(error))))?;
    let events = state
        .parser
        .push(&bytes)
        .map_err(|error| wrap(PumpError::Sdk(Box::new(SdkError::Sse(error)))))?;
    state.pending.extend(events);
    Ok(())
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
    let input = state.bytes.next().await;
    let disconnect = state.disconnected.as_deref();
    let stopped = state.wrapper.decode.received_finish_reason.is_some();
    let lost = disconnect.is_some_and(|flag| flag.load(Ordering::Relaxed));
    let Some(read) = input.filter(|_| !(stopped && lost)) else {
        // The SDK only delivers blank-line-delimited events. Discard any partial frame.
        state.phase = Phase::Done;
        return Advance::Closing;
    };
    match absorb(state, read) {
        Ok(()) => Advance::Next,
        Err(error) => Advance::Item(Box::new(Err(error))),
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
// The one SSE loop both the text completion and the Azure chat streams run; wrap builds each path's error.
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
    pub fn into_history(self) -> (Vec<StreamChunk>, i64) {
        // A text delta can carry the finish reason that only the later closing chunk displays.
        let mut chunks = self.wrapper.shaper.chunks;
        let mut reverse = chunks.iter_mut().rev();
        let last = reverse.find_map(|chunk| chunk.choices.first_mut());
        if let (Some(choice), Some(reason)) = (last, self.wrapper.decode.received_finish_reason) {
            choice.finish_reason = Some(reason);
        }
        (chunks, (self.wrapper.shaper.now)().seconds)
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
        reports: None,
        disconnected: None,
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
    disconnected: Option<Arc<AtomicBool>>,
) -> Result<StreamState<TextCompletionError>, TextCompletionFailure> {
    let SentCompletion::Stream(bytes) = sent else {
        return Err(TextCompletionFailure::invalid(
            "expected a streamed text completion".to_owned(),
        ));
    };
    let setup = stream_setup(&call.context, logger, system_instant, Uuid::new_v4);
    let provider = TEXT_COMPLETION_PROVIDER;
    let mut state = pump(provider, bytes, setup, text_completion_error);
    state.disconnected = disconnected;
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
