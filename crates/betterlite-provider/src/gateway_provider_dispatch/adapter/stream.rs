use std::io;

use betterlite_http::proxy::StreamResponse;
use betterlite_openai::chat_choices::stream::StreamError::{Chunk, Provider, ToolCallPayload};
use betterlite_openai::compatible_wire::{NEW_ID, system_clock};
use betterlite_openai::{edenai_chat::chunk_parser, stream::SseParser, text_completion_stream};
use futures_util::StreamExt as _;
use http::header::CONTENT_LENGTH;

pub(super) fn with_cost(raw: StreamResponse) -> StreamResponse {
    let (mut head, lease, mut body) = raw.into_parts();
    head.headers_mut().remove(CONTENT_LENGTH);
    let frames = async_stream::try_stream! {
        let mut parser = SseParser::default();
        while let Some(bytes) = body.next().await {
            for event in parser.push(&bytes.map_err(io::Error::other)?).map_err(io::Error::other)? {
                yield frame(&event)?;
                if event.trim_ascii() == b"[DONE]" {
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
    if event.trim_ascii() == b"[DONE]" {
        return Ok(b"data: [DONE]\n\n".to_vec());
    }
    // LiteLLM's _string_to_dict_parser reads text that is not JSON, a blank event included, as an empty chunk
    let Ok(payload) = serde_json::from_slice(event) else {
        return Ok(Vec::new());
    };
    let data = match chunk_parser(&payload, NEW_ID, system_clock) {
        Ok(chunk) => text_completion_stream::without_nulls(serde_json::to_value(&chunk)?),
        Err(Provider { .. }) => payload,
        Err(error @ (Chunk(_) | ToolCallPayload)) => return Err(io::Error::other(error)),
    };
    Ok([b"data: ", serde_json::to_vec(&data)?.as_slice(), b"\n\n"].concat())
}
