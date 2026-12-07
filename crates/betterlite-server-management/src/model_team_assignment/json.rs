use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

// exclude_none over a pydantic model: a null reads as absent and every other value is kept.
#[must_use]
pub fn without_nulls(object: &JsonObject) -> JsonObject {
    object
        .iter()
        .filter(|(_key, value)| !matches!(value, Json::Null))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[must_use]
pub fn text_field<'json>(object: &'json JsonObject, field: &str) -> Option<&'json str> {
    match object.get(field) {
        Some(Json::Text(text)) => Some(text),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

#[must_use]
pub fn object_field<'json>(object: &'json JsonObject, field: &str) -> Option<&'json JsonObject> {
    match object.get(field) {
        Some(Json::Object(inner)) => Some(inner),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}
