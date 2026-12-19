use betterlite_anthropic::api::messages_errors::AnthropicExceptionMapping;
use betterlite_anthropic::api::messages_errors::decode::{WireDecodeError, WireDecodeLimits};
use betterlite_anthropic::api::messages_errors::wire::ErrorRecord;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimits;

mod tests;

// the values anthropic_endpoints.count_tokens reads from the request
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessagesTokenRouteInput {
    pub call_id: Option<String>,
    pub model: Option<String>,
    pub messages: Vec<JsonObject>,
    pub tools: Option<Vec<JsonObject>>,
    pub system: Option<Json>,
}

// the request after the handler's own required-field checks, as TokenCountRequest receives it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagesTokenRouteCall {
    pub call_id: Option<String>,
    pub model: String,
    pub messages: Vec<JsonObject>,
    pub tools: Option<Vec<JsonObject>>,
    pub system: Option<Json>,
}

// the Anthropic Messages count answer
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MessagesTokenRouteResult {
    pub input_tokens: i64,
}

// FastAPI's {"detail": ...} body, which an uncaught HTTPException produces
#[derive(Debug, Serialize)]
pub struct DetailBody<T> {
    pub detail: T,
}

// HTTPException(detail={"error": ...}): the count route's own 400s
#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub error: String,
}

#[derive(Debug, Error)]
pub enum MessagesTokenRouteError {
    #[error("model parameter is required")]
    MissingModel,
    #[error("messages parameter is required")]
    MissingMessages,
    #[error("{field} must be a string")]
    NotText { field: &'static str },
    #[error("{field} must be a list of objects")]
    NotObjects { field: &'static str },
}

// data.get("model"), data.get("messages", []), data.get("tools") and data.get("system") over the decoded body
pub fn project(
    mut fields: JsonObject,
    call_id: Option<String>,
) -> Result<MessagesTokenRouteInput, MessagesTokenRouteError> {
    let model = match fields.shift_remove("model") {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(MessagesTokenRouteError::NotText { field: "model" });
        }
    };
    let messages = match fields.shift_remove("messages") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::List(items)) => objects(items, "messages")?,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            return Err(MessagesTokenRouteError::NotObjects { field: "messages" });
        }
    };
    let tools = match fields.shift_remove("tools") {
        None | Some(Json::Null) => None,
        Some(Json::List(items)) => Some(objects(items, "tools")?),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            return Err(MessagesTokenRouteError::NotObjects { field: "tools" });
        }
    };
    let system = match fields.shift_remove("system") {
        None | Some(Json::Null) => None,
        Some(value) => Some(value),
    };
    Ok(MessagesTokenRouteInput {
        call_id,
        model,
        messages,
        tools,
        system,
    })
}

impl MessagesTokenRouteInput {
    // `if not model_name:` then `if not messages:`: an absent, null or empty model and absent or empty messages are refused
    pub fn required(self) -> Result<MessagesTokenRouteCall, MessagesTokenRouteError> {
        let Some(model) = self.model else {
            return Err(MessagesTokenRouteError::MissingModel);
        };
        if model.is_empty() {
            return Err(MessagesTokenRouteError::MissingModel);
        }
        if self.messages.is_empty() {
            return Err(MessagesTokenRouteError::MissingMessages);
        }
        Ok(MessagesTokenRouteCall {
            call_id: self.call_id,
            model,
            messages: self.messages,
            tools: self.tools,
            system: self.system,
        })
    }
}

fn objects(
    items: Vec<Json>,
    field: &'static str,
) -> Result<Vec<JsonObject>, MessagesTokenRouteError> {
    let mut objects = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(MessagesTokenRouteError::NotObjects { field });
        };
        objects.push(object);
    }
    Ok(objects)
}

// AnthropicExceptionMapping.transform_to_anthropic_error(status_code, raw_message=e.message), with no request id
pub fn proxy_exception_detail(
    status: u16,
    message: &str,
    limits: ApiLimits,
) -> Result<ErrorRecord, WireDecodeError> {
    AnthropicExceptionMapping::transform_to_anthropic_error(
        status,
        message,
        None,
        WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_event_bytes: limits.max_event_bytes,
            max_items: limits.max_items,
        },
    )
}
