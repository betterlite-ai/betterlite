use std::collections::VecDeque;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat_choices::stream::{StreamError, chunk_parser as openai_parser};
use betterlite_openai::compatible_wire::{NEW_ID, system_clock};
use betterlite_openai::fireworks_ai_chat::chunk::chunk_parser as fireworks_parser;
use betterlite_openai::groq_chat::error::GroqChatError;
use betterlite_openai::groq_chat::stream::chunk_parser as groq_parser;
use betterlite_openai::stream::{SseError, SseParser};
use betterlite_prompts::arguments::json::Json;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue as StreamJson;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use crate::operation::OperationResult;
use crate::regional_host_dispatch::gateway::RegionalResult;
use crate::stream_frames::frames;

use super::{HostedPlatform, HostedPlatformPrepared};

type Shape = fn(&Json) -> Result<StreamJson, ChunkError>;

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
    shape: Shape,
}

// Perplexity and NVIDIA answer the OpenAI stream untouched; the other four go through their own chunk parsers.
pub(super) fn answer(
    sent: &HostedPlatformPrepared,
    request: &ChatRequest,
    response: StreamResponse,
) -> OperationResult {
    match sent.platform {
        HostedPlatform::Perplexity | HostedPlatform::NvidiaNim => {
            OperationResult::Stream(Box::new(response))
        }
        HostedPlatform::FireworksAi => streamed(sent, request, response, fireworks_shape),
        HostedPlatform::Groq => streamed(sent, request, response, groq_shape),
        HostedPlatform::TogetherAi | HostedPlatform::Cloudflare => {
            streamed(sent, request, response, openai_shape)
        }
    }
}

fn streamed(
    sent: &HostedPlatformPrepared,
    request: &ChatRequest,
    response: StreamResponse,
    shape: Shape,
) -> OperationResult {
    let chunks = chunks(response, shape);
    OperationResult::Regional(RegionalResult::Stream(frames(
        chunks,
        sent.platform.endpoint().slug,
        request,
        &sent.model,
    )))
}

fn chunks(
    response: StreamResponse,
    shape: Shape,
) -> BoxStream<'static, Result<ProviderChunk, ChunkError>> {
    let source = Source {
        upstream: response.body_stream(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        shape,
    };
    stream::unfold(source, |mut state| async move {
        let chunk = next_chunk(&mut state).await;
        chunk.map(|chunk| (chunk, state))
    })
    .boxed()
}

async fn next_chunk(source: &mut Source) -> Option<Result<ProviderChunk, ChunkError>> {
    while source.pending.is_empty() {
        match source.upstream.next().await {
            Some(Ok(bytes)) => match source.parser.push(&bytes) {
                Ok(events) => source.pending.extend(events),
                Err(error) => return Some(Err(ChunkError::Sse { source: error })),
            },
            Some(Err(error)) => return Some(Err(ChunkError::Upstream { source: error })),
            None => {
                source.pending.extend(source.parser.finish());
                if source.pending.is_empty() {
                    return None;
                }
            }
        }
    }
    let event = source.pending.pop_front()?;
    if event.as_slice() == "[DONE]".as_bytes() {
        return None;
    }
    let parsed = match serde_json::from_slice::<Json>(&event) {
        Ok(parsed) => parsed,
        Err(error) => return Some(Err(ChunkError::Json { source: error })),
    };
    Some((source.shape)(&parsed).map(|json| ProviderChunk::Json(Box::new(json))))
}

// FireworksChunk: the base reply with the hidden params the Fireworks handler lifts to the chunk's top level.
fn fireworks_shape(event: &Json) -> Result<StreamJson, ChunkError> {
    let value = serde_json::to_value(event).map_err(|source| ChunkError::Json { source })?;
    let chunk = fireworks_parser(&value, NEW_ID, system_clock)?;
    let serialized = serde_json::to_value(&chunk).map_err(|source| ChunkError::Json { source })?;
    serde_json::from_value(serialized).map_err(|source| ChunkError::Json { source })
}

// GroqChatCompletionStreamingHandler.chunk_parser: the Groq error probe, then the base chunk shape.
fn groq_shape(event: &Json) -> Result<StreamJson, ChunkError> {
    let value = serde_json::to_value(event).map_err(|source| ChunkError::Json { source })?;
    let chunk = groq_parser(&value, NEW_ID, system_clock)?;
    let serialized = serde_json::to_value(&chunk).map_err(|source| ChunkError::Json { source })?;
    serde_json::from_value(serialized).map_err(|source| ChunkError::Json { source })
}

// Together and Cloudflare stream the OpenAI chunk shape unchanged.
fn openai_shape(event: &Json) -> Result<StreamJson, ChunkError> {
    let value = serde_json::to_value(event).map_err(|source| ChunkError::Json { source })?;
    let chunk = openai_parser(&value, NEW_ID, system_clock)?;
    let serialized = serde_json::to_value(&chunk).map_err(|source| ChunkError::Json { source })?;
    serde_json::from_value(serialized).map_err(|source| ChunkError::Json { source })
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChunkError {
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
    #[error("the provider stream chunk is not valid JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Chunk(#[from] StreamError),
    #[error(transparent)]
    Groq(#[from] GroqChatError),
}
