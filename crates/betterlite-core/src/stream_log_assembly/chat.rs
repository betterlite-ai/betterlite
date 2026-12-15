use betterlite_context::provider_message_primitives::CHAT_COMPLETION_ID_PREFIX;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::openai_base_config::Object;
use serde::Serialize;
use uuid::Uuid;

use super::convert;
use crate::api::response_chat_result::records::{ChatChoice, ChatMessage, ModelResponse};

pub(super) fn initial(state: &LoggingState, id: Option<String>) -> ModelResponse {
    let response_id =
        id.unwrap_or_else(|| format!("{CHAT_COMPLETION_ID_PREFIX}{}", Uuid::new_v4()));
    ModelResponse {
        id: response_id,
        created: state
            .completion_start_time
            .unwrap_or(state.start_time)
            .timestamp(),
        model: Some(state.model.clone()),
        object: "chat.completion".to_owned(),
        system_fingerprint: None,
        choices: vec![ChatChoice {
            finish_reason: "stop".to_owned(),
            index: 0,
            message: ChatMessage::default(),
        }],
        usage: None,
        extra: Object::new(),
        hidden_params: Object::new(),
    }
}

pub(super) fn project<Response>(response: &Response) -> Result<Extra, SuccessError>
where
    Response: Serialize,
{
    let mut fields: Extra = convert(response)?;
    if fields.get("usage") == Some(&Json::Null) {
        fields.shift_remove("usage");
    }
    if let Some(Json::List(choices)) = fields.get_mut("choices") {
        for choice in choices {
            if let Json::Object(row) = choice
                && let Some(Json::Object(message)) = row.get_mut("message")
            {
                format_message(message);
            }
        }
    }
    fields
        .entry("_hidden_params".to_owned())
        .or_insert_with(|| Json::Object(Extra::new()));
    Ok(fields)
}

// ModelResponse.model_dump excludes unset message fields, but keeps both call slots even when null.
pub(super) fn format_message(message: &mut Extra) {
    message.retain(|name, value| {
        !matches!(value, Json::Null)
            || matches!(name.as_str(), "content" | "tool_calls" | "function_call")
    });
    message.entry("tool_calls".to_owned()).or_insert(Json::Null);
    message
        .entry("function_call".to_owned())
        .or_insert(Json::Null);
}
