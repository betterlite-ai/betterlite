use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::routing_decision_headers::{RoutingValue, replace_complexity_headers};

// FallbackAwareAnthropicMessagesStream.merge_fallback_hidden_params: the fallback's values win, and the
// complexity headers it did not send are dropped rather than kept from the failed attempt.
pub(super) fn merged(existing: &JsonObject, prepared: &PreparedHidden) -> JsonObject {
    let present = headers(existing);
    let text_headers: BTreeMap<String, String> = prepared
        .headers
        .iter()
        .filter_map(|(key, value)| match value {
            Json::Text(text) => Some((key.clone(), text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect();
    let kept = replace_complexity_headers(&present, &text_headers);
    let mut hidden = existing.clone();
    for (key, value) in &prepared.hidden {
        hidden.insert(key.clone(), value.clone());
    }
    let mut merged_headers = JsonObject::new();
    for (key, value) in kept {
        merged_headers.insert(key, json_value(value));
    }
    // replace_complexity_router_headers keeps every new header, not only the string-valued ones
    for (key, value) in &prepared.headers {
        if !matches!(value, Json::Text(_)) {
            merged_headers.insert(key.clone(), value.clone());
        }
    }
    hidden.insert(
        String::from("additional_headers"),
        Json::Object(merged_headers),
    );
    hidden
}

// the wrapper's own additional_headers, or an empty map when the source carried none
fn headers(hidden: &JsonObject) -> BTreeMap<String, RoutingValue> {
    match hidden.get("additional_headers") {
        Some(Json::Object(fields)) => fields
            .iter()
            .map(|(key, value)| (key.clone(), routing_value(value)))
            .collect(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            BTreeMap::new()
        }
    }
}

fn routing_value(value: &Json) -> RoutingValue {
    match value {
        Json::Null => RoutingValue::Null,
        Json::Bool(flag) => RoutingValue::Bool(*flag),
        Json::Number(number) => RoutingValue::Number(number.clone()),
        Json::Text(text) => RoutingValue::String(text.clone()),
        Json::List(items) => RoutingValue::Array(items.iter().map(routing_value).collect()),
        Json::Object(fields) => RoutingValue::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), routing_value(value)))
                .collect(),
        ),
    }
}

fn json_value(value: RoutingValue) -> Json {
    match value {
        RoutingValue::Null => Json::Null,
        RoutingValue::Bool(flag) => Json::Bool(flag),
        RoutingValue::Number(number) => Json::Number(number),
        RoutingValue::String(text) => Json::Text(text),
        RoutingValue::Array(items) => Json::List(items.into_iter().map(json_value).collect()),
        RoutingValue::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, json_value(value)))
                .collect(),
        ),
    }
}
