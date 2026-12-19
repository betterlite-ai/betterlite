use std::collections::VecDeque;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_openai::gigachat_stream::{StreamError, StreamEvent, chunk_parser};
use betterlite_openai::gigachat_utils::UuidIds;
use betterlite_openai::stream::{SseError, SseParser};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: SseParser,
    pending: VecDeque<Vec<u8>>,
}

// GigaChat's own SSE events, each turned into the GenericChunk the shared stream wrapper shapes.
pub(super) fn chunks(
    response: StreamResponse,
) -> BoxStream<'static, Result<ProviderChunk, ChunkError>> {
    let source = Source {
        upstream: response.body_stream(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
    };
    stream::unfold(source, |mut state| async move {
        let item = next_chunk(&mut state).await;
        item.map(|chunk| (chunk, state))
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
    match chunk_parser(&event, &UuidIds) {
        Ok(StreamEvent::Chunk(chunk)) => Some(Ok(ProviderChunk::Generic(chunk))),
        Ok(StreamEvent::Done) => None,
        Err(error) => Some(Err(ChunkError::Chunk(error))),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChunkError {
    #[error("the GigaChat stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error("the GigaChat stream is not valid server-sent events: {source}")]
    Sse {
        #[source]
        source: SseError,
    },
    #[error(transparent)]
    Chunk(#[from] StreamError),
}
