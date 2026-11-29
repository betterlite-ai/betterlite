mod tests;

use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::encode::{Chunk, EncodeError, encode_chunk, stream_trailer};
use crate::endpoint::errors::Failure;
use crate::endpoint::route::Route;
use crate::endpoint::sse::SSEUsageParser;
use crate::relay::sdk::{SdkCallError, SdkChunk};
use crate::relay::{RecordGate, ReplyStream, StreamRecorder};

pub(crate) fn stream_reply(
    endpoint: Arc<ModelEndpoint>,
    route: Route,
    source: BoxStream<'static, Result<SdkChunk, SdkCallError>>,
    model: Option<String>,
) -> ReplyStream {
    let recorder = stream_recorder(Arc::clone(&endpoint), model);
    relayed_stream(endpoint, route, source, recorder)
}

fn stream_recorder(endpoint: Arc<ModelEndpoint>, model: Option<String>) -> StreamRecorder {
    StreamRecorder {
        endpoint,
        model,
        parser: SSEUsageParser::default(),
        collected: Vec::new(),
        is_sse: true,
        cost: None,
        gate: RecordGate::Always,
    }
}

fn relayed_stream(
    endpoint: Arc<ModelEndpoint>,
    route: Route,
    mut source: BoxStream<'static, Result<SdkChunk, SdkCallError>>,
    mut recorder: StreamRecorder,
) -> ReplyStream {
    async_stream::stream! {
        loop {
            match source.next().await {
                None => {
                    if let Some(trailer) = stream_trailer(route) {
                        yield Ok(Bytes::from_static(trailer));
                    }
                    break;
                }
                Some(Ok(chunk)) => {
                    let encoded = match encode(&chunk, route) {
                        Ok(encoded) => encoded,
                        Err(failure) => {
                            yield Ok(error_event(&endpoint, &failure));
                            break;
                        }
                    };
                    recorder.observe(&encoded);
                    yield Ok(Bytes::from(encoded));
                }
                Some(Err(error)) => {
                    yield Ok(error_event(&endpoint, &sdk_failure(error)));
                    break;
                }
            }
        }
    }
    .boxed()
}

fn encode(chunk: &SdkChunk, route: Route) -> Result<Vec<u8>, Failure> {
    let borrowed = match chunk {
        SdkChunk::Bytes(bytes) => Chunk::Bytes(bytes.as_ref()),
        SdkChunk::Text(text) => Chunk::Text(text.as_str()),
        SdkChunk::Json(object) => Chunk::Json(object),
    };
    encode_chunk(route, borrowed).map_err(encode_failure)
}

fn encode_failure(error: EncodeError) -> Failure {
    Failure {
        error_type: String::from("TypeError"),
        message: error.to_string(),
        status: None,
    }
}

fn sdk_failure(error: SdkCallError) -> Failure {
    Failure {
        error_type: error.error_type,
        message: error.message,
        status: error.status,
    }
}

fn error_event(endpoint: &ModelEndpoint, failure: &Failure) -> Bytes {
    let reply = endpoint.error(failure, None);
    let data = serde_json::to_string(&reply.body).unwrap_or_else(|_error| {
        String::from(r#"{"error":{"type":"SDKError","message":"the SDK stream failed"}}"#)
    });
    Bytes::from(format!("event: error\ndata: {data}\n\n"))
}
