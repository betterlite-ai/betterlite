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
        .or_else(|| choice_kind(fields))
        .or_else(|| data_kind(fields))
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

fn choice_kind(fields: &BTreeMap<String, GuardrailValue>) -> Option<ResponseKind> {
    let GuardrailValue::Array(choices) = fields.get("choices")? else {
        return None;
    };
    let GuardrailValue::Object(first) = choices.first()? else {
        return None;
    };
    if first.contains_key("message") || first.contains_key("delta") {
        return Some(ResponseKind::ChatCompletion);
    }
    first
        .contains_key("text")
        .then_some(ResponseKind::TextCompletion)
}

fn data_kind(fields: &BTreeMap<String, GuardrailValue>) -> Option<ResponseKind> {
    let GuardrailValue::Array(items) = fields.get("data")? else {
        return None;
    };
    let GuardrailValue::Object(item) = items.first()? else {
        return None;
    };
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
