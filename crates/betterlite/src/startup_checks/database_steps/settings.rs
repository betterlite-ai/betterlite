use std::collections::BTreeMap;

use betterlite_auth::master_key_boot::refusal::MASTER_KEY_ENV_VAR;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_availability::policy::allows_requests_during_outage;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::text_to_bool;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use secrecy::SecretString;

use super::DatabaseStepError;

const MASTER_KEY_SETTING: &str = "master_key";
const HEALTH_CHECK_DISABLE_VARIABLE: &str = "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP";

pub(super) fn environment_url(
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Option<SecretString> {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .map(|value| SecretString::from(value.as_str()))
}

pub(super) fn effective_master_key(
    config: &Config,
    environment: &BTreeMap<String, String>,
) -> Option<SecretString> {
    if config
        .document
        .general_settings
        .contains_key(MASTER_KEY_SETTING)
    {
        return config.general_settings.master_key.clone();
    }
    let raw = environment.get(MASTER_KEY_ENV_VAR)?;
    // get_secret_str turns a "true"/"false" value into a bool and then reports it as unset
    if text_to_bool(raw.as_str()).is_some() {
        return None;
    }
    Some(SecretString::from(raw.as_str()))
}

pub(super) fn outage_tolerated(config: &Config) -> bool {
    matches!(
        allows_requests_during_outage(&config.sections.database_availability.allow_requests),
        Ok(true)
    )
}

pub(super) fn health_check_disabled(environment: &BTreeMap<String, String>) -> bool {
    environment
        .get(HEALTH_CHECK_DISABLE_VARIABLE)
        .and_then(|raw| text_to_bool(raw.as_str()))
        == Some(true)
}

pub(super) fn coordination_settings(
    config: &Config,
) -> Result<CoordinationRedisSettings, DatabaseStepError> {
    let value = json_object(&config.document.values);
    CoordinationRedisSettings::from_config(&value).map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })
}

fn json_object(fields: &ConfigObject) -> JsonValue {
    JsonValue::Object(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), json_value(value)))
            .collect(),
    )
}

fn json_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        ConfigValue::Object(fields) => json_object(fields),
    }
}
