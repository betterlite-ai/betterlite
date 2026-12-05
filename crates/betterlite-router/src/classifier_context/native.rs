use betterlite_core::api::response_chat_history::history::{HistoryMessage, convert_history};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use indexmap::IndexMap;
use serde::Serialize;

use super::error::ClassifierContextError;

pub const RESPONSE_SCHEMA_NAME: &str = "response_schema";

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
        text: text_format(request.response_format),
        store: false,
        require_encrypted_task_support: true,
        reasoning: request.reasoning_effort.map(|effort| ReasoningOverride {
            effort: effort.to_owned(),
        }),
    })
}

// transform_response_format_to_text_format: the chat completion response_format in Responses text.format shape
fn text_format(response_format: &Json) -> Option<Json> {
    let Json::Object(fields) = response_format else {
        return None;
    };
    let Some(Json::Text(kind)) = fields.get("type") else {
        return None;
    };
    match kind.as_str() {
        "json_schema" => Some(json_schema_format(fields.get("json_schema"))),
        "json_object" => Some(named_format("json_object")),
        "text" => Some(named_format("text")),
        _ => None,
    }
}

fn json_schema_format(raw: Option<&Json>) -> Json {
    let declared = match raw {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let name = declared
        .and_then(|fields| fields.get("name"))
        .cloned()
        .unwrap_or_else(|| Json::Text(RESPONSE_SCHEMA_NAME.to_owned()));
    let schema = declared
        .and_then(|fields| fields.get("schema"))
        .cloned()
        .unwrap_or_else(|| Json::Object(IndexMap::new()));
    let strict = declared
        .and_then(|fields| fields.get("strict"))
        .cloned()
        .unwrap_or(Json::Bool(false));
    let mut format = IndexMap::new();
    format.insert("type".to_owned(), Json::Text("json_schema".to_owned()));
    format.insert("name".to_owned(), name);
    format.insert("schema".to_owned(), schema);
    format.insert("strict".to_owned(), strict);
    format_object(format)
}

fn named_format(kind: &str) -> Json {
    let mut format = IndexMap::new();
    format.insert("type".to_owned(), Json::Text(kind.to_owned()));
    format_object(format)
}

fn format_object(format: IndexMap<String, Json>) -> Json {
    let mut fields = IndexMap::new();
    fields.insert("format".to_owned(), Json::Object(format));
    Json::Object(fields)
}
