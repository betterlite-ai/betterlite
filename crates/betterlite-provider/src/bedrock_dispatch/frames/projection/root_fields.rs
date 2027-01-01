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
pub(crate) struct StreamIdentity {
    id: Option<String>,
    created: Option<u64>,
    fingerprint: Option<String>,
    pub(crate) finish_reason: Option<String>,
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
        if let Some(reason) = &self.finish_reason
            && let Some(choice) = shown.choices.first_mut()
        {
            choice.finish_reason = Some(reason.clone());
        }
        let bytes = serde_json::to_vec(&shown)?;
        serde_json::from_slice(&bytes)
    }
}

// LiteLLM's chunk handler sends a chunk with output, sends a finished one as the terminal chunk, and holds the rest.
#[derive(Default)]
enum Branch {
    Output,
    Terminal,
    #[default]
    Held,
}

#[derive(Default)]
struct Decision {
    branch: Branch,
    calls: bool,
    finish_reason: Option<String>,
}

// LiteLLM copies the chunk's provider object onto its root, then the chunk's own branch decides which root values win.
pub(super) fn lift(body: &mut JsonObject) -> (Option<JsonObject>, JsonObject, StreamIdentity) {
    normalize_reasoning(body);
    let decision = decide(body);
    let extras: JsonObject = body
        .extract_if(.., |key, _value| !RESERVED.contains(&key.as_str()))
        .collect();
    let supplied = body.shift_remove(PROVIDER);
    let provider = if let Some(Json::Object(fields)) = supplied {
        Some(fields)
    } else {
        None
    };
    let identity = overrides(body, provider.as_ref(), &decision);
    let mut root = JsonObject::new();
    for (key, value) in provider.iter().flatten() {
        let copied = !matches!(value, Json::Null)
            && !key.starts_with('_')
            && !RESERVED.contains(&key.as_str())
            && (key != "citations" || !matches!(decision.branch, Branch::Output));
        if copied {
            root.insert(key.clone(), value.clone());
        }
    }
    // Only the branches that call preserve_upstream_non_openai_attributes put the event's own root extras back.
    if !matches!(decision.branch, Branch::Held) {
        let public = extras
            .into_iter()
            .filter(|(key, value)| !key.starts_with('_') && !matches!(value, Json::Null));
        root.extend(public);
    }
    (provider, root, identity)
}

// An event without its own id or created takes the provider's into the typed parse, so only a held value is overridden.
fn overrides(
    body: &mut JsonObject,
    provider: Option<&JsonObject>,
    decision: &Decision,
) -> StreamIdentity {
    let mut identity = StreamIdentity {
        id: None,
        created: None,
        fingerprint: None,
        finish_reason: decision.finish_reason.clone(),
    };
    let Some(fields) = provider else {
        return identity;
    };
    if let Some(Json::Text(id)) = fields.get("id") {
        if matches!(body.get("id"), Some(Json::Text(_))) {
            identity.id = Some(id.clone());
        } else {
            body.insert(String::from("id"), Json::Text(id.clone()));
        }
    }
    if let Some(Json::Number(created)) = fields.get("created")
        && let Some(count) = created.as_u64()
    {
        if matches!(body.get("created"), Some(Json::Number(held)) if held.is_u64()) {
            identity.created = Some(count);
        } else {
            body.insert(String::from("created"), Json::Number(created.clone()));
        }
    }
    if let Some(Json::Text(fingerprint)) = fields.get("system_fingerprint")
        && !decision.calls
        && !matches!(decision.branch, Branch::Output)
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
    if let Some(Json::List(choices)) = body.get("choices")
        && let Some(Json::Object(choice)) = choices.first()
        && let Some(Json::Object(delta)) = choice.get("delta")
    {
        return decide_choice(choice, delta);
    }
    Decision::default()
}

fn decide_choice(choice: &JsonObject, delta: &JsonObject) -> Decision {
    let given = |fields: &JsonObject, key: &str| {
        fields
            .get(key)
            .is_some_and(|value| !matches!(value, Json::Null))
    };
    let finished = given(choice, "finish_reason");
    let metadata = if let Some(Json::Object(fields)) = delta.get(PROVIDER) {
        Some(fields)
    } else {
        None
    };
    let provided = metadata.is_some_and(|fields| {
        fields.is_empty() || fields.keys().any(|key| !MCP_KEYS.contains(&key.as_str()))
    });
    let output = matches!(delta.get("content"), Some(Json::Text(text)) if !text.is_empty())
        || matches!(delta.get("tool_calls"), Some(Json::List(calls)) if !calls.is_empty())
        || OUTPUT_KEYS.into_iter().any(|key| given(delta, key))
        || provided
        || (given(delta, "role") && !finished);
    let branch = match (output, finished) {
        (true, _) => Branch::Output,
        (false, true) => Branch::Terminal,
        (false, false) => Branch::Held,
    };
    // The MCP loop's last chunk has no provider output, so LiteLLM sends it as the terminal chunk; a follow-up round needs call results.
    let looping = !output && metadata.is_some_and(|fields| given(fields, "mcp_call_results"));
    let finish_reason = if let Some(Json::Text(reason)) = choice.get("finish_reason")
        && looping
    {
        Some(reason.clone())
    } else {
        None
    };
    Decision {
        branch,
        calls: given(delta, "tool_calls") || given(delta, "function_call"),
        finish_reason,
    }
}
