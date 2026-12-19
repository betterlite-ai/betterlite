use betterlite_models::decisions::Json;

use super::chunk::{Chunk, ChunkError};

const DEFAULT_ERROR_STATUS: u16 = 500;
const MIN_CLIENT_ERROR_STATUS: u16 = 400;
const MAX_ERROR_STATUS_EXCLUSIVE: u16 = 600;

// What one provider SSE payload carries: a chunk the client stream forwards, or an error event.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    Chunk(Box<Chunk>),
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
    let payload: Json = serde_json::from_slice(bytes)?;
    let Json::Object(mut fields) = payload else {
        return Chunk::parse(bytes, model, include_usage)
            .map(|parsed| parsed.map(|chunk| StreamEvent::Chunk(Box::new(chunk))));
    };
    match fields.shift_remove("error") {
        None => Chunk::parse(bytes, model, include_usage)
            .map(|parsed| parsed.map(|chunk| StreamEvent::Chunk(Box::new(chunk)))),
        // chunk_parser builds the chunk from the members it names, so a null error never reaches it.
        Some(Json::Null) => {
            let stripped = serde_json::to_vec(&Json::Object(fields))?;
            Chunk::parse(&stripped, model, include_usage)
                .map(|parsed| parsed.map(|chunk| StreamEvent::Chunk(Box::new(chunk))))
        }
        // Python's `not error` truthiness is not ported: only an absent or null member is no error.
        Some(error) => Ok(Some(StreamEvent::Error(error_event(error)))),
    }
}

fn error_event(error: Json) -> ProviderError {
    let Json::Object(fields) = &error else {
        let message = match error {
            Json::Text(text) => text,
            // json.dumps(error) in LiteLLM, and docs/compatibility.md fixes standard JSON as the output.
            other @ (Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_)) => serde_json::to_string(&other).unwrap_or_default(),
        };
        return ProviderError {
            message,
            status_code: DEFAULT_ERROR_STATUS,
        };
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
        _ => serde_json::to_string(&error).unwrap_or_default(),
    };
    ProviderError {
        message,
        status_code,
    }
}

mod tests;
