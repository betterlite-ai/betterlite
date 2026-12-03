use betterlite_anthropic::message_replay::advisor::strip_advisor_blocks;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_transform::error::TransformError;
use super::super::messages_native_transform::json::from_contract;
use super::wire::{object, text};

const DEFAULT_QUESTION: &str = "Please provide guidance on the current task.";

// The first tool_use block named advisor, with the fields the advisor turn reads.
pub struct AdvisorToolUse {
    pub id: Json,
    pub question: String,
}

pub fn strip_prior_advisor_blocks(messages: &[Json]) -> Result<Vec<Json>, MessagesExecuteError> {
    let mut prompt: Vec<PromptJson> = Vec::with_capacity(messages.len());
    for message in messages {
        if !matches!(message, Json::Object(_)) {
            return Err(MessagesExecuteError::FieldType {
                field: "messages",
                expected: "objects",
            });
        }
        prompt.push(from_contract(message)?);
    }
    strip_advisor_blocks(&mut prompt, true);
    let mut stripped = Vec::with_capacity(prompt.len());
    for message in &prompt {
        let encoded = serde_json::to_string(message).map_err(TransformError::from)?;
        let converted: Json = serde_json::from_str(&encoded).map_err(TransformError::from)?;
        stripped.push(converted);
    }
    Ok(stripped)
}

pub fn find_advisor_tool_use(
    response: &Json,
) -> Result<Option<AdvisorToolUse>, MessagesExecuteError> {
    let Some(Json::List(content)) = object(response).and_then(|fields| fields.get("content"))
    else {
        return Ok(None);
    };
    for block in content {
        let Json::Object(fields) = block else {
            continue;
        };
        if text(fields, "type") != Some("tool_use") || text(fields, "name") != Some("advisor") {
            continue;
        }
        let id = fields
            .get("id")
            .cloned()
            .unwrap_or(Json::Text(String::new()));
        let question = advisor_question(fields)?;
        return Ok(Some(AdvisorToolUse { id, question }));
    }
    Ok(None)
}

fn advisor_question(fields: &IndexMap<String, Json>) -> Result<String, MessagesExecuteError> {
    let question = match fields.get("input") {
        None | Some(Json::Null) => None,
        Some(Json::Object(input)) => input.get("question"),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(MessagesExecuteError::FieldType {
                field: "input",
                expected: "an object",
            });
        }
    };
    match question {
        None | Some(Json::Null) => Ok(DEFAULT_QUESTION.to_owned()),
        Some(Json::Text(value)) => Ok(value.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(MessagesExecuteError::FieldType {
                field: "input.question",
                expected: "a string",
            })
        }
    }
}

pub fn extract_response_text(response: &Json) -> Result<String, MessagesExecuteError> {
    let mut parts: Vec<String> = Vec::new();
    for fields in text_block_fields(response) {
        match fields.get("text") {
            None => parts.push(String::new()),
            Some(Json::Text(value)) => parts.push(value.clone()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => {
                return Err(MessagesExecuteError::FieldType {
                    field: "content.text",
                    expected: "a string",
                });
            }
        }
    }
    Ok(parts.join("\n").trim().to_owned())
}

pub fn build_advisor_context(
    messages: &[Json],
    response: &Json,
    block: &AdvisorToolUse,
) -> Result<Vec<Json>, MessagesExecuteError> {
    let mut result: Vec<Json> = Vec::with_capacity(messages.len().saturating_add(2));
    for message in messages {
        let Some(fields) = object(message) else {
            return Err(MessagesExecuteError::FieldType {
                field: "messages",
                expected: "objects",
            });
        };
        if text(fields, "role") == Some("system") {
            continue;
        }
        result.push(message.clone());
    }
    let text_blocks = executor_text_blocks(response);
    if !text_blocks.is_empty() {
        let mut assistant = IndexMap::new();
        assistant.insert("role".to_owned(), Json::Text("assistant".to_owned()));
        assistant.insert("content".to_owned(), Json::List(text_blocks));
        result.push(Json::Object(assistant));
    }
    let mut user = IndexMap::new();
    user.insert("role".to_owned(), Json::Text("user".to_owned()));
    user.insert("content".to_owned(), Json::Text(block.question.clone()));
    result.push(Json::Object(user));
    Ok(result)
}

fn executor_text_blocks(response: &Json) -> Vec<Json> {
    let mut blocks = Vec::new();
    for fields in text_block_fields(response) {
        let mut kept = IndexMap::with_capacity(fields.len());
        for (key, value) in fields {
            if key != "provider_specific_fields" {
                kept.insert(key.clone(), value.clone());
            }
        }
        blocks.push(Json::Object(kept));
    }
    blocks
}

pub fn inject_advisor_turn(
    messages: &[Json],
    response: &Json,
    block: &AdvisorToolUse,
    advisor_text: &str,
) -> Vec<Json> {
    let mut tool_result = IndexMap::new();
    tool_result.insert("type".to_owned(), Json::Text("tool_result".to_owned()));
    tool_result.insert("tool_use_id".to_owned(), block.id.clone());
    tool_result.insert("content".to_owned(), Json::Text(advisor_text.to_owned()));
    let mut assistant = IndexMap::new();
    assistant.insert("role".to_owned(), Json::Text("assistant".to_owned()));
    assistant.insert("content".to_owned(), injected_content(response));
    let mut user = IndexMap::new();
    user.insert("role".to_owned(), Json::Text("user".to_owned()));
    user.insert(
        "content".to_owned(),
        Json::List(vec![Json::Object(tool_result)]),
    );
    let mut result = messages.to_vec();
    result.push(Json::Object(assistant));
    result.push(Json::Object(user));
    result
}

// (response.get("content") if isinstance(response, dict) else []) or []
fn injected_content(response: &Json) -> Json {
    match object(response).and_then(|fields| fields.get("content")) {
        Some(Json::List(content)) => Json::List(content.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Json::List(Vec::new())
        }
    }
}

// The response's text blocks, as the field map each one carries.
fn text_block_fields(response: &Json) -> impl Iterator<Item = &IndexMap<String, Json>> {
    let content = object(response)
        .and_then(|fields| fields.get("content"))
        .and_then(|value| match value {
            Json::List(content) => Some(content.as_slice()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => None,
        })
        .unwrap_or_default();
    content.iter().filter_map(|block| match block {
        Json::Object(fields) if text(fields, "type") == Some("text") => Some(fields),
        Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::List(_)
        | Json::Object(_) => None,
    })
}
