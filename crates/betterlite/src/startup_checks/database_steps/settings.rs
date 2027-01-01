use super::DatabaseStepError;
use betterlite_auth::master_key_boot::refusal::MASTER_KEY_ENV_VAR;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_availability::policy::allows_requests_during_outage;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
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
pub async fn effective_master_key(
    config: &Config,
    environment: &BTreeMap<String, String>,
    lookup: &SecretLookup,
) -> Result<Option<SecretString>, SecretLookupError> {
    let general = &config.document.general_settings;
    if general.contains_key(MASTER_KEY_SETTING) {
        return Ok(config.general_settings.master_key.clone());
    }
    let key = lookup
        .get_secret_str(environment, MASTER_KEY_ENV_VAR, None)
        .await?;
    if !general.is_empty()
        && let Some(reference) = &key
        && reference.expose_secret().starts_with("os.environ/")
    {
        return lookup
            .get_secret_str(environment, reference.expose_secret(), None)
            .await;
    }
    Ok(key)
}
pub(super) fn outage_tolerated(config: &Config) -> bool {
    matches!(
        allows_requests_during_outage(&config.sections.database_availability.allow_requests),
        Ok(true)
    )
}
pub struct StartupSecrets {
    pub master_key: Option<SecretString>,
    pub health_check_disabled: bool,
}

#[derive(Clone, Copy)]
pub enum StartupMasterKey<'key> {
    Resolved(Option<&'key SecretString>),
    Resolve,
}

pub async fn startup_secrets(
    config: &Config,
    environment: &BTreeMap<String, String>,
    lookup: &SecretLookup,
    master_key: StartupMasterKey<'_>,
) -> Result<StartupSecrets, SecretLookupError> {
    let selected = match master_key {
        StartupMasterKey::Resolved(key) => key.cloned(),
        StartupMasterKey::Resolve => effective_master_key(config, environment, lookup).await?,
    };
    let disabled = lookup
        .get_secret_bool(environment, HEALTH_CHECK_DISABLE_VARIABLE, None)
        .await?;
    Ok(StartupSecrets {
        master_key: selected,
        health_check_disabled: disabled.unwrap_or(false),
    })
}
pub(super) fn coordination_settings(
    config: &Config,
) -> Result<CoordinationRedisSettings, DatabaseStepError> {
    let value = json_object(&config.document.values);
    CoordinationRedisSettings::from_config(&value)
        .map_err(Box::new)
        .map_err(DatabaseStepError::Redis)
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
