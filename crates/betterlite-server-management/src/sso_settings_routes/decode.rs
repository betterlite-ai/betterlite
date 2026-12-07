use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoredSsoSettingsError {
    #[error("the stored SSO settings are not valid JSON")]
    Json(#[from] serde_json::Error),
    #[error("the stored SSO settings are not a JSON object")]
    NotAnObject,
}

// The sso_settings column is JSON; LiteLLM's before-snapshot reader keeps only a non-empty mapping.
pub fn decode_stored_sso_settings(
    bytes: &[u8],
) -> Result<Option<BTreeMap<String, JsonValue>>, StoredSsoSettingsError> {
    match serde_json::from_slice::<JsonValue>(bytes)? {
        JsonValue::Object(entries) if entries.is_empty() => Ok(None),
        JsonValue::Object(entries) => Ok(Some(entries.into_iter().collect())),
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
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => {
            Ok(None)
        }
    }
}

// The GET path's stricter reader: a row that is not a mapping is refused, never parsed as JSON text.
pub fn decode_mapping_row(
    bytes: &[u8],
) -> Result<Option<BTreeMap<String, JsonValue>>, StoredSsoSettingsError> {
    let value = serde_json::from_slice::<JsonValue>(bytes)?;
    if value.is_null() {
        return Ok(None);
    }
    let JsonValue::Object(entries) = value else {
        return Err(StoredSsoSettingsError::NotAnObject);
    };
    Ok(Some(entries.into_iter().collect()))
}
