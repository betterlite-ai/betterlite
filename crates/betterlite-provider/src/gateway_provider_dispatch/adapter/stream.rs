use std::io;

use betterlite_http::proxy::StreamResponse;
use betterlite_openai::chat_choices::stream::StreamError::{Chunk, Provider, ToolCallPayload};
use betterlite_openai::compatible_wire::{NEW_ID, system_clock};
use betterlite_openai::{edenai_chat::chunk_parser, stream::SseParser, text_completion_stream};
use futures_util::StreamExt as _;
use http::header::CONTENT_LENGTH;

const DONE: &[u8] = b"data: [DONE]\n\n";

pub(crate) fn with_cost(raw: StreamResponse) -> StreamResponse {
    let (mut head, lease, mut body) = raw.into_parts();
    head.headers_mut().remove(CONTENT_LENGTH);
    let relayed = async_stream::stream! {
        let mut parser = SseParser::provider();
        let mut ended = false;
        while !ended {
            let read = body.next().await;
            ended = read.is_none();
            let events = match read {
                Some(chunk) => chunk
                    .map_err(io::Error::other)
                    .and_then(|bytes| parser.push(&bytes).map_err(io::Error::other)),
                None => Ok(parser.finish()),
            };
            let sent = events.map_or_else(
                |error| vec![Err(error)],
                |found| found.iter().map(Vec::as_slice).flat_map(frame).collect(),
            );
            for framed in sent {
                let more = framed.as_ref().is_ok_and(|bytes| bytes.as_slice() != DONE);
                yield framed;
                if !more {
                    return;
                }
            }
        }
    };
    StreamResponse::from_stream(head, lease, relayed)
}

fn frame(event: &[u8]) -> Vec<io::Result<Vec<u8>>> {
    if event.trim_ascii() == b"[DONE]" {
        return vec![Ok(DONE.to_vec())];
    }
    // _string_to_dict_parser reads a line that is not JSON, a blank one included, as an empty chunk, so joined data lines go one by one
    let Ok(payload) = serde_json::from_slice(event) else {
        let lines = event.split(|byte| *byte == b'\n');
        return lines
            .filter(|line| line.len() < event.len())
            .flat_map(frame)
            .collect();
    };
    let data = match chunk_parser(&payload, NEW_ID, system_clock) {
        Ok(chunk) => serde_json::to_value(&chunk).map(text_completion_stream::without_nulls),
        Err(Provider { .. }) => Ok(payload),
        Err(error @ (Chunk(_) | ToolCallPayload)) => return vec![Err(io::Error::other(error))],
    };
    let json = data
        .and_then(|value| serde_json::to_vec(&value))
        .map_err(io::Error::from);
    vec![json.map(|text| [b"data: ", text.as_slice(), b"\n\n"].concat())]
}
