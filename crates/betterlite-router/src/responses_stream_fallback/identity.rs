use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;

use crate::responses_stream_fallback::ResponsesStreamFallback;

// The identity the wrapper serves after any takeover: the attributes FallbackResponsesStreamWrapper copies and sets.
pub struct StreamIdentity<'stream> {
    pub model: &'stream str,
    pub provider: Option<&'stream str>,
    pub hidden_params: &'stream JsonObject,
    pub adopted: bool,
    pub completed_response: Option<&'stream ResponsesAPIStreamingResponse>,
}

impl<'stream> From<&'stream ResponsesStreamFallback> for StreamIdentity<'stream> {
    fn from(stream: &'stream ResponsesStreamFallback) -> Self {
        Self {
            model: &stream.model,
            provider: stream.provider.as_deref(),
            hidden_params: &stream.hidden_params,
            adopted: stream.adopted,
            completed_response: stream.completed_response.as_ref(),
        }
    }
}
