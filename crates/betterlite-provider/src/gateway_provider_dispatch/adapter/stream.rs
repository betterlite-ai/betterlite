use std::io;

use betterlite_http::proxy::StreamResponse;
use betterlite_openai::chat_choices::stream::StreamError::{Chunk, Provider, ToolCallPayload};
use betterlite_openai::compatible_wire::{NEW_ID, system_clock};
use betterlite_openai::{edenai_chat::chunk_parser, stream::SseParser};
use futures_util::StreamExt as _;
use http::header::CONTENT_LENGTH;

// The usage accumulator reads raw frames before the gateway's generic chunk projection.
pub(super) fn with_cost(raw: StreamResponse) -> StreamResponse {
    let (mut head, lease, mut body) = raw.into_parts();
    head.headers_mut().remove(CONTENT_LENGTH);
    let frames = async_stream::try_stream! {
        let mut parser = SseParser::default();
        while let Some(bytes) = body.next().await {
            for event in parser.push(&bytes.map_err(io::Error::other)?).map_err(io::Error::other)? {
                yield frame(&event)?;
                if event == b"[DONE]" {
                    return;
                }
            }
        }
        for event in parser.finish() {
            yield frame(&event)?;
        }
    };
    StreamResponse::from_stream(head, lease, frames)
}

fn frame(event: &[u8]) -> io::Result<Vec<u8>> {
    if event == b"[DONE]" {
        return Ok(b"data: [DONE]\n\n".to_vec());
    }
    let data = match chunk_parser(&serde_json::from_slice(event)?, NEW_ID, system_clock) {
        Ok(chunk) => serde_json::to_vec(&chunk)?,
        Err(Provider { .. }) => event.to_vec(),
        Err(error @ (Chunk(_) | ToolCallPayload)) => return Err(io::Error::other(error)),
    };
    Ok([b"data: ", data.as_slice(), b"\n\n"].concat())
}
