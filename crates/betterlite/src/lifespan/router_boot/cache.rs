use std::collections::BTreeMap;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_ops::cache_settings_update::manager::CacheParams;
use secrecy::ExposeSecret as _;

use super::RouterBootError;
use super::raw;

pub(super) const CACHE_KEY: &str = "cache";
pub(super) const AUTH_CACHE_KEY: &str = "enable_redis_auth_cache";
const CACHE_PARAMS_KEY: &str = "cache_params";

pub(super) fn flag(settings: Option<&ConfigObject>, key: &str) -> bool {
    match settings.and_then(|object| object.get(key)) {
        Some(ConfigValue::Bool(flag)) => *flag,
        Some(
            ConfigValue::Null
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_),
        )
        | None => false,
    }
}

pub(super) fn params(
    settings: Option<&ConfigObject>,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    match settings.and_then(|object| object.get(CACHE_PARAMS_KEY)) {
        None | Some(ConfigValue::Null) => redis_env_params(secrets, environment),
        Some(ConfigValue::Object(object)) if object.is_empty() => {
            redis_env_params(secrets, environment)
        }
        Some(ConfigValue::Object(object)) => resolve_params(object, secrets, environment),
        Some(
            ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        ) => Err(RouterBootError::CacheParamsShape),
    }
}

// load_config's empty cache_params default: type redis with the REDIS_* environment values
fn redis_env_params(
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    let host = secrets.get_secret(environment, "REDIS_HOST", None)?;
    let port = secrets.get_secret(environment, "REDIS_PORT", None)?;
    let password = secrets.get_secret(environment, "REDIS_PASSWORD", None)?;
    let mut defaults = ConfigObject::new();
    defaults.insert("type".to_owned(), ConfigValue::Text("redis".to_owned()));
    insert_secret(&mut defaults, "host", host);
    insert_secret(&mut defaults, "port", port);
    if let Some(value) = password {
        insert_secret(&mut defaults, "password", Some(value));
    }
    resolve_params(&defaults, secrets, environment)
}

fn insert_secret(object: &mut ConfigObject, key: &str, value: Option<SecretValue>) {
    let stored = match value {
        Some(SecretValue::Text(text)) => ConfigValue::Text(text.expose_secret().to_owned()),
        Some(SecretValue::Bool(flag)) => ConfigValue::Bool(flag),
        None => ConfigValue::Null,
    };
    object.insert(key.to_owned(), stored);
}

pub(super) fn resolve_params(
    object: &ConfigObject,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    let mut params = CacheParams::new();
    for (key, value) in object {
        let resolved = match value {
            ConfigValue::Text(text) => raw::resolve_secret_text(text, secrets, environment)?,
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_) => raw::config_to_json(value),
        };
        params.insert(key.clone(), resolved);
    }
    Ok(params)
}
