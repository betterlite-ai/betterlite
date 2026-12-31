mod tests;

use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::StreamReadError;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::{SseError, SseParser};
use futures_util::StreamExt as _;
use thiserror::Error;

use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, StreamFailure, StreamSource,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

#[derive(Debug, Error)]
enum FrameError {
    #[error("the queued chat stream was interrupted")]
    Interrupted(#[from] StreamReadError),
    #[error("the queued chat event exceeded the byte limit")]
    Oversized(#[from] SseError),
    #[error("invalid queued chat chunk")]
    Malformed(#[from] serde_json::Error),
}

impl From<FrameError> for StreamFailure {
    fn from(error: FrameError) -> Self {
        Self {
            message: error.to_string(),
            error_type: FailureType::Missing,
            param: FailureParam::Missing,
            status_code: None,
            code: None,
            body: None,
            kind: FailureKind::Other,
        }
    }
}

fn events(
    parser: &mut SseParser,
    part: Option<Result<Vec<u8>, StreamReadError>>,
) -> Result<Vec<Vec<u8>>, FrameError> {
    match part.transpose()? {
        Some(bytes) => Ok(parser.push(&bytes)?),
        None => Ok(parser.finish()),
    }
}

pub(super) fn source(answer: ChatStreamAnswer) -> StreamSource {
    let mut body = answer.body;
    let items = async_stream::stream! {
        let mut parser = SseParser::default();
        loop {
            let part = body.next().await;
            let finished = part.is_none();
            let batch = match events(&mut parser, part) {
                Ok(batch) => batch,
                Err(error) => {
                    yield Err(StreamFailure::from(error));
                    return;
                }
            };
            for payload in batch {
                // The data generator writes its own terminal frame.
                if payload == b"[DONE]" {
                    return;
                }
                match serde_json::from_slice(&payload) {
                    Ok(chunk) => yield Ok(StreamItem::Chunk(StreamChunk {
                        body: chunk,
                        kind: ChunkKind::ModelStream,
                        hidden: JsonObject::new(),
                    })),
                    Err(error) => {
                        yield Err(StreamFailure::from(FrameError::Malformed(error)));
                        return;
                    }
                }
            }
            if finished {
                break;
            }
        }
    };
    StreamSource {
        items: items.boxed(),
        hidden: JsonObject::new(),
        snapshot: None,
    }
}
