use std::collections::VecDeque;

use betterlite_context::chat_config_selection::cohere::CohereRoute;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_openai::cohere_streams::{
    CohereChunk, CohereIteratorError, CohereStreamVersion, decode_cohere_item,
};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use super::CohereChatDecode;
use crate::operation::OperationResult;
use crate::regional_host_dispatch::gateway::RegionalResult;

// httpx's aiter_lines feeds LiteLLM one line at a time, so the body is split before each item is decoded
pub(super) fn answer(chat: &CohereChatDecode, response: StreamResponse) -> OperationResult {
    let version = match chat.version {
        CohereRoute::V1 => CohereStreamVersion::V1,
        CohereRoute::V2 => CohereStreamVersion::V2,
    };
    let chunks = chunks(version, response);
    let frames = crate::stream_frames::frames(chunks, "cohere_chat", &chat.request, &chat.model);
    OperationResult::Regional(RegionalResult::Stream(frames))
}

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    version: CohereStreamVersion,
    pending: VecDeque<Vec<u8>>,
    carry: Vec<u8>,
    ended: bool,
}

fn chunks(
    version: CohereStreamVersion,
    response: StreamResponse,
) -> BoxStream<'static, Result<ProviderChunk, ChunkError>> {
    let source = Source {
        upstream: response.body_stream(),
        version,
        pending: VecDeque::new(),
        carry: Vec::new(),
        ended: false,
    };
    stream::unfold(source, |mut state| async move {
        let item = next_chunk(&mut state).await;
        item.map(|chunk| (chunk, state))
    })
    .boxed()
}

async fn next_chunk(source: &mut Source) -> Option<Result<ProviderChunk, ChunkError>> {
    loop {
        let line = match next_line(source).await {
            Some(Ok(line)) => line,
            Some(Err(error)) => return Some(Err(error)),
            None => return None,
        };
        match decode_cohere_item(source.version, Ok(Some(line))) {
            Ok(Some(chunk)) => match provider_chunk(chunk) {
                Ok(parsed) => return Some(Ok(parsed)),
                Err(error) => return Some(Err(error)),
            },
            Ok(None) => {}
            Err(error) => return Some(Err(ChunkError::Chunk(error))),
        }
    }
}

async fn next_line(source: &mut Source) -> Option<Result<Vec<u8>, ChunkError>> {
    loop {
        if let Some(line) = source.pending.pop_front() {
            return Some(Ok(line));
        }
        if source.ended {
            if source.carry.is_empty() {
                return None;
            }
            let mut line = std::mem::take(&mut source.carry);
            trim_carriage(&mut line);
            return Some(Ok(line));
        }
        match source.upstream.next().await {
            Some(Ok(bytes)) => {
                source.carry.extend_from_slice(&bytes);
                split_lines(&mut source.carry, &mut source.pending);
            }
            Some(Err(error)) => return Some(Err(ChunkError::Upstream { source: error })),
            None => source.ended = true,
        }
    }
}

fn split_lines(carry: &mut Vec<u8>, pending: &mut VecDeque<Vec<u8>>) {
    while let Some(position) = carry.iter().position(|byte| *byte == b'\n') {
        let mut line: Vec<u8> = carry.drain(..=position).collect();
        line.pop();
        trim_carriage(&mut line);
        pending.push_back(line);
    }
}

fn trim_carriage(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\r') {
        line.pop();
    }
}

// both chunks carry the same seven fields, so serde is the whole conversion
fn provider_chunk(chunk: CohereChunk) -> Result<ProviderChunk, ChunkError> {
    let parsed: GenericChunk = serde_json::from_value(serde_json::to_value(&chunk)?)?;
    Ok(ProviderChunk::Generic(Box::new(parsed)))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChunkError {
    #[error("the Cohere stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error(transparent)]
    Chunk(#[from] CohereIteratorError),
    #[error("a Cohere chunk did not fit the generic chunk: {source}")]
    Conversion {
        #[from]
        source: serde_json::Error,
    },
}
