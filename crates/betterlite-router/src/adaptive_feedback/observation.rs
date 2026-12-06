use std::collections::BTreeMap;

use betterlite_logging::python_json;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ToolCall;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::adaptive_classification::constants::{
    ADAPTIVE_MODEL_HEADER, CHOSEN_MODEL_KEY, SIGNAL_GATE_MIN_MESSAGES,
};
use crate::feedback_signals::turn::ToolResult;

const IDENTITY_FIELDS: [&str; 4] = [
    "user_api_key_hash",
    "user_api_key_team_id",
    "user_api_key_user_id",
    "user_api_key_end_user_id",
];

pub const SUCCESS_STATUS: i64 = 200;
pub const DEFAULT_FAILURE_STATUS: i64 = 500;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObservedMessage {
    pub role: Option<String>,
    pub content: Option<Json>,
    pub is_error: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AssistantObservation {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CallObservation {
    pub litellm_params: Option<Json>,
    pub messages: Vec<ObservedMessage>,
    pub response: Option<AssistantObservation>,
    pub response_status: Option<i64>,
    pub exception_status: Option<i64>,
}

#[must_use]
pub fn resolve_session_key(observation: &CallObservation) -> Option<String> {
    let params = object(observation.litellm_params.as_ref());
    if let Some(session_id) = params
        .and_then(|fields| fields.get("litellm_session_id"))
        .and_then(text)
    {
        return Some(session_id.to_owned());
    }
    let metadata = params.and_then(|fields| fields.get("metadata"));
    if let Some(Json::Object(fields)) = metadata {
        let explicit = fields
            .get("session_id")
            .and_then(text)
            .or_else(|| fields.get("litellm_session_id").and_then(text));
        if let Some(session_id) = explicit {
            return Some(session_id.to_owned());
        }
    }
    if observation.messages.len() < SIGNAL_GATE_MIN_MESSAGES {
        return None;
    }
    let anchor = observation.messages.get(..SIGNAL_GATE_MIN_MESSAGES)?;
    let mut payload = identity_text(metadata);
    payload.push('|');
    payload.push_str(&python_sorted_dumps(&anchor_json(anchor)));
    Some(hex::encode(Sha256::digest(payload.as_bytes())))
}

#[must_use]
pub fn chosen_model(observation: &CallObservation) -> Option<&str> {
    let params = object(observation.litellm_params.as_ref())?;
    let Some(Json::Object(metadata)) = params.get("metadata") else {
        return None;
    };
    metadata.get(CHOSEN_MODEL_KEY).and_then(text)
}

#[must_use]
pub fn last_user_content(messages: &[ObservedMessage]) -> Option<String> {
    for message in messages.iter().rev() {
        if message.role.as_deref() != Some("user") {
            continue;
        }
        return user_content(message.content.as_ref());
    }
    None
}

#[must_use]
pub fn recent_tool_results(messages: &[ObservedMessage]) -> Vec<ToolResult> {
    let mut results = Vec::new();
    for message in messages.iter().rev() {
        if message.role.as_deref() != Some("tool") {
            break;
        }
        results.push(ToolResult {
            content: tool_content(message.content.as_ref()),
            is_error: message.is_error,
        });
    }
    results.reverse();
    results
}

#[must_use]
pub fn response_headers(metadata: Option<&Json>) -> Option<BTreeMap<String, String>> {
    let fields = object(metadata)?;
    let chosen = fields.get(CHOSEN_MODEL_KEY).and_then(text)?;
    let mut headers = BTreeMap::new();
    headers.insert(ADAPTIVE_MODEL_HEADER.to_owned(), chosen.to_owned());
    Some(headers)
}

#[must_use]
pub fn failure_status(response_status: Option<i64>, exception_status: Option<i64>) -> i64 {
    match (response_status, exception_status) {
        (Some(status), _other) => status,
        (None, Some(status)) => status,
        (None, None) => DEFAULT_FAILURE_STATUS,
    }
}

fn object(value: Option<&Json>) -> Option<&IndexMap<String, Json>> {
    let Some(Json::Object(fields)) = value else {
        return None;
    };
    Some(fields)
}

fn text(value: &Json) -> Option<&str> {
    let Json::Text(text) = value else {
        return None;
    };
    Some(text)
}

fn user_content(content: Option<&Json>) -> Option<String> {
    let Some(content) = content else {
        return None;
    };
    match content {
        Json::Text(text) => Some(text.clone()),
        Json::List(parts) => first_text_part(parts),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => None,
    }
}

fn first_text_part(parts: &[Json]) -> Option<String> {
    for part in parts {
        let Json::Object(fields) = part else {
            continue;
        };
        let Some(Json::Text(kind)) = fields.get("type") else {
            continue;
        };
        if kind.as_str() != "text" {
            continue;
        }
        let Some(Json::Text(text)) = fields.get("text") else {
            return None;
        };
        return Some(text.clone());
    }
    None
}

fn tool_content(content: Option<&Json>) -> Option<String> {
    let Some(content) = content else {
        return None;
    };
    let Json::Text(text) = content else {
        return None;
    };
    Some(text.clone())
}

fn identity_text(metadata: Option<&Json>) -> String {
    let fields = object(metadata);
    let mut identity = String::new();
    for (position, name) in IDENTITY_FIELDS.iter().enumerate() {
        if position != 0 {
            identity.push(':');
        }
        let value = fields.and_then(|fields| fields.get(*name)).and_then(text);
        if let Some(value) = value {
            identity.push_str(value);
        }
    }
    identity
}

fn anchor_json(anchor: &[ObservedMessage]) -> Json {
    let mut entries = Vec::with_capacity(anchor.len());
    for message in anchor {
        let mut fields = IndexMap::new();
        fields.insert(
            "content".to_owned(),
            message.content.clone().unwrap_or(Json::Null),
        );
        fields.insert(
            "role".to_owned(),
            message
                .role
                .as_ref()
                .map_or(Json::Null, |role| Json::Text(role.clone())),
        );
        entries.push(Json::Object(fields));
    }
    Json::List(entries)
}

fn python_sorted_dumps(value: &Json) -> String {
    match value {
        Json::List(items) => {
            let mut out = String::from("[");
            for (position, item) in items.iter().enumerate() {
                if position != 0 {
                    out.push_str(", ");
                }
                out.push_str(&python_sorted_dumps(item));
            }
            out.push(']');
            out
        }
        Json::Object(fields) => {
            let mut entries: Vec<(&String, &Json)> = fields.iter().collect();
            entries.sort_unstable_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
            let mut out = String::from("{");
            for (position, (name, item)) in entries.into_iter().enumerate() {
                if position != 0 {
                    out.push_str(", ");
                }
                out.push_str(&python_json::dumps(&Json::Text(name.clone())));
                out.push_str(": ");
                out.push_str(&python_sorted_dumps(item));
            }
            out.push('}');
            out
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => python_json::dumps(value),
    }
}
