use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, Tool};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::compaction_history::blocks::field_text;
use crate::compaction_history::compactor::{
    ParentInput, ResponsesInput, ResponsesPrefix, compactor_input,
};
use crate::compaction_history::contracts::{
    Conversation, ParentPayload, ParentTools, ResponsesPayload, SummaryRequest, Surface,
};
use crate::compaction_history::error::{CompactionError, CompactionSource, ErrorKind};
use crate::compaction_history::history::portable_history;
use crate::router_predicates::JsonMap;

// the compactor input and the payload items kept around it: the leading instructions and the latest turn
pub struct Older<'payload> {
    pub request: SummaryRequest,
    pub instructions: &'payload [Json],
    pub tail: &'payload [Json],
}

// LiteLLM's str(payload["model"]) raises a plain KeyError, never a compaction error
pub fn payload_model(payload: &JsonMap) -> Result<&str, CompactionError> {
    field_text(payload, "model").ok_or_else(|| CompactionError {
        kind: ErrorKind::Conversion,
        model: String::new(),
        reason: "the compaction payload has no text model".to_owned(),
        source: None,
    })
}

#[must_use]
pub const fn conversation_key(surface: Surface) -> &'static str {
    match surface {
        Surface::Responses => "input",
        Surface::Chat | Surface::Messages => "messages",
    }
}

// pydantic's validate_python over a payload field: a value of the wrong shape is a plain exception
pub fn read<Source, Value>(source: &Source, field: &str) -> Result<Value, CompactionError>
where
    Source: Serialize + ?Sized,
    Value: DeserializeOwned,
{
    serde_json::to_value(source)
        .and_then(serde_json::from_value)
        .map_err(|error| CompactionError {
            kind: ErrorKind::Conversion,
            model: String::new(),
            reason: format!("the compaction payload field {field} is not readable"),
            source: Some(CompactionSource::Json(error)),
        })
}

fn items<'payload>(
    payload: &'payload JsonMap,
    key: &str,
    model: &str,
) -> Result<&'payload [Json], CompactionError> {
    if let Some(Json::List(items)) = payload.get(key) {
        return Ok(items);
    }
    if let Some(Json::Text(text)) = payload.get(key) {
        portable_history(&Conversation::Text(text), model)?;
    }
    Err(CompactionError {
        kind: ErrorKind::Conversion,
        model: model.to_owned(),
        reason: format!("the compaction payload field {key} must be a list"),
        source: None,
    })
}

fn chat_request(
    payload: &JsonMap,
    surface: Surface,
    conversation: &[Json],
    model: &str,
    max_tokens: i64,
) -> Result<(usize, usize, SummaryRequest), CompactionError> {
    let messages: Vec<ChatMessage> = read(conversation, "messages")?;
    let history = portable_history(&Conversation::Messages(&messages), model)?;
    let raw_tools = payload
        .get("tools")
        .filter(|tools| !matches!(tools, Json::Null));
    // the Messages surface sends Anthropic tool params, which have no chat tool type
    let (chat_tools, anthropic_tools): (Option<Vec<Tool>>, Option<Vec<Json>>) = match raw_tools {
        Some(tools) if surface == Surface::Messages => (None, Some(read(tools, "tools")?)),
        Some(tools) => (Some(read(tools, "tools")?), None),
        None => (None, None),
    };
    let tools = chat_tools
        .as_deref()
        .map(ParentTools::Chat)
        .or_else(|| anthropic_tools.as_deref().map(ParentTools::Anthropic));
    let parent = ParentPayload {
        model,
        messages: &messages,
        tools,
        system: payload.get("system"),
        user: payload.get("user"),
    };
    let request = compactor_input(&ParentInput::Chat(&parent), &history, max_tokens)?;
    Ok((history.instruction_count, history.prefix_count, request))
}

fn responses_request(
    payload: &JsonMap,
    conversation: &[Json],
    prefix: &dyn ResponsesPrefix,
    model: &str,
    max_tokens: i64,
) -> Result<(usize, usize, SummaryRequest), CompactionError> {
    let tools = match payload.get("tools") {
        Some(Json::List(tools)) => tools.as_slice(),
        Some(Json::Null) | None => &[],
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            return Err(CompactionError {
                kind: ErrorKind::Conversion,
                model: model.to_owned(),
                reason: "the compaction payload field tools must be a list".to_owned(),
                source: None,
            });
        }
    };
    let history = portable_history(
        &Conversation::Responses {
            items: conversation,
            tools,
        },
        model,
    )?;
    let request = Json::Object(payload.clone());
    let parent = ResponsesPayload {
        model,
        items: conversation,
        tools,
        request: &request,
        system: payload.get("system"),
        user: payload.get("user"),
    };
    let input = ResponsesInput {
        payload: &parent,
        converter: prefix,
    };
    let older = compactor_input(&ParentInput::Responses(&input), &history, max_tokens)?;
    Ok((history.instruction_count, history.prefix_count, older))
}

// _portable_history, then _compactor_input over the older items
pub fn older<'payload>(
    payload: &'payload JsonMap,
    surface: Surface,
    prefix: &dyn ResponsesPrefix,
    max_tokens: i64,
) -> Result<Older<'payload>, CompactionError> {
    let model = payload_model(payload)?;
    let conversation = items(payload, conversation_key(surface), model)?;
    let (instruction_count, prefix_count, request) = match surface {
        Surface::Responses => responses_request(payload, conversation, prefix, model, max_tokens)?,
        Surface::Chat | Surface::Messages => {
            chat_request(payload, surface, conversation, model, max_tokens)?
        }
    };
    let tail_start = instruction_count.saturating_add(prefix_count);
    Ok(Older {
        request,
        instructions: conversation.get(..instruction_count).unwrap_or_default(),
        tail: conversation.get(tail_start..).unwrap_or_default(),
    })
}

// the payload with its conversation replaced, keeping every other key where it was
#[must_use]
pub fn with_conversation(payload: &JsonMap, surface: Surface, parts: &[&[Json]]) -> JsonMap {
    let mut replaced = payload.clone();
    let joined: Vec<Json> = parts.iter().flat_map(|part| part.iter().cloned()).collect();
    replaced.insert(conversation_key(surface).to_owned(), Json::List(joined));
    replaced
}
