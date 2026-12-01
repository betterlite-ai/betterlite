use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_agentic_stream::events::{SseEvent, parse_sse_events};
use betterlite_core::api::messages_agentic_stream::is_server_fulfilled_tool_leak_error;
use betterlite_core::api::messages_sse_events::chunk::{
    ChunkFlag, MessagesStreamError, native_error_status,
};
use betterlite_core::api::messages_sse_events::decode_messages_sse_chunk;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

// Router.MAX_BUFFERED_PRE_CONTENT_ANTHROPIC_CHUNKS
pub const MAX_BUFFERED_PRE_CONTENT_ANTHROPIC_CHUNKS: usize = 200;

// LiteLLM's byte helpers read a chunk without a size limit; the provider transport bounds it first.
const CLASSIFY_LIMITS: ApiLimits = ApiLimits {
    max_json_bytes: usize::MAX,
    max_event_bytes: usize::MAX,
    max_items: usize::MAX,
};

// is_anthropic_ping_chunk: a chunk made only of whole keepalive frames, so it can pass a held lifecycle.
#[must_use]
pub fn is_ping_chunk(chunk: &[u8]) -> bool {
    decode_messages_sse_chunk(chunk, &CLASSIFY_LIMITS)
        .is_ok_and(|decoded| decoded.flags.contains(&ChunkFlag::Ping))
}

// is_anthropic_content_delta_chunk: real generated output, unlike a lifecycle or keepalive frame.
#[must_use]
pub fn is_content_delta_chunk(chunk: &[u8]) -> bool {
    decode_messages_sse_chunk(chunk, &CLASSIFY_LIMITS)
        .is_ok_and(|decoded| decoded.flags.contains(&ChunkFlag::ContentDelta))
}

// _anthropic_stream_commits_now: content, or the pre-content buffer already at its cap, commits the primary.
#[must_use]
pub fn commits_now(chunk: &[u8], has_generated_content: bool, buffered_chunk_count: usize) -> bool {
    if has_generated_content {
        return false;
    }
    is_content_delta_chunk(chunk)
        || buffered_chunk_count >= MAX_BUFFERED_PRE_CONTENT_ANTHROPIC_CHUNKS
}

// parse_anthropic_error_event over the accumulated window; an unreadable window carries no error event.
#[must_use]
pub fn error_event(window: &[u8]) -> Option<MessagesStreamError> {
    let events = parse_sse_events(window, &CLASSIFY_LIMITS).unwrap_or_default();
    let body = object_field(payload(&events, "error")?, "error")?;
    let error_type = text_field(body, "type")?;
    let message = text_field(body, "message").unwrap_or(error_type);
    Some(MessagesStreamError {
        error_type: error_type.to_owned(),
        message: message.to_owned(),
        status: native_error_status(error_type),
    })
}

// parse_anthropic_refusal_stop_details over the accumulated window.
#[must_use]
pub fn refusal_stop_details(window: &[u8]) -> Option<Json> {
    let events = parse_sse_events(window, &CLASSIFY_LIMITS).unwrap_or_default();
    let delta = object_field(payload(&events, "message_delta")?, "delta")?;
    if text_field(delta, "stop_reason") != Some("refusal") {
        return None;
    }
    let Some(details @ Json::Object(_)) = delta.get("stop_details") else {
        return None;
    };
    Some(details.clone())
}

// _is_retriable_anthropic_status
#[must_use]
pub const fn is_retriable_status(status: u16) -> bool {
    status == 429 || status >= 500
}

// _anthropic_stream_error_is_gateway_verdict: the gateway's own frame reaches the client instead of falling back.
#[must_use]
pub fn is_gateway_verdict(chunk: &[u8]) -> bool {
    is_server_fulfilled_tool_leak_error(chunk)
}

// _without_line_breaks: one log line out of a Python string, with its carriage returns and newlines removed.
#[must_use]
pub fn without_line_breaks(text: &str) -> String {
    text.replace('\r', "").replace('\n', "")
}

// _anthropic_event_payload: the first data payload whose own type field names the event.
fn payload<'events>(events: &'events [SseEvent], event_type: &str) -> Option<&'events Json> {
    events.iter().find_map(|event| {
        let Json::Object(fields) = &event.data else {
            return None;
        };
        let Some(Json::Text(found)) = fields.get("type") else {
            return None;
        };
        (found == event_type).then_some(&event.data)
    })
}

fn object_field<'fields>(
    fields: &'fields IndexMap<String, Json>,
    key: &str,
) -> Option<&'fields IndexMap<String, Json>> {
    let Some(Json::Object(object)) = fields.get(key) else {
        return None;
    };
    Some(object)
}

fn text_field<'fields>(fields: &'fields IndexMap<String, Json>, key: &str) -> Option<&'fields str> {
    let Some(Json::Text(text)) = fields.get(key) else {
        return None;
    };
    Some(text)
}
