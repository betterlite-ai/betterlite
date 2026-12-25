use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use thiserror::Error;

const LITELLM_SETTINGS: &str = "litellm_settings";

// LiteLLM's item assignment raises on a litellm_settings value that is not a dict, and the make_public routes report that text
#[derive(Debug, Error)]
#[error("litellm_settings must be an object, got {found}")]
pub struct SectionNotObject {
    pub found: JsonValue,
}

// config["litellm_settings"][key] = value, a missing or null section starting empty, as the make_public routes write it
pub fn set_litellm_setting(
    config: &mut BTreeMap<String, JsonValue>,
    key: &str,
    value: JsonValue,
) -> Result<(), SectionNotObject> {
    let mut section: BTreeMap<String, JsonValue> = match config.remove(LITELLM_SETTINGS) {
        Some(JsonValue::Object(fields)) => fields.into_iter().collect(),
        Some(JsonValue::Null) | None => BTreeMap::new(),
        Some(
            found @ (JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)),
        ) => return Err(SectionNotObject { found }),
    };
    section.insert(key.to_owned(), value);
    config.insert(
        LITELLM_SETTINGS.to_owned(),
        JsonValue::Object(section.into_iter().collect()),
    );
    Ok(())
}

mod tests;
