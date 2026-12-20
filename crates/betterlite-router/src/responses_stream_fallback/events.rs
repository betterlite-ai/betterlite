use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
// LiteLLM's MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS, a pinned constant rather than an environment variable.
pub const MAX_HELD_PRE_OUTPUT_EVENTS: usize = 200;
const PRE_OUTPUT_TYPES: [&str; 3] = [
    "response.created",
    "response.in_progress",
    "response.queued",
];
const TERMINAL_TYPES: [&str; 3] = [
    "response.completed",
    "response.incomplete",
    "response.failed",
];
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EventClass {
    pub pre_output: bool,
    pub terminal: bool,
}
#[must_use]
pub fn classify(event: &ResponsesAPIStreamingResponse) -> EventClass {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => EventClass {
            pre_output: matches!(
                known.as_ref(),
                KnownResponseEvent::ResponseCreated(_) | KnownResponseEvent::ResponseInProgress(_)
            ),
            terminal: matches!(
                known.as_ref(),
                KnownResponseEvent::ResponseCompleted(_)
                    | KnownResponseEvent::ResponseIncomplete(_)
                    | KnownResponseEvent::ResponseFailed(_)
            ),
        },
        ResponsesAPIStreamingResponse::Generic(record) => EventClass {
            pre_output: PRE_OUTPUT_TYPES.contains(&record.r#type.as_str()),
            terminal: TERMINAL_TYPES.contains(&record.r#type.as_str()),
        },
    }
}
