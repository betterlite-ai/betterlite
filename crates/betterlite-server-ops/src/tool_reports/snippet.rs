use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

const SNIPPET_MAX_LEN: usize = 200;

// Messages come first; the proxy server request answers next and its fallback closes the chain.
#[must_use]
pub fn input_snippet_for_tool_log(
    messages: Option<&JsonData>,
    proxy_server_request: Option<&JsonData>,
) -> Option<String> {
    if let Some(snippet) = messages.and_then(snippet_str) {
        return Some(snippet);
    }
    let source = proxy_server_request?;
    let parsed;
    let value = match source {
        JsonData::String(text) => match serde_json::from_str::<JsonData>(text) {
            Ok(parsed_value) => {
                parsed = parsed_value;
                &parsed
            }
            Err(_) => return snippet_str(source),
        },
        other @ JsonData::Null
        | other @ JsonData::Bool(_)
        | other @ JsonData::Number(_)
        | other @ JsonData::Array(_)
        | other @ JsonData::Object(_) => other,
    };
    if let JsonData::Object(fields) = value
        && let Some(messages_value) = request_messages(fields)
        && let Some(snippet) = snippet_str(messages_value)
    {
        return Some(snippet);
    }
    snippet_str(value)
}

fn request_messages(fields: &BTreeMap<String, JsonData>) -> Option<&JsonData> {
    if let Some(messages) = fields
        .get("messages")
        .filter(|value| !matches!(value, JsonData::Null))
    {
        return Some(messages);
    }
    if let Some(JsonData::Object(body)) = fields.get("body") {
        return body.get("messages");
    }
    None
}

fn snippet_str(value: &JsonData) -> Option<String> {
    let text = match value {
        JsonData::Null => return None,
        JsonData::String(text) => text.clone(),
        JsonData::Array(items) => snippet_parts(items),
        other @ JsonData::Bool(_) | other @ JsonData::Number(_) | other @ JsonData::Object(_) => {
            serde_json::to_string(other).unwrap_or_default()
        }
    };
    if text.is_empty() || text == "{}" {
        return None;
    }
    if text.chars().count() > SNIPPET_MAX_LEN {
        let truncated: String = text.chars().take(SNIPPET_MAX_LEN).collect();
        return Some(format!("{truncated}..."));
    }
    Some(text)
}

fn snippet_parts(items: &[JsonData]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let part = match item {
            JsonData::Object(fields) => match fields.get("content") {
                Some(JsonData::String(content)) => content.clone(),
                Some(content) => serde_json::to_string(content).unwrap_or_default(),
                None => serde_json::to_string(item).unwrap_or_default(),
            },
            other @ JsonData::Null
            | other @ JsonData::Bool(_)
            | other @ JsonData::Number(_)
            | other @ JsonData::String(_)
            | other @ JsonData::Array(_) => serde_json::to_string(other).unwrap_or_default(),
        };
        parts.push(part);
    }
    parts.join(" ")
}
