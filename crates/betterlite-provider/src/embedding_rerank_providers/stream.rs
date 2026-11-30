use std::collections::VecDeque;

use betterlite_context::chat_config_selection::cohere::CohereRoute;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_openai::aleph_alpha::error::AlephAlphaError;
use betterlite_openai::aleph_alpha::lines::LineDecoder;
use betterlite_openai::cohere_streams::{
    CohereIteratorError, CohereStreamVersion, decode_cohere_item,
};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use super::CohereChatDecode;
use crate::operation::OperationResult;
use crate::regional_host_dispatch::gateway::RegionalResult;

// decode_cohere_line refuses a line over 1 MiB, so the reader stops a partial line at the same size
const LINE_LIMIT: usize = 0x0010_0000;

// httpx's aiter_lines feeds LiteLLM one line at a time, so the body is split before each item is decoded
pub(super) fn answer(chat: &CohereChatDecode, response: StreamResponse) -> OperationResult {
    let version = match chat.version {
        CohereRoute::V1 => CohereStreamVersion::V1,
        CohereRoute::V2 => CohereStreamVersion::V2,
    };
    let chunks = chunks(version, response.body_stream());
    let frames = crate::stream_frames::frames(chunks, "cohere_chat", &chat.request, &chat.model);
    OperationResult::Regional(RegionalResult::Stream(frames))
}

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    version: CohereStreamVersion,
    decoder: LineDecoder,
    pending: VecDeque<String>,
    failure: Option<ChunkError>,
    ended: bool,
}

pub(super) fn chunks(
    version: CohereStreamVersion,
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
) -> BoxStream<'static, Result<ProviderChunk, ChunkError>> {
    let source = Source {
        upstream,
        version,
        decoder: LineDecoder::new(LINE_LIMIT),
        pending: VecDeque::new(),
        failure: None,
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
        let line = match next_line(source).await? {
            Ok(line) => line,
            Err(error) => return Some(Err(error)),
        };
        match decoded(source.version, line) {
            Ok(Some(chunk)) => return Some(Ok(chunk)),
            Ok(None) => {}
            Err(error) => return Some(Err(error)),
        }
    }
}

// one line becomes at most one generic chunk, and a line the Cohere decoder reads as no chunk is skipped
fn decoded(
    version: CohereStreamVersion,
    line: String,
) -> Result<Option<ProviderChunk>, ChunkError> {
    let Some(chunk) = decode_cohere_item(version, Ok(Some(line.into_bytes())))? else {
        return Ok(None);
    };
    let converted =
        serde_json::to_value(&chunk).and_then(serde_json::from_value::<GenericChunk>)?;
    Ok(Some(ProviderChunk::Generic(Box::new(converted))))
}

impl Source {
    // reads until a line is ready: each read adds the lines it completed, and the end of the body flushes the last
    async fn fill(&mut self) -> Result<(), ChunkError> {
        while self.pending.is_empty() && !self.ended {
            match self.upstream.next().await {
                Some(Ok(bytes)) => {
                    if let Err(source) = self.decoder.push(&bytes, &mut self.pending) {
                        self.ended = true;
                        self.failure = Some(ChunkError::Line { source });
                    }
                }
                Some(Err(source)) => {
                    self.ended = true;
                    self.failure = Some(ChunkError::Upstream { source });
                }
                None => {
                    self.decoder.flush(&mut self.pending);
                    self.ended = true;
                }
            }
        }
        // the lines a failing read completed come out before the error for the line it left open
        if !self.pending.is_empty() {
            return Ok(());
        }
        match self.failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

async fn next_line(source: &mut Source) -> Option<Result<String, ChunkError>> {
    if let Err(error) = source.fill().await {
        return Some(Err(error));
    }
    source.pending.pop_front().map(Ok)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChunkError {
    #[error("the Cohere stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error("a Cohere stream line could not be read: {source}")]
    Line {
        #[source]
        source: AlephAlphaError,
    },
    #[error(transparent)]
    Chunk(#[from] CohereIteratorError),
    #[error("a Cohere chunk did not fit the generic chunk: {source}")]
    Conversion {
        #[from]
        source: serde_json::Error,
    },
}
