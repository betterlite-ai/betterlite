use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::unified_dispatch::registry::ResponseKind;

// the response class LiteLLM's _infer_call_type reads with isinstance
#[must_use]
pub(super) fn response_kind(body: &GuardrailValue) -> ResponseKind {
    let GuardrailValue::Object(fields) = body else {
        return ResponseKind::Other;
    };
    object_kind(fields)
        .or_else(|| find_list_kind(fields))
        .unwrap_or_else(|| other_kind(fields))
}

fn object_kind(fields: &BTreeMap<String, GuardrailValue>) -> Option<ResponseKind> {
    let GuardrailValue::Text(kind) = fields.get("object")? else {
        return None;
    };
    match kind.as_str() {
        "chat.completion" | "chat.completion.chunk" => Some(ResponseKind::ChatCompletion),
        "text_completion" | "text_completion.chunk" => Some(ResponseKind::TextCompletion),
        _ => None,
    }
}

fn first_object<'fields>(
    fields: &'fields BTreeMap<String, GuardrailValue>,
    key: &str,
) -> Option<&'fields BTreeMap<String, GuardrailValue>> {
    let GuardrailValue::Array(items) = fields.get(key)? else {
        return None;
    };
    let GuardrailValue::Object(first) = items.first()? else {
        return None;
    };
    Some(first)
}

fn find_list_kind(fields: &BTreeMap<String, GuardrailValue>) -> Option<ResponseKind> {
    let choices = first_object(fields, "choices");
    let chat =
        choices.is_some_and(|first| first.contains_key("message") || first.contains_key("delta"));
    if chat {
        return Some(ResponseKind::ChatCompletion);
    }
    let text = choices.is_some_and(|first| first.contains_key("text"));
    if text {
        return Some(ResponseKind::TextCompletion);
    }
    let item = first_object(fields, "data")?;
    if item.contains_key("embedding") {
        return Some(ResponseKind::Embedding);
    }
    let is_image = item.contains_key("url")
        || item.contains_key("b64_json")
        || item.contains_key("revised_prompt");
    is_image.then_some(ResponseKind::Image)
}

fn other_kind(fields: &BTreeMap<String, GuardrailValue>) -> ResponseKind {
    if matches!(fields.get("results"), Some(GuardrailValue::Array(_))) {
        return ResponseKind::Rerank;
    }
    let jsonrpc = matches!(fields.get("jsonrpc"), Some(GuardrailValue::Text(_)));
    if jsonrpc && (fields.contains_key("result") || fields.contains_key("error")) {
        return ResponseKind::SendMessage;
    }
    if matches!(fields.get("text"), Some(GuardrailValue::Text(_))) {
        return ResponseKind::Transcription;
    }
    ResponseKind::Other
}
