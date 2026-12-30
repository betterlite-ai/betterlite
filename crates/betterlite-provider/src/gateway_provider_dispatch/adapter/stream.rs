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
        let mut parser = SseParser::default();
        while let Some(read) = body.next().await {
            let step = read
                .map_err(io::Error::other)
                .and_then(|bytes| parser.push(&bytes).map_err(io::Error::other))
                .and_then(|events| frames(events.iter().map(Vec::as_slice)));
            let finished = !matches!(&step, Ok(sent) if !sent.ends_with(DONE));
            yield step;
            if finished {
                return;
            }
        }
        yield frames(parser.finish().iter().map(Vec::as_slice));
    };
    StreamResponse::from_stream(head, lease, relayed)
}

// LiteLLM reads its lines one by one and stops at the end marker
fn frames<'part, Parts>(parts: Parts) -> io::Result<Vec<u8>>
where
    Parts: IntoIterator<Item = &'part [u8]>,
{
    let mut framed = Vec::new();
    for part in parts {
        framed.extend(frame(part)?);
        if framed.ends_with(DONE) {
            break;
        }
    }
    Ok(framed)
}

fn frame(event: &[u8]) -> io::Result<Vec<u8>> {
    if event.trim_ascii() == b"[DONE]" {
        return Ok(DONE.to_vec());
    }
    // _string_to_dict_parser reads a line that is not JSON, a blank one included, as an empty chunk, so joined data lines go one by one
    let Ok(payload) = serde_json::from_slice(event) else {
        let lines = event.split(|byte| *byte == b'\n');
        return frames(lines.filter(|line| line.len() < event.len()));
    };
    let data = match chunk_parser(&payload, NEW_ID, system_clock) {
        Ok(chunk) => text_completion_stream::without_nulls(serde_json::to_value(&chunk)?),
        Err(Provider { .. }) => payload,
        Err(error @ (Chunk(_) | ToolCallPayload)) => return Err(io::Error::other(error)),
    };
    Ok([b"data: ", serde_json::to_vec(&data)?.as_slice(), b"\n\n"].concat())
}
