use betterlite_openai::api::responses_objects::ResponseApiUsage;

use crate::chat_stream_fallback::adoption::PreparedHidden;

use super::ports::FallbackStream;

// The fallback stream that took over, the hidden params it adopted, and the failed stream's partial usage.
pub(super) struct FallbackState {
    pub(super) stream: Box<dyn FallbackStream>,
    pub(super) prepared: PreparedHidden,
    pub(super) usage: Option<ResponseApiUsage>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Primary,
    Fallback,
    // the source ended and only queued events remain, or a non-streaming fallback already answered
    Empty,
    Finished,
}
