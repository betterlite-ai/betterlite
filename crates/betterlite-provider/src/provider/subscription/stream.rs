use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chatgpt::chat::normalizer::ChatGptToolCallNormalizer;
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_openai::stream::{SseError, SseParser};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_usage_assembly::wire::{Chunk as BillingChunk, UsageSlot};
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream, Stream};

use crate::operation::{ChatOperation, OperationResult};
use crate::regional_host_dispatch::gateway::RegionalResult;
use crate::stream_frames::frames;

// A ChatGPT stream is parsed, normalized and shaped before it reaches the client, as the custom handler does.
pub(super) fn answer(operation: &ChatOperation, response: StreamResponse) -> OperationResult {
    let usage = if operation.request.retain_stream_usage {
        UsageMode::Billing
    } else if uses_usage(&operation.request) {
        UsageMode::Requested
    } else {
        UsageMode::Omit
    };
    let source = Source {
        upstream: response.body_stream(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        model: operation.model.clone(),
        usage,
        failure: None,
        done: false,
    };
    let chunks = chunks(ChatGptToolCallNormalizer::from(source));
    OperationResult::Regional(RegionalResult::Stream(frames(
        chunks,
        "chatgpt",
        &operation.request,
        &operation.model,
    )))
}

pub(super) fn uses_usage(request: &ChatRequest) -> bool {
    request
        .stream_options
        .as_ref()
        .is_some_and(|options| options.include_usage == Some(true))
}

// The normalizer drops a repeated tool id; a parse failure after it ends reaches the wrapper as a stream failure.
fn chunks(
    normalizer: ChatGptToolCallNormalizer<Source>,
) -> BoxStream<'static, Result<ProviderChunk, StreamFailure>> {
    stream::unfold((normalizer, false), |(mut tool_calls, failed)| async move {
        if failed {
            return None;
        }
        let Some(chunk) = StreamExt::next(&mut tool_calls).await else {
            let failure = tool_calls.source.failure.take();
            return failure.map(|error| (Err(error), (tool_calls, true)));
        };
        Some((shape(&chunk), (tool_calls, false)))
    })
    .boxed()
}

enum UsageMode {
    Omit,
    Requested,
    Billing,
}

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
    model: String,
    usage: UsageMode,
    failure: Option<StreamFailure>,
    done: bool,
}

impl Stream for Source {
    type Item = Chunk;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Chunk>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            if let Some(poll) = this.step(cx) {
                return poll;
            }
        }
    }
}

impl Source {
    // One queued event, else one read from the upstream; None sends the caller round the poll loop again.
    fn step(&mut self, cx: &mut Context<'_>) -> Option<Poll<Option<Chunk>>> {
        let Some(event) = self.pending.pop_front() else {
            return self.read_upstream(cx);
        };
        self.event(&event)
    }

    // A null event ends the stream, and an event that carries no chunk leaves the loop to the next one.
    fn event(&mut self, event: &[u8]) -> Option<Poll<Option<Chunk>>> {
        if event == b"[DONE]".as_slice() {
            self.done = true;
            return Some(Poll::Ready(None));
        }
        let include_usage = matches!(self.usage, UsageMode::Requested | UsageMode::Billing);
        let mut chunk = match Chunk::parse(event, &self.model, include_usage) {
            Ok(parsed) => parsed?,
            Err(source) => {
                self.failure = Some(StreamFailure::Chunk { source });
                self.done = true;
                return Some(Poll::Ready(None));
            }
        };
        // ChatUsage skips extensions, so restore the reported cost before tool normalization.
        if let Some(usage) = &mut chunk.usage
            && let Ok(billing) = serde_json::from_slice::<BillingChunk>(event)
            && let UsageSlot::Key(Some(record)) = billing.usage
        {
            if matches!(self.usage, UsageMode::Billing)
                && record.completion_tokens_details.is_none()
            {
                usage.completion_tokens_details = None;
            }
            if let Some(amount) = record.cost
                && let Ok(cost) = serde_json::to_value(decimal_json(amount))
            {
                usage.passthrough.insert(String::from("cost"), cost);
            }
        }
        Some(Poll::Ready(Some(chunk)))
    }

    // The parser's tail can hold events after the last read, so an ended upstream loops back to them.
    fn read_upstream(&mut self, cx: &mut Context<'_>) -> Option<Poll<Option<Chunk>>> {
        match self.upstream.poll_next_unpin(cx) {
            Poll::Ready(Some(Ok(bytes))) => match self.parser.push(&bytes) {
                Ok(events) => {
                    self.pending.extend(events);
                    None
                }
                Err(source) => {
                    self.failure = Some(StreamFailure::Sse { source });
                    self.done = true;
                    Some(Poll::Ready(None))
                }
            },
            Poll::Ready(Some(Err(source))) => {
                self.failure = Some(StreamFailure::Upstream { source });
                self.done = true;
                Some(Poll::Ready(None))
            }
            Poll::Ready(None) => {
                self.pending.extend(self.parser.finish());
                if self.pending.is_empty() {
                    self.done = true;
                    return Some(Poll::Ready(None));
                }
                None
            }
            Poll::Pending => Some(Poll::Pending),
        }
    }
}

fn shape(chunk: &Chunk) -> Result<ProviderChunk, StreamFailure> {
    let value = serde_json::to_value(chunk).map_err(|source| StreamFailure::Json { source })?;
    let shaped = serde_json::from_value(value).map_err(|source| StreamFailure::Json { source })?;
    Ok(ProviderChunk::Json(Box::new(shaped)))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StreamFailure {
    #[error("the provider stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error("the provider stream is not valid server-sent events: {source}")]
    Sse {
        #[source]
        source: SseError,
    },
    #[error("the provider stream chunk is invalid: {source}")]
    Chunk {
        #[source]
        source: ChunkError,
    },
    #[error("the provider stream chunk could not be shaped: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
}
