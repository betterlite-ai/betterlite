use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use secrecy::{ExposeSecret as _, SecretString};

use super::RouterBootError;
use super::value::{ResolvedValue, Secrets};

pub(super) const ENVIRONMENT_PREFIX: &str = "os.environ/";
const LITELLM_SETTINGS: &str = "litellm_settings";

pub(super) fn config_to_resolved(value: &ConfigValue, sensitive: bool) -> ResolvedValue {
    match value {
        ConfigValue::Null => ResolvedValue::Null,
        ConfigValue::Bool(flag) => ResolvedValue::Bool(*flag),
        ConfigValue::Number(number) => ResolvedValue::Number(number.clone()),
        ConfigValue::Text(text) if sensitive => {
            ResolvedValue::Secret(SecretString::from(text.clone()))
        }
        ConfigValue::Text(text) => ResolvedValue::Text(text.clone()),
        ConfigValue::List(items) => ResolvedValue::List(
            items
                .iter()
                .map(|item| config_to_resolved(item, sensitive))
                .collect(),
        ),
        ConfigValue::Object(entries) => ResolvedValue::Object(
            entries
                .iter()
                .map(|(key, child)| (key.clone(), config_to_resolved(child, sensitive)))
                .collect(),
        ),
    }
}

pub(super) fn source_name<'value>(key: &'value str, value: &'value ConfigValue) -> &'value str {
    match value {
        ConfigValue::Text(text) => text.strip_prefix(ENVIRONMENT_PREFIX).unwrap_or(key),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::List(_)
        | ConfigValue::Object(_) => key,
    }
}

pub(super) fn config_to_json_object(object: &ConfigObject) -> JsonObject {
    object
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                config_to_resolved(value, false).render(Secrets::Visible),
            )
        })
        .collect()
}

pub(super) fn config_map_to_json_value(
    object: &ConfigObject,
) -> Result<BTreeMap<String, JsonValue>, RouterBootError> {
    let mut converted = BTreeMap::new();
    for (key, value) in object {
        let rendered = config_to_resolved(value, false).render(Secrets::Visible);
        converted.insert(key.clone(), serde_json::to_value(rendered)?);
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
