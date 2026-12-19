mod tests;

use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::SseParser;
use futures_util::StreamExt as _;

use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, StreamFailure, StreamSource,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(super) fn source(answer: ChatStreamAnswer) -> StreamSource {
    let failure = |message: &str| StreamFailure {
        message: message.to_owned(),
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code: None,
        code: None,
        body: None,
        kind: FailureKind::Other,
    };
    let mut body = answer.body;
    let items = async_stream::try_stream! {
        let mut parser = SseParser::default();
        loop {
            let part = body.next().await.transpose()
                .map_err(|_error| failure("the queued chat stream was interrupted"))?;
            let finished = part.is_none();
            let events = match part {
                Some(bytes) => parser.push(&bytes)
                    .map_err(|_error| failure("the queued chat event exceeded the byte limit"))?,
                None => parser.finish(),
            };
            for payload in events {
                // The data generator writes its own terminal frame.
                if payload == b"[DONE]" {
                    return;
                }
                let chunk = serde_json::from_slice(&payload)
                    .map_err(|_error| failure("invalid queued chat chunk"))?;
                yield StreamItem::Chunk(StreamChunk {
                    body: chunk,
                    kind: ChunkKind::ModelStream,
                    hidden: JsonObject::new(),
                });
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
