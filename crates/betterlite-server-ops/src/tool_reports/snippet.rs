use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

const SNIPPET_MAX_LEN: usize = 200;

// LiteLLM reads messages first, then proxy_server_request's messages, then its fallback representation.
// An absent or null value is unset; any other value is read as given, per docs/compatibility.md.
pub fn input_snippet_for_tool_log(
    messages: Option<&JsonData>,
    proxy_server_request: Option<&JsonData>,
) -> Option<String> {
    if let Some(value) = messages.filter(|value| !matches!(value, JsonData::Null))
        && let Some(snippet) = snippet_str(value)
    {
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
        other => other,
    };
    if let JsonData::Object(fields) = value
        && let Some(messages_value) = request_messages(fields)
        && let Some(snippet) = snippet_str(messages_value)
    {
        return Some(snippet);
    }
    snippet_str(value)
}

fn request_messages<'a>(fields: &'a BTreeMap<String, JsonData>) -> Option<&'a JsonData> {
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
        other => render(other),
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
                Some(content) => render(content),
                None => render(item),
            },
            other => render(other),
        };
        parts.push(part);
    }
    parts.join(" ")
}

fn render(value: &JsonData) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(_) => String::new(),
    }
}
