use std::future::ready;

use betterlite_http::proxy::stream::BodyStream;
use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::chunk::{Choice, Chunk, Delta};
use betterlite_provider::a2a_chat::stream::chunk_parser;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use jiff::Timestamp;

const CHUNK_OBJECT: &str = "chat.completion.chunk";

pub(super) fn chunk(
    id: String,
    created: u64,
    model: String,
    delta: Delta,
    finish_reason: Option<String>,
) -> Chunk {
    Chunk {
        id,
        object: CHUNK_OBJECT.to_owned(),
        created,
        model,
        choices: vec![Choice {
            index: 0,
            delta,
            finish_reason,
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    }
}

pub(super) const fn delta(role: Option<String>, content: Option<String>) -> Delta {
    Delta {
        role,
        content,
        refusal: None,
        tool_calls: None,
        function_call: None,
        reasoning_content: None,
        thinking_blocks: None,
    }
}

// A2AModelResponseIterator over the SSE body: an event with text or a finish becomes one chunk, and a read or JSON-RPC error ends the stream
pub(super) fn agent_chunks(body: BodyStream, id: String, name: &str) -> BoxStream<'static, Chunk> {
    let created = u64::try_from(Timestamp::now().as_second()).unwrap_or(0);
    let model = name.to_owned();
    body.scan(SseParser::default(), |parser, read| {
        let events = read
            .inspect_err(|error| tracing::warn!(%error, "the A2A stream could not be read"))
            .ok()
            .and_then(|bytes| {
                let pushed = parser.push(&bytes);
                pushed
                    .inspect_err(|error| tracing::warn!(%error, "an A2A event is too large"))
                    .ok()
            });
        ready(events)
    })
    .flat_map(stream::iter)
    .map(|event| chunk_parser(&event))
    .take_while(|parsed| {
        let failed = parsed.as_ref().err();
        if let Some(error) = failed {
            tracing::warn!(%error, "the A2A stream answered an error");
        }
        ready(failed.is_none())
    })
    .filter_map(move |parsed| {
        let piece = parsed
            .ok()
            .filter(|parsed_piece| parsed_piece.is_finished || !parsed_piece.text.is_empty());
        ready(piece.map(|kept| {
            let finish = kept.is_finished.then_some(kept.finish_reason);
            chunk(
                id.clone(),
                created,
                model.clone(),
                delta(None, Some(kept.text)),
                finish,
            )
        }))
    })
    .boxed()
}
