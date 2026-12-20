use betterlite_models::decisions::Json;
use indexmap::IndexMap;

pub(super) type JsonObject = IndexMap<String, Json>;

pub(super) const fn as_object(value: &Json) -> Option<&JsonObject> {
    match value {
        Json::Object(map) => Some(map),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(super) const fn as_object_mut(value: &mut Json) -> Option<&mut JsonObject> {
    match value {
        Json::Object(map) => Some(map),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(super) const fn as_list(value: &Json) -> Option<&Vec<Json>> {
    match value {
        Json::List(items) => Some(items),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => None,
    }
}

pub(super) fn as_text(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
