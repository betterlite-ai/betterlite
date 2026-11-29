use betterlite_models::decisions::Json;
use serde::Deserialize;

use super::chunk::{Chunk, ChunkError};

const DEFAULT_ERROR_STATUS: u16 = 500;
const MIN_CLIENT_ERROR_STATUS: u16 = 400;
const MAX_ERROR_STATUS_EXCLUSIVE: u16 = 600;

// What one provider SSE payload carries: a chunk the client stream forwards, or an error event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    Chunk(Chunk),
    Error(ProviderError),
}

// OpenAIError(status_code=..., message=...): the two fields the stream wrapper raises with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub message: String,
    pub status_code: u16,
}

// The provider's SSE event, whose `error` member becomes the typed stream error LiteLLM raises.
pub fn parse_event(
    bytes: &[u8],
    model: &str,
    include_usage: bool,
) -> Result<Option<StreamEvent>, ChunkError> {
    if let Some(error) = provider_error(bytes)? {
        return Ok(Some(StreamEvent::Error(error)));
    }
    Ok(Chunk::parse(bytes, model, include_usage)?.map(StreamEvent::Chunk))
}

// _extract_error_from_chunk: a falsy error is no error, a dict names its message and status, anything else a 500.
pub(super) fn provider_error(bytes: &[u8]) -> Result<Option<ProviderError>, serde_json::Error> {
    let payload: Json = serde_json::from_slice(bytes)?;
    let Json::Object(mut fields) = payload else {
        return Ok(None);
    };
    let Some(error) = fields.shift_remove("error") else {
        return Ok(None);
    };
    Ok(error_event(error))
}

fn error_event(error: Json) -> Option<ProviderError> {
    if is_falsy(&error) {
        return None;
    }
    let Json::Object(fields) = &error else {
        let message = match error {
            Json::Text(text) => text,
            other => compact_json(&other),
        };
        return Some(ProviderError {
            message,
            status_code: DEFAULT_ERROR_STATUS,
        });
    };
    let status_code = match fields.get("code") {
        Some(Json::Number(number)) => number
            .as_i64()
            .and_then(|code| u16::try_from(code).ok())
            .filter(|code| (MIN_CLIENT_ERROR_STATUS..MAX_ERROR_STATUS_EXCLUSIVE).contains(code))
            .unwrap_or(DEFAULT_ERROR_STATUS),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            DEFAULT_ERROR_STATUS
        }
    };
    let message = match fields.get("message") {
        Some(Json::Text(message)) => message.clone(),
        _ => compact_json(&error),
    };
    Some(ProviderError {
        message,
        status_code,
    })
}

// `if not error` over the values JSON can hold: an explicit false, zero, empty text, list or object is no error.
fn is_falsy(value: &Json) -> bool {
    match value {
        Json::Null => true,
        Json::Bool(flag) => !flag,
        // a JSON number written 0 or -0; a fractional zero is outside the declared error shapes
        Json::Number(number) => number.as_i64() == Some(0) || number.as_u64() == Some(0),
        Json::Text(text) => text.is_empty(),
        Json::List(items) => items.is_empty(),
        Json::Object(fields) => fields.is_empty(),
    }
}

// json.dumps(error) in LiteLLM becomes standard compact JSON, which docs/compatibility.md fixes as the output.
fn compact_json(value: &Json) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

mod tests;
