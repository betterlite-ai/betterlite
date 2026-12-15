use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use secrecy::{ExposeSecret as _, SecretString};

use super::RouterBootError;
use super::value::ResolvedValue;

pub(super) const ENVIRONMENT_PREFIX: &str = "os.environ/";
const LITELLM_SETTINGS: &str = "litellm_settings";

pub(super) fn config_to_json(value: &ConfigValue) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => Json::Text(text.clone()),
        ConfigValue::List(items) => Json::List(items.iter().map(config_to_json).collect()),
        ConfigValue::Object(entries) => Json::Object(config_to_json_object(entries)),
    }
}

pub(super) fn config_to_json_object(object: &ConfigObject) -> JsonObject {
    object
        .iter()
        .map(|(key, value)| (key.clone(), config_to_json(value)))
        .collect()
}

pub(super) fn config_map_to_json_value(
    object: &ConfigObject,
) -> Result<BTreeMap<String, JsonValue>, RouterBootError> {
    let mut converted = BTreeMap::new();
    for (key, value) in object {
        converted.insert(key.clone(), serde_json::to_value(config_to_json(value))?);
    }
    Ok(converted)
}

pub(super) fn resolve_text(
    text: &str,
    sensitive: bool,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<ResolvedValue, RouterBootError> {
    if !text.starts_with(ENVIRONMENT_PREFIX) {
        if sensitive {
            return Ok(ResolvedValue::Secret(SecretString::from(text)));
        }
        return Ok(ResolvedValue::Text(text.to_owned()));
    }
    let resolved = secrets.get_secret(environment, text, None)?;
    Ok(match resolved {
        Some(SecretValue::Text(secret)) if sensitive => ResolvedValue::Secret(secret),
        Some(SecretValue::Text(secret)) => ResolvedValue::Text(secret.expose_secret().to_owned()),
        Some(SecretValue::Bool(flag)) => ResolvedValue::Bool(flag),
        None => ResolvedValue::Null,
    })
}

pub(super) fn litellm_settings(config: &Config) -> Result<Option<&ConfigObject>, RouterBootError> {
    match config.document.values.get(LITELLM_SETTINGS) {
        None | Some(ConfigValue::Null) => Ok(None),
        Some(ConfigValue::Object(settings)) => Ok(Some(settings)),
        Some(
            ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        ) => Err(RouterBootError::LitellmSettingsShape),
    }
}
