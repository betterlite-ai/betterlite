use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::ChatStreamFallback;

// The identity the wrapper serves after any takeover: the fields FallbackAwareStreamWrapper exposes.
pub struct StreamIdentity<'stream> {
    pub model: &'stream str,
    pub provider: Option<&'stream str>,
    pub hidden_params: &'stream JsonObject,
    pub base_hidden_params: Option<&'stream JsonObject>,
    pub response_headers: Option<&'stream AdditionalHeaders>,
    pub adopted: bool,
}

impl<'stream> From<&'stream ChatStreamFallback> for StreamIdentity<'stream> {
    fn from(stream: &'stream ChatStreamFallback) -> Self {
        Self {
            model: &stream.model,
            provider: stream.provider.as_deref(),
            hidden_params: &stream.hidden_params,
            base_hidden_params: stream.base_hidden_params.as_ref(),
            response_headers: stream.response_headers.as_ref(),
            adopted: stream.adopted,
        }
    }
}
