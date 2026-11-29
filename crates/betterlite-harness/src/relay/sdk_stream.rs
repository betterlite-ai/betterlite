mod tests;

use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::encode::{Chunk, EncodeError, encode_chunk, stream_trailer};
use crate::endpoint::errors::Failure;
use crate::endpoint::route::Route;
use crate::relay::ReplyStream;
use crate::relay::StreamRecorder;
use crate::relay::sdk::{SdkCallError, SdkChunk};

pub(crate) fn stream_reply(
    route: Route,
    mut source: BoxStream<'static, Result<SdkChunk, SdkCallError>>,
    mut recorder: StreamRecorder,
) -> ReplyStream {
    async_stream::stream! {
        while let Some(next) = source.next().await {
            let chunk = match next {
                Ok(chunk) => chunk,
                Err(error) => {
                    yield Ok(error_event(&recorder.endpoint, &sdk_failure(error)));
                    return;
                }
            };
            let encoded = match encode(&chunk, route) {
                Ok(encoded) => encoded,
                Err(failure) => {
                    yield Ok(error_event(&recorder.endpoint, &failure));
                    return;
                }
            };
            recorder.observe(&encoded);
            yield Ok(Bytes::from(encoded));
        }
        if let Some(trailer) = stream_trailer(route) {
            yield Ok(Bytes::from_static(trailer));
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
    encode_chunk(route, borrowed).map_err(|error| encode_failure(&error))
}

fn encode_failure(error: &EncodeError) -> Failure {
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
