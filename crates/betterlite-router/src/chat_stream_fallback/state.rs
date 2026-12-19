use betterlite_openai::chat::response::ChatUsage;

use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::chat_stream_fallback::ports::FallbackStream;

// The fallback stream that took over, the hidden params its items carry, and the primary's partial usage.
pub(super) struct FallbackState {
    pub(super) stream: Box<dyn FallbackStream>,
    pub(super) prepared: Option<PreparedHidden>,
    pub(super) usage: Option<ChatUsage>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Primary,
    Fallback,
    Empty,
    Finished,
}
