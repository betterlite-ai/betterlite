use betterlite_http::error::HttpError;
use betterlite_http::proxy::stream::BodyStream;
use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::chunk::{Choice, Chunk, Delta};
use betterlite_provider::a2a_chat::stream::chunk_parser;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

const CHUNK_OBJECT: &str = "chat.completion.chunk";
const DONE: &[u8] = b"[DONE]";
const STOP: &str = "stop";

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

// One read's events, the parser's remainder at EOF, or None once the body fails or an event outgrows the parser
fn read_events(
    parser: &mut SseParser,
    read: Option<Result<Vec<u8>, HttpError>>,
) -> Option<Vec<Vec<u8>>> {
    match read {
        None => Some(parser.finish()),
        Some(Ok(bytes)) => parser
            .push(&bytes)
            .inspect_err(|_too_large| tracing::warn!("an A2A stream event is too large"))
            .ok(),
        Some(Err(_failed)) => {
            tracing::warn!("the A2A stream could not be read");
            None
        }
    }
}

// A2AModelResponseIterator under CustomStreamWrapper: text becomes chunks, a finish event's reason waits for the one terminal chunk at [DONE] or EOF, and an error ends the stream
pub(super) fn agent_chunks(
    mut body: BodyStream,
    id: String,
    model: String,
    created: u64,
) -> BoxStream<'static, Chunk> {
    async_stream::stream! {
        let mut parser = SseParser::default();
        let mut received: Option<String> = None;
        let mut open = true;
        while open {
            let read = body.next().await;
            open = read.is_some();
            let Some(events) = read_events(&mut parser, read) else {
                return;
            };
            for event in events {
                if event.trim_ascii() == DONE {
                    open = false;
                    break;
                }
                // the agent's error text can carry its credentials, so only the status reaches the log
                let Ok(piece) = chunk_parser(&event).inspect_err(|error| {
                    tracing::warn!("the A2A stream answered an error with status {}", error.status_code);
                }) else {
                    return;
                };
                // CustomStreamWrapper stops at the first empty chunk after a finish reason
                if received.is_some() && piece.text.is_empty() {
                    open = false;
                    break;
                }
                if piece.is_finished {
                    received = Some(piece.finish_reason);
                }
                if !piece.text.is_empty() {
                    yield chunk(id.clone(), created, model.clone(), delta(None, Some(piece.text)), None);
                }
            }
        }
        let reason = received.unwrap_or_else(|| STOP.to_owned());
        yield chunk(id, created, model, delta(None, None), Some(reason));
    }
    .boxed()
}
