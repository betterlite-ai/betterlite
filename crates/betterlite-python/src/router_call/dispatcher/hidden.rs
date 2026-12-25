use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_options::mock::MockMessage;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_sdk::call_setup::RequestMap;

#[cfg_attr(test, mutants::skip)]
pub(super) fn hidden_params_of(forwarded: &RequestMap, typed_base: Option<&str>) -> HiddenParams {
    let model_info = object_at(forwarded, "model_info").or_else(|| {
        object_at(forwarded, "litellm_metadata")
            .and_then(|metadata| object_at(metadata, "model_info"))
    });
    let model_id = model_info
        .and_then(|fields| fields.get("id"))
        .cloned()
        .unwrap_or(Json::Null);
    let api_base = match forwarded.get("api_base") {
        Some(value) => value.clone(),
        None => typed_base.map_or(Json::Null, |base| Json::Text(base.to_owned())),
    };
    let mut hidden = HiddenParams::new();
    hidden.insert(String::from("api_base"), api_base);
    hidden.insert(String::from("model_id"), model_id);
    hidden.insert(
        String::from("additional_headers"),
        Json::Object(JsonObject::new()),
    );
    hidden
}

#[cfg_attr(test, mutants::skip)]
fn object_at<'map>(map: &'map RequestMap, key: &str) -> Option<&'map JsonObject> {
    match map.get(key) {
        Some(Json::Object(fields)) => Some(fields),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn stamp_hidden(
    outcome: MessagesNativeCallResult,
    hidden: &HiddenParams,
) -> Result<MessagesNativeCallResult, MessagesFailure> {
    match outcome {
        MessagesNativeCallResult::Mock(message) => {
            let mut body = mock_json(message.as_ref())?;
            set_hidden(&mut body, hidden);
            Ok(MessagesNativeCallResult::Native(Box::new(
                MessagesEntryResult::Response(body),
            )))
        }
        MessagesNativeCallResult::Native(entry) => {
            let stamped = match *entry {
                MessagesEntryResult::Response(mut body) => {
                    set_hidden(&mut body, hidden);
                    MessagesEntryResult::Response(body)
                }
                other @ (MessagesEntryResult::Stream(_) | MessagesEntryResult::None) => other,
            };
            Ok(MessagesNativeCallResult::Native(Box::new(stamped)))
        }
        other @ (MessagesNativeCallResult::Mcp(_)
        | MessagesNativeCallResult::Responses(_)
        | MessagesNativeCallResult::Chat(_)) => Ok(other),
    }
}

#[cfg_attr(test, mutants::skip)]
fn mock_json(message: &MockMessage) -> Result<Json, MessagesFailure> {
    let encoded = serde_json::to_string(message)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    serde_json::from_str(&encoded).map_err(|error| MessagesFailure::plain(error.to_string()))
}

#[cfg_attr(test, mutants::skip)]
fn set_hidden(body: &mut Json, hidden: &HiddenParams) {
    let Json::Object(fields) = body else {
        return;
    };
    let entry = fields
        .entry(String::from("_hidden_params"))
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if let Json::Object(existing) = entry {
        for (key, value) in hidden {
            existing.entry(key.clone()).or_insert_with(|| value.clone());
        }
    } else {
        *entry = Json::Object(hidden.clone());
    }
}
