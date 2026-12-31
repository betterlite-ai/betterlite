use betterlite_models::{decisions::Json, model_registration::JsonObject};

const PROVIDER: &str = "provider_specific_fields";
// The keys the typed Chunk owns, plus the provider object itself, never come from a provider extension.
const RESERVED: [&str; 9] = [
    "id",
    "object",
    "created",
    "model",
    "choices",
    "usage",
    "system_fingerprint",
    "service_tier",
    PROVIDER,
];
const OUTPUT_KEYS: [&str; 4] = [
    "function_call",
    "reasoning_content",
    "annotations",
    "reasoning_items",
];

// LiteLLM copies the chunk's provider object onto its root, then a chunk with output takes back its own fingerprint and citations.
pub(super) fn lift(body: &mut JsonObject) -> (Option<JsonObject>, JsonObject) {
    let reset = carries_output(body);
    let extras: JsonObject = body
        .extract_if(.., |key, _value| !RESERVED.contains(&key.as_str()))
        .collect();
    let supplied = body.shift_remove(PROVIDER);
    let provider = if let Some(Json::Object(fields)) = supplied {
        Some(fields)
    } else {
        None
    };
    let mut root = JsonObject::new();
    for (key, value) in provider.iter().flatten() {
        let copied = !matches!(value, Json::Null)
            && match key.as_str() {
                "id" => matches!(value, Json::Text(_)),
                "created" => matches!(value, Json::Number(number) if number.is_u64()),
                "system_fingerprint" => !reset && matches!(value, Json::Text(_)),
                "citations" => !reset,
                name => !RESERVED.contains(&name),
            };
        if copied {
            root.insert(key.clone(), value.clone());
        }
    }
    root.extend(
        extras
            .into_iter()
            .filter(|(_key, value)| !matches!(value, Json::Null)),
    );
    (provider, root)
}

// The MCP metadata already sits in the delta's provider object here, so only the provider's own output counts.
fn carries_output(body: &JsonObject) -> bool {
    let Some(Json::List(choices)) = body.get("choices") else {
        return false;
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return false;
    };
    let Some(Json::Object(delta)) = choice.get("delta") else {
        return false;
    };
    let given = |fields: &JsonObject, key: &str| {
        fields
            .get(key)
            .is_some_and(|value| !matches!(value, Json::Null))
    };
    matches!(delta.get("content"), Some(Json::Text(text)) if !text.is_empty())
        || matches!(delta.get("tool_calls"), Some(Json::List(calls)) if !calls.is_empty())
        || OUTPUT_KEYS.into_iter().any(|key| given(delta, key))
        || (given(delta, "role") && !given(choice, "finish_reason"))
}
