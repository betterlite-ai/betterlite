use betterlite_core::api::response_chat_history::history::{HistoryMessage, convert_history};
use betterlite_core::api::response_chat_request::error::RequestError;
use betterlite_core::api::response_chat_request::text_format::responses_text_format;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use indexmap::IndexMap;
use serde::Serialize;

use super::error::ClassifierContextError;

// the Responses-native classifier request. B331 splices it into the classifier call's parameters
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativePayload {
    pub input: Vec<Json>,
    pub instructions: Option<String>,
    pub text: Option<Json>,
    pub store: bool,
    #[serde(rename = "_require_encrypted_task_support")]
    pub require_encrypted_task_support: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReasoningOverride {
    pub effort: String,
}

pub struct NativeRequest<'request> {
    pub messages: &'request [ChatMessage],
    pub response_format: &'request Json,
    pub encrypted_task: &'request Json,
    pub reasoning_effort: Option<&'request str>,
}

// _native_classifier_payload: chat-completion messages as Responses input items, plus the encrypted task
pub fn native_payload(
    request: &NativeRequest<'_>,
) -> Result<NativePayload, ClassifierContextError> {
    let history: Vec<HistoryMessage> = transcode(request.messages)?;
    let converted = convert_history(&history)?;
    let mut input: Vec<Json> = transcode(converted.input.as_slice())?;
    input.push(request.encrypted_task.clone());
    Ok(NativePayload {
        input,
        instructions: converted.instructions,
        text: text_format(request.response_format)?,
        store: false,
        require_encrypted_task_support: true,
        reasoning: request.reasoning_effort.map(|effort| ReasoningOverride {
            effort: effort.to_owned(),
        }),
    })
}

// transform_response_format_to_text_format: B080's converter, wrapped in the Responses text object
fn text_format(response_format: &Json) -> Result<Option<Json>, ClassifierContextError> {
    let raw = serde_json::to_value(response_format).map_err(RequestError::from)?;
    let Some(inner) = responses_text_format(&raw)? else {
        return Ok(None);
    };
    let converted: Json = serde_json::from_value(inner).map_err(RequestError::from)?;
    let mut text = IndexMap::new();
    text.insert("format".to_owned(), converted);
    Ok(Some(Json::Object(text)))
}
