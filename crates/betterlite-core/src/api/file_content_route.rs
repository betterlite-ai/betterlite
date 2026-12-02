use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_openai::files::error::StatusError;
use http::HeaderMap;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use indexmap::IndexMap;
use thiserror::Error;

mod tests;

pub const DEFAULT_PROVIDER: &str = "openai";
pub const MANAGED_HOOK_MESSAGE: &str = "Managed files hook not found";
pub const RAW_STORAGE_MESSAGE: &str = "Raw cloud storage file ids cannot be retrieved directly. Use the LiteLLM managed file id returned when the file was created.";
pub const STREAM_MEDIA_TYPE: &str = "application/octet-stream";

const STRINGIFIED_NONE: &str = "None";
const PROVIDER_FIELD: &str = "custom_llm_provider";

// provider = provider or the header or the query or the body or "openai"; each empty or null hint falls through
pub struct ProviderHints<'hint> {
    pub path: Option<&'hint str>,
    pub header: Option<&'hint str>,
    pub query: Option<&'hint str>,
    pub body: Option<&'hint JsonValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProviderHintError {
    #[error("'{PROVIDER_FIELD}' must be a string")]
    NotText,
}

impl<'hint> ProviderHints<'hint> {
    #[must_use]
    pub fn provider(&self) -> Result<&'hint str, ProviderHintError> {
        for hint in [self.path, self.header, self.query] {
            if let Some(text) = hint.filter(|text| !text.is_empty()) {
                return Ok(text);
            }
        }
        match self.body {
            None | Some(JsonValue::Null) => Ok(DEFAULT_PROVIDER),
            Some(JsonValue::String(text)) if text.is_empty() => Ok(DEFAULT_PROVIDER),
            Some(JsonValue::String(text)) => Ok(text),
            Some(
                JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            ) => Err(ProviderHintError::NotText),
        }
    }
}

// The error object the proxy's handler renders: status, message, OpenAI type, param and code
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEnvelope {
    pub status: u16,
    pub message: String,
    pub error_type: String,
    pub param: Option<String>,
    pub code: String,
}

impl ErrorEnvelope {
    #[must_use]
    pub fn new(status: u16, message: String, error_type: String) -> Self {
        Self {
            status,
            message,
            error_type,
            param: None,
            code: status.to_string(),
        }
    }

    // openai_exception_handler: with no carried type, the status decides it
    #[must_use]
    pub fn openai(status: u16, message: String) -> Self {
        Self::new(status, message, openai_error_type_for(status).to_owned())
    }
}

// openai_error_type: a carried type wins unless it is the literal "None", then the status decides
#[must_use]
pub fn error_type_for(carried: Option<&str>, status: u16) -> String {
    carried
        .filter(|value| *value != STRINGIFIED_NONE)
        .map_or_else(|| openai_error_type_for(status).to_owned(), str::to_owned)
}

// openai_error_param: the literal "None" is LiteLLM's absent param, and anything else is kept as given
#[must_use]
pub fn error_param_for(carried: Option<&str>) -> Option<String> {
    carried
        .filter(|value| *value != STRINGIFIED_NONE)
        .map(str::to_owned)
}

// an openai SDK error keeps the body's type, param and message, while its code is the HTTP status
#[must_use]
pub fn status_error_envelope(error: &StatusError) -> ErrorEnvelope {
    ErrorEnvelope {
        status: error.status,
        message: status_message(error),
        error_type: error_type_for(error.error_type.as_deref(), error.status),
        param: error_param_for(error.param.as_deref()),
        code: error.status.to_string(),
    }
}

// LiteLLM's own exception carries the provider body's message, while the SDK's text prefixes the status
fn status_message(error: &StatusError) -> String {
    let Some((_prefix, body)) = error.message.split_once(" - ") else {
        return error.message.clone();
    };
    let Ok(parsed) = serde_json::from_str::<JsonValue>(body) else {
        return error.message.clone();
    };
    let data = parsed.get("error").unwrap_or(&parsed);
    match data.get("message").and_then(JsonValue::as_str) {
        Some(message) => message.to_owned(),
        None => error.message.clone(),
    }
}

// The three failures the route raises itself after LiteLLM's own checks
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentLifecycleError {
    ManagedHookMissing,
    RawStorageUri,
    InvalidResponse { response: String },
}

impl ContentLifecycleError {
    // an HTTPException or ValueError: its detail is the message and its status starts the fallbacks
    #[must_use]
    pub fn envelope(&self) -> ErrorEnvelope {
        let (status, message) = match self {
            Self::ManagedHookMissing => (500, String::from(MANAGED_HOOK_MESSAGE)),
            Self::RawStorageUri => (400, String::from(RAW_STORAGE_MESSAGE)),
            Self::InvalidResponse { response } => (
                500,
                format!("Invalid response - response.response is None - got {response}"),
            ),
        };
        ErrorEnvelope::openai(status, message)
    }
}

// the route, not the upstream, decides the media type, so a provider that sends none streams as octet-stream
#[must_use]
pub fn merge_stream_headers(provider: &IndexMap<String, String>, custom: &HeaderMap) -> HeaderMap {
    let mut merged = HeaderMap::new();
    for (name, value) in provider {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        merged.insert(name, value);
    }
    for (name, value) in custom {
        merged.insert(name.clone(), value.clone());
    }
    if !merged.contains_key(CONTENT_TYPE) {
        merged.insert(CONTENT_TYPE, HeaderValue::from_static(STREAM_MEDIA_TYPE));
    }
    merged
}

// /{provider}/v1/files/{file_id:path}/content and its two aliases: the file id is everything before the last /content
#[must_use]
pub fn content_file_id(rest: &str) -> Option<&str> {
    rest.strip_suffix("/content")
        .filter(|file_id| !file_id.is_empty())
}
