use betterlite_anthropic::message_replay::advisor::strip_advisor_blocks;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_transform::error::TransformError;
use super::super::messages_native_transform::json::from_contract;
use super::wire::{Wire, project, to_contract};

const DEFAULT_QUESTION: &str = "Please provide guidance on the current task.";

pub struct AdvisorToolUse {
    pub id: String,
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
    content: Option<Vec<ContentBlock>>,
}

// One content block: the fields this loop reads, plus every provider field it leaves alone.
#[derive(Deserialize, Serialize)]
struct ContentBlock {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<ToolInput>,
    #[serde(flatten)]
    extensions: IndexMap<String, Json>,
}

// A modeled text field: its text, or the JSON that arrived in another shape.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum TextValue {
    Text(String),
    Other(Json),
}

// The input of an advisor tool_use block: the question, plus any other field the model sent.
#[derive(Deserialize, Serialize)]
struct QuestionInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<TextValue>,
    #[serde(flatten)]
    extensions: IndexMap<String, Json>,
}

// A tool_use block's input: the question record, or the value that is not an object.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ToolInput {
    Question(QuestionInput),
    Other(Json),
}

// One message the loop appends, with the content shape its role carries.
#[derive(Serialize)]
struct Turn {
    role: &'static str,
    content: TurnContent,
}

#[derive(Serialize)]
#[serde(untagged)]
enum TurnContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
    ToolResults(Vec<ToolResultBlock>),
}

#[derive(Serialize)]
struct ToolResultBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    tool_use_id: String,
    content: String,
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

// response.get("content") if isinstance(response, dict) else []
fn content_blocks(response: &Json) -> Result<Vec<ContentBlock>, MessagesExecuteError> {
    match response {
        Json::Object(_) => Ok(project::<ResponseRecord>(response)?
            .content
            .unwrap_or_default()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            Ok(Vec::new())
        }
    }
}

pub fn find_advisor_tool_use(
    response: &Json,
) -> Result<Option<AdvisorToolUse>, MessagesExecuteError> {
    for block in content_blocks(response)? {
        if block.kind.as_deref() != Some("tool_use") || block.name.as_deref() != Some("advisor") {
            continue;
        }
        return Ok(Some(AdvisorToolUse {
            id: block.id.unwrap_or_default(),
            question: advisor_question(block.input.as_ref())?,
        }));
    }
    Ok(None)
}

fn advisor_question(input: Option<&ToolInput>) -> Result<String, MessagesExecuteError> {
    match input {
        None => Ok(DEFAULT_QUESTION.to_owned()),
        Some(ToolInput::Other(_)) => Err(MessagesExecuteError::FieldType {
            field: "input",
            expected: "an object",
        }),
        Some(ToolInput::Question(record)) => match record.question.as_ref() {
            None => Ok(DEFAULT_QUESTION.to_owned()),
            Some(TextValue::Text(question)) => Ok(question.clone()),
            Some(TextValue::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "input.question",
                expected: "a string",
            }),
        },
    }
}

// The response's text blocks, each as the record the loop reads.
fn text_blocks(response: &Json) -> Result<Vec<ContentBlock>, MessagesExecuteError> {
    Ok(content_blocks(response)?
        .into_iter()
        .filter(|block| block.kind.as_deref() == Some("text"))
        .collect())
}

pub fn extract_response_text(response: &Json) -> Result<String, MessagesExecuteError> {
    let mut parts: Vec<String> = Vec::new();
    for block in text_blocks(response)? {
        parts.push(block.text.unwrap_or_default());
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
        result.push(to_contract(&Turn {
            role: "assistant",
            content: TurnContent::Blocks(advisor_blocks),
        })?);
    }
    result.push(to_contract(&Turn {
        role: "user",
        content: TurnContent::Text(block.question.clone()),
    })?);
    Ok(result)
}

fn executor_text_blocks(response: &Json) -> Result<Vec<ContentBlock>, MessagesExecuteError> {
    let mut blocks = text_blocks(response)?;
    for block in &mut blocks {
        // The advisor sees only the block's own fields, never the provider's bookkeeping.
        let _removed = block.extensions.shift_remove("provider_specific_fields");
    }
    Ok(blocks)
}

pub fn inject_advisor_turn(
    messages: &[Json],
    response: &Json,
    block: &AdvisorToolUse,
    advisor_text: &str,
) -> Result<Vec<Json>, MessagesExecuteError> {
    let mut result = messages.to_vec();
    result.push(to_contract(&Turn {
        role: "assistant",
        content: TurnContent::Blocks(content_blocks(response)?),
    })?);
    result.push(to_contract(&Turn {
        role: "user",
        content: TurnContent::ToolResults(vec![ToolResultBlock {
            kind: "tool_result",
            tool_use_id: block.id.clone(),
            content: advisor_text.to_owned(),
        }]),
    })?);
    Ok(result)
}
