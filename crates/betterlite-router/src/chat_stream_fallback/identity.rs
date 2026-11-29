use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::ChatStreamFallback;

// The identity the wrapper serves after any takeover: the fields FallbackAwareStreamWrapper exposes.
pub struct StreamIdentity<'a> {
    pub model: &'a str,
    pub provider: Option<&'a str>,
    pub hidden_params: &'a JsonObject,
    pub base_hidden_params: Option<&'a JsonObject>,
    pub response_headers: Option<&'a AdditionalHeaders>,
    pub adopted: bool,
}

impl<'a> From<&'a ChatStreamFallback> for StreamIdentity<'a> {
    fn from(stream: &'a ChatStreamFallback) -> Self {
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
