use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

pub(super) const RETRY_SKIPPED: &str = "__b8630_retry_skipped";

pub(super) fn text_of<'fields>(fields: &'fields JsonObject, key: &str) -> Option<&'fields str> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

pub(super) fn object_of(fields: &JsonObject, key: &str) -> JsonObject {
    match fields.get(key) {
        Some(Json::Object(value)) => value.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonObject::new()
        }
    }
}

pub(super) fn list_of(fields: &JsonObject, key: &str) -> Vec<Json> {
    match fields.get(key) {
        Some(Json::List(value)) => value.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Vec::new()
        }
    }
}

pub(super) const fn enabled_flag(fields: &JsonObject, key: &str) -> bool {
    matches!(fields.get(key), Some(Json::Bool(true)))
}
