use betterlite_anthropic::message_replay::advisor::strip_advisor_blocks;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;
use serde::Deserialize;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_transform::error::TransformError;
use super::super::messages_native_transform::json::from_contract;
use super::wire::{QuestionInput, Wire, project};

const DEFAULT_QUESTION: &str = "Please provide guidance on the current task.";

pub struct AdvisorToolUse {
    pub id: Json,
    pub question: String,
}

// One conversation message: its role is read, every other field passes through as sent.
#[derive(Default, Deserialize)]
#[serde(default)]
struct MessageRecord {
    role: Option<Wire<String>>,
}

// A sub-call response: its content list is read, every other field passes through as sent.
#[derive(Deserialize)]
struct ResponseRecord {
    #[serde(default)]
    content: Option<Wire<Vec<Json>>>,
}

// One content block: the fields this loop reads, with every other field left to the provider.
#[derive(Default, Deserialize)]
#[serde(default)]
struct BlockRecord {
    #[serde(rename = "type")]
    kind: Option<Wire<String>>,
    name: Option<Wire<String>>,
    id: Option<Json>,
    text: Option<Wire<String>>,
    input: Option<Wire<QuestionInput>>,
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

// response.get("content") if isinstance(response, dict) else [], as the raw blocks.
fn content_blocks(response: &Json) -> Result<Vec<Json>, MessagesExecuteError> {
    match project::<Wire<ResponseRecord>>(response)? {
        Wire::Value(record) => match record.content {
            Some(Wire::Value(blocks)) => Ok(blocks),
            None | Some(Wire::Other(_)) => Ok(Vec::new()),
        },
        Wire::Other(_) => Ok(Vec::new()),
    }
}

fn block_record(block: &Json) -> Result<Option<BlockRecord>, MessagesExecuteError> {
    match project::<Wire<BlockRecord>>(block)? {
        Wire::Value(record) => Ok(Some(record)),
        Wire::Other(_) => Ok(None),
    }
}

fn block_is(record: &BlockRecord, kind: &str) -> bool {
    matches!(
        &record.kind,
        Some(Wire::Value(value)) if value.as_str() == kind
    )
}

pub fn find_advisor_tool_use(
    response: &Json,
) -> Result<Option<AdvisorToolUse>, MessagesExecuteError> {
    for block in content_blocks(response)? {
        let Some(record) = block_record(&block)? else {
            continue;
        };
        if !matches!(&record.kind, Some(Wire::Value(kind)) if kind.as_str() == "tool_use")
            || !matches!(&record.name, Some(Wire::Value(name)) if name.as_str() == "advisor")
        {
            continue;
        }
        return Ok(Some(AdvisorToolUse {
            id: record.id.unwrap_or(Json::Text(String::new())),
            question: advisor_question(record.input)?,
        }));
    }
    Ok(None)
}

fn advisor_question(input: Option<Wire<QuestionInput>>) -> Result<String, MessagesExecuteError> {
    match input {
        None => Ok(DEFAULT_QUESTION.to_owned()),
        Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
            field: "input",
            expected: "an object",
        }),
        Some(Wire::Value(input)) => match input.question {
            None => Ok(DEFAULT_QUESTION.to_owned()),
            Some(Wire::Value(question)) => Ok(question),
            Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "input.question",
                expected: "a string",
            }),
        },
    }
}

// The response's text blocks, each with the record read from it.
fn text_blocks(response: &Json) -> Result<Vec<(Json, BlockRecord)>, MessagesExecuteError> {
    let mut text = Vec::new();
    for block in content_blocks(response)? {
        let Some(record) = block_record(&block)? else {
            continue;
        };
        if block_is(&record, "text") {
            text.push((block, record));
        }
    }
    Ok(text)
}

pub fn extract_response_text(response: &Json) -> Result<String, MessagesExecuteError> {
    let mut parts: Vec<String> = Vec::new();
    for (_, record) in text_blocks(response)? {
        match record.text {
            None => parts.push(String::new()),
            Some(Wire::Value(value)) => parts.push(value),
            Some(Wire::Other(_)) => {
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
        let record: MessageRecord = project(message)?;
        if matches!(&record.role, Some(Wire::Value(role)) if role.as_str() == "system") {
            continue;
        }
        result.push(message.clone());
    }
    let advisor_blocks = executor_text_blocks(response)?;
    if !advisor_blocks.is_empty() {
        let mut assistant = IndexMap::new();
        assistant.insert("role".to_owned(), Json::Text("assistant".to_owned()));
        assistant.insert("content".to_owned(), Json::List(advisor_blocks));
        result.push(Json::Object(assistant));
    }
    let mut user = IndexMap::new();
    user.insert("role".to_owned(), Json::Text("user".to_owned()));
    user.insert("content".to_owned(), Json::Text(block.question.clone()));
    result.push(Json::Object(user));
    Ok(result)
}

// The block as the advisor sees it: the provider's own bookkeeping fields are dropped.
fn without_provider_fields(block: Json) -> Option<Json> {
    let Json::Object(fields) = block else {
        return None;
    };
    Some(Json::Object(
        fields
            .into_iter()
            .filter(|(key, _value)| key.as_str() != "provider_specific_fields")
            .collect(),
    ))
}

fn executor_text_blocks(response: &Json) -> Result<Vec<Json>, MessagesExecuteError> {
    Ok(text_blocks(response)?
        .into_iter()
        .filter_map(|(block, _record)| without_provider_fields(block))
        .collect())
}

pub fn inject_advisor_turn(
    messages: &[Json],
    response: &Json,
    block: &AdvisorToolUse,
    advisor_text: &str,
) -> Result<Vec<Json>, MessagesExecuteError> {
    let mut tool_result = IndexMap::new();
    tool_result.insert("type".to_owned(), Json::Text("tool_result".to_owned()));
    tool_result.insert("tool_use_id".to_owned(), block.id.clone());
    tool_result.insert("content".to_owned(), Json::Text(advisor_text.to_owned()));
    let mut assistant = IndexMap::new();
    assistant.insert("role".to_owned(), Json::Text("assistant".to_owned()));
    assistant.insert("content".to_owned(), Json::List(content_blocks(response)?));
    let mut user = IndexMap::new();
    user.insert("role".to_owned(), Json::Text("user".to_owned()));
    user.insert(
        "content".to_owned(),
        Json::List(vec![Json::Object(tool_result)]),
    );
    let mut result = messages.to_vec();
    result.push(Json::Object(assistant));
    result.push(Json::Object(user));
    Ok(result)
}
