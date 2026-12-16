use std::fmt;
use std::io::Error as IoError;

use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize as _;
use serde_json::Value;

use crate::chat::{ChatRequest, RequestError};
use crate::openai_base_config::Headers;

mod tests;

pub type HeaderEntries = IndexMap<String, String>;

// LiteLLM reads these request keys itself and never forwards them; a request destination stays B052's 400
const LITELLM_REQUEST_KEYS: &str = "api_base api_key api_version base_url caching context_window_fallback_dict max_retries mock_delay mock_timeout num_retries stream_timeout timeout";
const MAX_SUPPLIED_HEADERS: usize = 1024;
const MAX_SUPPLIED_HEADER_BYTES: usize = 0x0000_F000;
impl fmt::Debug for ChatRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatRequest").finish_non_exhaustive()
    }
}
fn validate_supplied(headers: &HeaderEntries) -> Result<(), serde_json::Error> {
    let bytes = headers.iter().fold(0_usize, |total, (name, value)| {
        total.saturating_add(name.len()).saturating_add(value.len())
    });
    if headers.len() > MAX_SUPPLIED_HEADERS || bytes > MAX_SUPPLIED_HEADER_BYTES {
        return Err(serde_json::Error::io(IoError::other(
            "the request headers exceed the size limit",
        )));
    }
    Ok(())
}

impl ChatRequest {
    fn parse_body(bytes: &[u8]) -> Result<Self, RequestError> {
        let request: Self =
            serde_json::from_slice(bytes).map_err(|source| RequestError::Body { source })?;
        request
            .supplied_headers()
            .map_err(|source| RequestError::Body { source })?;
        Ok(request)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, RequestError> {
        let mut request = Self::parse_body(bytes)?;
        request.consume_tag_filtering()?;
        request.reject_unsupported()?;
        Ok(request)
    }

    fn header_entries(&self, name: &str) -> Result<Option<HeaderEntries>, serde_json::Error> {
        match self.passthrough.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(given) => HeaderEntries::deserialize(given).map(Some),
        }
    }

    pub fn extra_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        let extra = self.header_entries("extra_headers")?;
        extra.as_ref().map_or(Ok(()), validate_supplied)?;
        Ok(extra.map(|entries| entries.into_iter().collect()))
    }

    pub fn supplied_header_entries(&self) -> Result<HeaderEntries, serde_json::Error> {
        let mut merged = self.header_entries("headers")?.unwrap_or_default();
        if let Some(extra) = self.header_entries("extra_headers")? {
            merged.extend(extra);
        }
        validate_supplied(&merged)?;
        Ok(merged)
    }

    pub fn supplied_headers(&self) -> Result<Option<Headers>, serde_json::Error> {
        let entries = self.supplied_header_entries()?;
        if ["headers", "extra_headers"]
            .iter()
            .all(|key| self.passthrough.get(*key).is_none_or(Value::is_null))
        {
            return Ok(None);
        }
        Ok(Some(entries.into_iter().collect()))
    }

    // the key leaves the request here, so no body, log or Debug print of the request can carry it
    pub fn parse_with_api_key(bytes: &[u8]) -> Result<(Self, Option<SecretString>), RequestError> {
        let mut request = Self::parse_body(bytes)?;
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

#[must_use]
pub fn is_credential_header(name: &str) -> bool {
    matches!(
        name,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "ocp-apim-subscription-key"
            | "x-auth-token"
            | "x-id-token"
            | "x-refresh-token"
            | "x-amz-security-token"
    ) || name.contains("api-key")
        || name.contains("access-token")
}
