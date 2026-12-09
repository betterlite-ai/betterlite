use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use bytes::Bytes;

use super::error::RealtimeFailure;

// LiteLLM's data dict for this handler: the four fields the SDK call reads, with the SDP offer kept as raw bytes.
#[derive(Clone, Debug, Default)]
pub(crate) struct RealtimeCallsData {
    pub(crate) fields: RequestData,
    pub(crate) sdp_body: Bytes,
}

impl RealtimeCallsData {
    pub(crate) fn model(&self) -> Result<&str, RealtimeFailure> {
        self.text_field("model")
    }

    pub(crate) fn ephemeral_key(&self) -> Result<&str, RealtimeFailure> {
        self.text_field("openai_ephemeral_key")
    }

    // data[name] as the SDK call reads it: anything but a JSON string is a missing value, never a coercion.
    fn text_field(&self, name: &str) -> Result<&str, RealtimeFailure> {
        match self.fields.get(name) {
            Some(Json::Text(text)) => Ok(text.as_str()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => Err(RealtimeFailure::internal(format!(
                "the request data has no text {name}"
            ))),
        }
    }
}
