use std::collections::BTreeMap;

use betterlite_env::{EnvError, number};
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_ops::cache_settings_update::manager::CacheParams;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::RouterBootError;
use super::raw;
use super::value::Secrets;

pub(super) const CACHE_KEY: &str = "cache";
pub(super) const AUTH_CACHE_KEY: &str = "enable_redis_auth_cache";
const CACHE_PARAMS_KEY: &str = "cache_params";
const FLOAT_OPTIONS: [&str; 4] = [
    "ttl",
    "default_in_memory_ttl",
    "default_in_redis_ttl",
    "default_redis_ttl",
];
const FLUSH_OPTION: &str = "redis_flush_size";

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
    let value = settings.and_then(|object| object.get(CACHE_PARAMS_KEY));
    match value {
        Some(ConfigValue::Object(object)) if !object.is_empty() => {
            resolve_cache_entries(object, secrets, environment)
        }
        Some(ConfigValue::Object(_) | ConfigValue::Null) | None => {
            redis_env_params(secrets, environment)
        }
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
    resolve_cache_entries(&defaults, secrets, environment)
}

fn insert_secret(object: &mut ConfigObject, key: &str, value: Option<SecretValue>) {
    let stored = match value {
        Some(SecretValue::Text(text)) => ConfigValue::Text(text.expose_secret().to_owned()),
        Some(SecretValue::Bool(flag)) => ConfigValue::Bool(flag),
        None => ConfigValue::Null,
    };
    object.insert(key.to_owned(), stored);
}

pub(super) fn resolve_cache_entries(
    entries: &ConfigObject,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    let mut params = CacheParams::with_capacity(entries.len());
    for (key, value) in entries {
        let Some(rendered) = resolve_cache_entry(key, value, secrets, environment)? else {
            continue;
        };
        params.insert(key.clone(), rendered);
    }
    Ok(params)
}

fn resolve_cache_entry(
    key: &str,
    value: &ConfigValue,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Option<Json>, RouterBootError> {
    let ConfigValue::Text(text) = value else {
        return Ok(Some(raw::config_to_json(value)));
    };
    let from_environment = text.strip_prefix(raw::ENVIRONMENT_PREFIX);
    let rendered = raw::resolve_text(text, false, secrets, environment)?.render(Secrets::Visible);
    match from_environment {
        Some(name) => convert_cache_option(key, rendered, name),
        None => Ok(Some(rendered)),
    }
}

fn convert_cache_option(
    key: &str,
    value: Json,
    name: &str,
) -> Result<Option<Json>, RouterBootError> {
    if !FLOAT_OPTIONS.contains(&key) && key != FLUSH_OPTION {
        return Ok(Some(value));
    }
    let text = match value {
        Json::Text(text) => text,
        Json::Bool(_) => {
            return Err(RouterBootError::Environment(EnvError::Number {
                name: name.to_owned(),
            }));
        }
        other @ (Json::Null | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Ok(Some(other));
        }
    };
    if key == FLUSH_OPTION {
        let Some(size) = number::<usize>(name, &text)? else {
            return Ok(None);
        };
        return Ok(Some(Json::Number(Number::from(size))));
    }
    let Some(parsed) = number::<f64>(name, &text)? else {
        return Ok(None);
    };
    Number::from_f64(parsed).map_or_else(
        || {
            Err(RouterBootError::Environment(EnvError::Number {
                name: name.to_owned(),
            }))
        },
        |seconds| Ok(Some(Json::Number(seconds))),
    )
}
