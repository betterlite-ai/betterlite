use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::adoption::PreparedHidden;
use crate::routing_decision_headers::{RoutingValue, replace_complexity_headers};

// merge_fallback_hidden_params: the fallback's values win and complexity headers it did not send drop.
pub(super) fn merged(existing: &JsonObject, prepared: &PreparedHidden) -> JsonObject {
    let raw_headers = header_map(existing);
    let present: BTreeMap<String, RoutingValue> = raw_headers
        .iter()
        .map(|(key, value)| (key.clone(), routing_value(value)))
        .collect();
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
    for key in kept.keys() {
        match text_headers.get(key) {
            Some(text) => {
                merged_headers.insert(key.clone(), Json::Text(text.clone()));
            }
            None => {
                if let Some(value) = raw_headers.get(key) {
                    merged_headers.insert(key.clone(), value.clone());
                }
            }
        }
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
fn header_map(hidden: &JsonObject) -> JsonObject {
    match hidden.get("additional_headers") {
        Some(Json::Object(fields)) => fields.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonObject::new()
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
