use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoredSsoSettingsError {
    #[error("the stored SSO settings are not valid JSON")]
    Json(#[from] serde_json::Error),
    #[error("the stored SSO settings are not a JSON object")]
    NotAnObject,
}

// The sso_settings column is JSON; LiteLLM's before-snapshot reader takes it when the raw
// value is truthy, parses a string once, and keeps only what is a mapping.
pub fn decode_stored_sso_settings(
    bytes: &[u8],
) -> Result<Option<BTreeMap<String, JsonValue>>, StoredSsoSettingsError> {
    match serde_json::from_slice::<JsonValue>(bytes)? {
        JsonValue::Null => Ok(None),
        JsonValue::Object(entries) => Ok(truthy_mapping(entries)),
        JsonValue::String(text) if text.is_empty() => Ok(None),
        // a legacy row holds the JSON text of its settings, so it is parsed once more
        JsonValue::String(text) => match serde_json::from_str::<JsonValue>(&text)? {
            JsonValue::Object(entries) => Ok(Some(entries.into_iter().collect())),
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_) => Ok(None),
        },
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => Ok(None),
    }
}

// Python's truthiness for the stored value: an empty mapping is false, like null, 0 and "".
fn truthy_mapping(entries: JsonMap) -> Option<BTreeMap<String, JsonValue>> {
    if entries.is_empty() {
        None
    } else {
        Some(entries.into_iter().collect())
    }
}

// The GET path's stricter reader: a row that is not a mapping is refused, never parsed as JSON text.
pub fn decode_mapping_row(
    bytes: &[u8],
) -> Result<Option<BTreeMap<String, JsonValue>>, StoredSsoSettingsError> {
    match serde_json::from_slice::<JsonValue>(bytes)? {
        JsonValue::Null => Ok(None),
        JsonValue::Object(entries) => Ok(Some(entries.into_iter().collect())),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_) => {
            Err(StoredSsoSettingsError::NotAnObject)
        }
    }
}
