use std::{io, str::FromStr as _};

use betterlite_http::proxy::StreamResponse;
use betterlite_openai::{edenai_common::reported_cost, stream::SseParser};
use futures_util::StreamExt as _;
use http::header::CONTENT_LENGTH;
use serde_json::{Number, Value};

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
    let mut chunk: Value = serde_json::from_slice(event)?;
    if let Some(cost) = reported_cost(&chunk)
        && let Some(Value::Object(usage)) = chunk.get_mut("usage")
        && let Ok(number) = Number::from_str(&cost.normalize().to_string())
    {
        usage.insert("cost".to_owned(), Value::Number(number));
    }
    let mut encoded = b"data: ".to_vec();
    serde_json::to_writer(&mut encoded, &chunk)?;
    encoded.extend_from_slice(b"\n\n");
    Ok(encoded)
}
