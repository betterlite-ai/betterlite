use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_guardrails::guardrail_message_scope::blocked_usage::blocked_response_usage;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::responses_translation::block_events::guardrail_json::blocked_original_response;
use serde_json::Number;
use uuid::Uuid;

// The blocked branch's Anthropic message, built in LiteLLM's key order
pub(crate) fn blocked_message(failure: &ModifyResponseFailure) -> JsonObject {
    let mut content = JsonObject::new();
    content.insert("type".to_owned(), Json::Text("text".to_owned()));
    content.insert("text".to_owned(), Json::Text(failure.message.clone()));
    let mut message = JsonObject::new();
    message.insert(
        "id".to_owned(),
        Json::Text(format!("msg_{}", Uuid::new_v4())),
    );
    message.insert("type".to_owned(), Json::Text("message".to_owned()));
    message.insert("role".to_owned(), Json::Text("assistant".to_owned()));
    message.insert(
        "content".to_owned(),
        Json::List(vec![Json::Object(content)]),
    );
    message.insert("model".to_owned(), Json::Text(failure.model.clone()));
    message.insert("stop_reason".to_owned(), Json::Text("end_turn".to_owned()));
    message.insert("usage".to_owned(), Json::Object(blocked_usage(failure)));
    message
}

fn blocked_usage(failure: &ModifyResponseFailure) -> JsonObject {
    let original = failure
        .original_response
        .as_ref()
        .map(|value| serde_json::to_value(value).unwrap_or(JsonValue::Null));
    let response = blocked_original_response(original.as_ref());
    let usage = blocked_response_usage(&response);
    let mut fields = JsonObject::new();
    fields.insert(
        "input_tokens".to_owned(),
        Json::Number(Number::from(usage.input_tokens)),
    );
    fields.insert(
        "output_tokens".to_owned(),
        Json::Number(Number::from(usage.output_tokens)),
    );
    fields
}

pub(crate) fn guardrail_map(fields: &BTreeMap<String, GuardrailValue>) -> JsonMap {
    fields
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                serde_json::to_value(value).unwrap_or(JsonValue::Null),
            )
        })
        .collect()
}

pub(crate) fn guardrail_object(fields: &BTreeMap<String, GuardrailValue>) -> JsonObject {
    guardrail_map(fields)
        .into_iter()
        .filter_map(|(name, value)| decision_json(&value).map(|value| (name, value)))
        .collect()
}

// The generator's request data keeps LiteLLM's insertion order, so a sorted map becomes an ordered one here
pub(crate) fn decision_object(data: &JsonMap) -> JsonObject {
    data.iter()
        .filter_map(|(name, value)| decision_json(value).map(|value| (name.clone(), value)))
        .collect()
}

fn decision_json(value: &JsonValue) -> Option<Json> {
    match value {
        JsonValue::Null => Some(Json::Null),
        JsonValue::Bool(flag) => Some(Json::Bool(*flag)),
        JsonValue::Number(number) => Some(Json::Number(number.clone())),
        JsonValue::String(text) => Some(Json::Text(text.clone())),
        JsonValue::Array(items) => {
            Some(Json::List(items.iter().filter_map(decision_json).collect()))
        }
        JsonValue::Object(fields) => Some(Json::Object(
            fields
                .iter()
                .filter_map(|(name, value)| decision_json(value).map(|value| (name.clone(), value)))
                .collect(),
        )),
    }
}

// _strip_total_tokens_from_anthropic_response: only an object-valued root usage loses the key
pub(crate) fn strip_total_tokens(body: &mut JsonMap) {
    if let Some(JsonValue::Object(usage)) = body.get_mut("usage") {
        usage.remove("total_tokens");
    }
}
