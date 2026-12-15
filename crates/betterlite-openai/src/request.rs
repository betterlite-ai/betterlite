use secrecy::SecretString;
use serde_json::Value;

use crate::chat::{ChatRequest, RequestError};
use crate::openai_base_config::Headers;

mod tests;

// LiteLLM reads these request keys itself and never forwards them; a request destination stays B052's 400
const LITELLM_REQUEST_KEYS: &str = "api_base api_key api_version base_url caching context_window_fallback_dict max_retries mock_delay mock_timeout num_retries stream_timeout timeout";

fn headers_object(value: Option<&Value>) -> Result<Option<Headers>, serde_json::Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(given) => serde_json::from_value(given.clone()).map(Some),
    }
}

impl ChatRequest {
    pub fn parse(bytes: &[u8]) -> Result<Self, RequestError> {
        let mut request: Self =
            serde_json::from_slice(bytes).map_err(|source| RequestError::Body { source })?;
        if let Err(source) = request.supplied_headers() {
            return Err(RequestError::Body { source });
        }
        request.consume_tag_filtering()?;
        request.reject_unsupported()?;
        Ok(request)
    }

    pub fn extra_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        headers_object(self.passthrough.get("extra_headers"))
    }

    pub fn supplied_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        let mut merged = headers_object(self.passthrough.get("headers"))?;
        if let Some(over) = headers_object(self.passthrough.get("extra_headers"))? {
            merged.get_or_insert_default().extend(over);
        }
        Ok(merged)
    }

    // the key leaves the request here, so no body, log or Debug print of the request can carry it
    pub fn parse_with_api_key(bytes: &[u8]) -> Result<(Self, Option<SecretString>), RequestError> {
        let mut request: Self =
            serde_json::from_slice(bytes).map_err(|source| RequestError::Body { source })?;
        if let Err(source) = request.supplied_headers() {
            return Err(RequestError::Body { source });
        }
        let key = match request.passthrough.shift_remove("api_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(SecretString::from(text)),
            Some(_) => return Err(RequestError::FieldType { name: "api_key" }),
        };
        request.consume_tag_filtering()?;
        request.reject_unsupported()?;
        Ok((request, key))
    }

    // route_llm_request pops enable_tag_filtering: a caller cannot switch tag routing on or off, and the proxy re-adds it from key/team overrides only.
    fn consume_tag_filtering(&mut self) -> Result<(), RequestError> {
        match self.passthrough.shift_remove("enable_tag_filtering") {
            None | Some(Value::Null | Value::Bool(_)) => Ok(()),
            Some(Value::String(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
                Err(RequestError::FieldType {
                    name: "enable_tag_filtering",
                })
            }
        }
    }

    fn reject_unsupported(&self) -> Result<(), RequestError> {
        for name in self.passthrough.keys() {
            if LITELLM_REQUEST_KEYS
                .split(' ')
                .any(|known| known == name.as_str())
            {
                return Err(RequestError::Unsupported { name: name.clone() });
            }
        }
        Ok(())
    }
}
