use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_sse_events::chunk::{ChunkFlag, MessagesStreamError};
use betterlite_core::api::messages_sse_events::decode_messages_sse_chunk;
use betterlite_models::decisions::Json;

// Router.MAX_BUFFERED_PRE_CONTENT_ANTHROPIC_CHUNKS
pub const PRE_CONTENT_BUFFER_CAP: usize = 200;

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
    is_content_delta_chunk(chunk) || buffered_chunk_count >= PRE_CONTENT_BUFFER_CAP
}

// parse_anthropic_error_event over the accumulated window; each data line decodes on its own.
#[must_use]
pub fn error_event(window: &[u8]) -> Option<MessagesStreamError> {
    decode_messages_sse_chunk(window, &CLASSIFY_LIMITS)
        .ok()?
        .messages_error()
}

// parse_anthropic_refusal_stop_details over the accumulated window.
#[must_use]
pub fn refusal_stop_details(window: &[u8]) -> Option<Json> {
    decode_messages_sse_chunk(window, &CLASSIFY_LIMITS)
        .ok()?
        .refusal_stop_details()
        .cloned()
}
