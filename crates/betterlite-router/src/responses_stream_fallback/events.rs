use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};

// Router.MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS: the pinned bound on a stream that never leaves its announcement.
pub const MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS: usize = 200;

// PRE_OUTPUT_LIFECYCLE_EVENT_TYPES from litellm.responses.streaming_iterator.
const PRE_OUTPUT_EVENT_TYPES: [&str; 3] = [
    "response.created",
    "response.in_progress",
    "response.queued",
];

// The terminal event types Router._aresponses_streaming_iterator sniffs off every forwarded event.
const TERMINAL_EVENT_TYPES: [&str; 3] = [
    "response.completed",
    "response.incomplete",
    "response.failed",
];

// _responses_stream_holds_event: a lifecycle event is held only while the buffer has room.
#[must_use]
pub fn is_pre_output(event: &ResponsesAPIStreamingResponse) -> bool {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => matches!(
            known.as_ref(),
            KnownResponseEvent::ResponseCreated(_) | KnownResponseEvent::ResponseInProgress(_)
        ),
        ResponsesAPIStreamingResponse::Generic(record) => {
            PRE_OUTPUT_EVENT_TYPES.contains(&record.r#type.as_str())
        }
    }
}

// FallbackResponsesStreamWrapper.__anext__: a terminal event becomes the wrapper's completed_response.
#[must_use]
pub fn is_terminal(event: &ResponsesAPIStreamingResponse) -> bool {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => matches!(
            known.as_ref(),
            KnownResponseEvent::ResponseCompleted(_)
                | KnownResponseEvent::ResponseIncomplete(_)
                | KnownResponseEvent::ResponseFailed(_)
        ),
        ResponsesAPIStreamingResponse::Generic(record) => {
            TERMINAL_EVENT_TYPES.contains(&record.r#type.as_str())
        }
    }
}
