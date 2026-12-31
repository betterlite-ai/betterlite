use super::delta_fields;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::stream::chunk::Chunk;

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
// The gateway's MCP loop writes these into the delta before the relay reads it, so they aren't provider output.
const MCP_KEYS: [&str; 3] = ["mcp_list_tools", "mcp_tool_calls", "mcp_call_results"];

// A provider's id, created and fingerprint replace the chunk's own only on the rendered frame, so the stream keeps its identity.
#[derive(Default)]
pub(crate) struct StreamIdentity {
    id: Option<String>,
    created: Option<u64>,
    fingerprint: Option<String>,
}

impl StreamIdentity {
    pub(crate) fn render(&self, chunk: &Chunk) -> serde_json::Result<JsonObject> {
        let mut shown = chunk.clone();
        if let Some(id) = &self.id {
            shown.id.clone_from(id);
        }
        if let Some(created) = self.created {
            shown.created = created;
        }
        if let Some(fingerprint) = &self.fingerprint {
            shown.system_fingerprint = Some(fingerprint.clone());
        }
        serde_json::to_vec(&shown).and_then(|bytes| serde_json::from_slice(&bytes))
    }
}

#[derive(Default)]
struct Decision {
    output: bool,
    fingerprint: bool,
    preserved: bool,
}

// LiteLLM copies the chunk's provider object onto its root, then the chunk's own branch decides which root values win.
pub(super) fn lift(body: &mut JsonObject) -> (Option<JsonObject>, JsonObject, StreamIdentity) {
    normalize_reasoning(body);
    let decision = decide(body);
    let extras: JsonObject = body
        .extract_if(.., |key, _value| !RESERVED.contains(&key.as_str()))
        .collect();
    let supplied = body.shift_remove(PROVIDER);
    let Some(Json::Object(provider)) = supplied else {
        return (None, kept(extras, &decision), StreamIdentity::default());
    };
    let identity = overrides(body, &provider, &decision);
    let mut root = JsonObject::new();
    for (key, value) in &provider {
        let copied = !matches!(value, Json::Null)
            && !key.starts_with('_')
            && !RESERVED.contains(&key.as_str())
            && (key != "citations" || !decision.output);
        if copied {
            root.insert(key.clone(), value.clone());
        }
    }
    root.extend(kept(extras, &decision));
    (Some(provider), root, identity)
}

// Only the branches that call preserve_upstream_non_openai_attributes put the event's own root extras back.
fn kept(extras: JsonObject, decision: &Decision) -> JsonObject {
    if !decision.preserved {
        return JsonObject::new();
    }
    extras
        .into_iter()
        .filter(|(key, value)| !key.starts_with('_') && !matches!(value, Json::Null))
        .collect()
}

// An event without its own id or created takes the provider's into the typed parse, so only a held value is swapped.
fn overrides(body: &mut JsonObject, provider: &JsonObject, decision: &Decision) -> StreamIdentity {
    let mut identity = StreamIdentity::default();
    if let Some(Json::Text(id)) = provider.get("id") {
        if matches!(body.get("id"), Some(Json::Text(_))) {
            identity.id = Some(id.clone());
        } else {
            body.insert(String::from("id"), Json::Text(id.clone()));
        }
    }
    if let Some(Json::Number(created)) = provider.get("created")
        && let Some(count) = created.as_u64()
    {
        if matches!(body.get("created"), Some(Json::Number(held)) if held.is_u64()) {
            identity.created = Some(count);
        } else {
            body.insert(String::from("created"), Json::Number(created.clone()));
        }
    }
    if let Some(Json::Text(fingerprint)) = provider.get("system_fingerprint")
        && !decision.fingerprint
    {
        identity.fingerprint = Some(fingerprint.clone());
    }
    identity
}

// Delta maps a provider's reasoning onto reasoning_content unless the provider already sent that field.
fn normalize_reasoning(body: &mut JsonObject) {
    let Some(Json::List(choices)) = body.get_mut("choices") else {
        return;
    };
    for delta in choices.iter_mut().filter_map(delta_fields) {
        if delta
            .get("reasoning_content")
            .is_none_or(|value| matches!(value, Json::Null))
            && let Some(reasoning) = delta.shift_remove("reasoning")
        {
            delta.insert(String::from("reasoning_content"), reasoning);
        }
    }
}

fn decide(body: &JsonObject) -> Decision {
    let Some(Json::List(choices)) = body.get("choices") else {
        return Decision::default();
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return Decision::default();
    };
    let Some(Json::Object(delta)) = choice.get("delta") else {
        return Decision::default();
    };
    let given = |fields: &JsonObject, key: &str| {
        fields
            .get(key)
            .is_some_and(|value| !matches!(value, Json::Null))
    };
    let finished = given(choice, "finish_reason");
    let provided = |fields: &JsonObject| {
        fields.is_empty() || fields.keys().any(|key| !MCP_KEYS.contains(&key.as_str()))
    };
    let output = matches!(delta.get("content"), Some(Json::Text(text)) if !text.is_empty())
        || matches!(delta.get("tool_calls"), Some(Json::List(calls)) if !calls.is_empty())
        || OUTPUT_KEYS.into_iter().any(|key| given(delta, key))
        || matches!(delta.get(PROVIDER), Some(Json::Object(fields)) if provided(fields))
        || (given(delta, "role") && !finished);
    let calls = given(delta, "tool_calls") || given(delta, "function_call");
    Decision {
        output,
        fingerprint: output || calls,
        preserved: output || finished,
    }
}
