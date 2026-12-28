use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

// Json is serde-untagged over the same JSON values, so its Deserialize impl is the one conversion from the wire types
#[must_use]
pub fn decision(value: &JsonValue) -> Json {
    serde_json::from_value::<Json>(value.clone()).unwrap_or_else(|error| {
        tracing::debug!(%error, "a request value is not JSON the logging object keeps");
        Json::Null
    })
}

// the request body's keys in the order the caller sent them, as the logging object's params keep them
#[must_use]
pub fn decisions(fields: &JsonMap) -> IndexMap<String, Json> {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), decision(value)))
        .collect()
}

// a logged value read as text; any other kind reads as absent, as LiteLLM's isinstance(str) checks do
#[must_use]
pub fn text(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::Text(found)) => Some(found.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
