use std::collections::BTreeMap;
use std::fmt;

use betterlite_env::{flag as env_flag, number};
use betterlite_models::decisions::Json;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_ops::cache_settings_update::manager::CacheParams;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::RouterBootError;
use super::raw;
use super::value::{ResolvedValue, Secrets, number_error};

pub(super) const CACHE_KEY: &str = "cache";
pub(super) const AUTH_CACHE_KEY: &str = "enable_redis_auth_cache";
const CACHE_PARAMS_KEY: &str = "cache_params";
const FLOAT_OPTIONS: [&str; 6] = [
    "similarity_threshold",
    "semantic_cache_embedding_timeout",
    "ttl",
    "default_in_memory_ttl",
    "default_in_redis_ttl",
    "default_redis_ttl",
];
const INTEGER_OPTIONS: [&str; 2] = ["redis_flush_size", "qdrant_semantic_cache_vector_size"];
const INPUT_LIMIT: &str = "semantic_cache_embedding_max_input_tokens";

pub(super) struct ResolvedCacheEntries {
    items: Vec<(String, ResolvedValue)>,
}

// The resolved entries keep secrets as SecretString values until the CacheParams handoff.
impl fmt::Debug for ResolvedCacheEntries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rendered: Vec<(&str, Json)> = self
            .items
            .iter()
            .map(|(key, value)| (key.as_str(), value.render(Secrets::Redacted)))
            .collect();
        f.debug_struct("ResolvedCacheEntries")
            .field("items", &rendered)
            .finish()
    }
}

impl ResolvedCacheEntries {
    pub(super) fn into_params(self) -> CacheParams {
        let mut params = CacheParams::with_capacity(self.items.len());
        for (key, value) in self.items {
            params.insert(key, value.render(Secrets::Visible));
        }
        params
    }
}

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

pub(super) async fn params(
    settings: Option<&ConfigObject>,
    secrets: &SecretLookup,
    references: &BTreeMap<String, String>,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    let value = settings.and_then(|object| object.get(CACHE_PARAMS_KEY));
    match value {
        Some(ConfigValue::Object(object)) if !object.is_empty() => {
            Ok(resolve_cache_entries(object, secrets, references)
                .await?
                .into_params())
        }
        Some(ConfigValue::Object(_) | ConfigValue::Null) | None => {
            redis_env_params(secrets, environment).await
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
async fn redis_env_params(
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<CacheParams, RouterBootError> {
    let host = secrets.get_secret(environment, "REDIS_HOST", None).await?;
    let port = secrets.get_secret(environment, "REDIS_PORT", None).await?;
    let password = secrets
        .get_secret(environment, "REDIS_PASSWORD", None)
        .await?;
    let mut defaults = ConfigObject::new();
    defaults.insert("type".to_owned(), ConfigValue::Text("redis".to_owned()));
    insert_secret(&mut defaults, "host", host);
    insert_secret(&mut defaults, "port", port);
    if let Some(value) = password {
        insert_secret(&mut defaults, "password", Some(value));
    }
    Ok(resolve_cache_entries(&defaults, secrets, environment)
        .await?
        .into_params())
}

fn insert_secret(object: &mut ConfigObject, key: &str, value: Option<SecretValue>) {
    let stored = match value {
        Some(SecretValue::Text(text)) => ConfigValue::Text(text.expose_secret().to_owned()),
        Some(SecretValue::Bool(flag)) => ConfigValue::Bool(flag),
        None => ConfigValue::Null,
    };
    object.insert(key.to_owned(), stored);
}

pub(super) async fn resolve_cache_entries(
    entries: &ConfigObject,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<ResolvedCacheEntries, RouterBootError> {
    let masker = SensitiveDataMasker::default();
    let mut resolved = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let sensitive =
            matches!(key.as_str(), "url" | "redis_url") || masker.is_sensitive_key(key, &[]);
        let Some(item) = resolve_cache_entry(key, value, sensitive, secrets, environment).await?
        else {
            continue;
        };
        resolved.push((key.clone(), item));
    }
    Ok(ResolvedCacheEntries { items: resolved })
}

async fn resolve_cache_entry(
    key: &str,
    value: &ConfigValue,
    sensitive: bool,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Option<ResolvedValue>, RouterBootError> {
    let ConfigValue::Text(text) = value else {
        return Ok(Some(raw::config_to_resolved(value, false)));
    };
    let resolved = raw::resolve_text(text, sensitive, secrets, environment).await?;
    if !text.starts_with(raw::ENVIRONMENT_PREFIX) {
        return Ok(Some(resolved));
    }
    convert_cache_option(key, resolved, raw::source_name(key, value))
}

fn convert_cache_option(
    key: &str,
    value: ResolvedValue,
    name: &str,
) -> Result<Option<ResolvedValue>, RouterBootError> {
    if key == "ssl" {
        let ResolvedValue::Text(text) = value else {
            return Ok(Some(value));
        };
        return Ok(env_flag(name, &text)?.map(ResolvedValue::Bool));
    }
    if key != INPUT_LIMIT && !FLOAT_OPTIONS.contains(&key) && !INTEGER_OPTIONS.contains(&key) {
        return Ok(Some(value));
    }
    let text = match value {
        ResolvedValue::Text(text) => text,
        ResolvedValue::Bool(_) => return Err(number_error(name)),
        other @ (ResolvedValue::Null
        | ResolvedValue::Number(_)
        | ResolvedValue::Secret(_)
        | ResolvedValue::List(_)
        | ResolvedValue::Object(_)) => return Ok(Some(other)),
    };
    if key == INPUT_LIMIT {
        return Ok(
            number::<i64>(name, &text)?.map(|limit| ResolvedValue::Number(Number::from(limit)))
        );
    }
    if INTEGER_OPTIONS.contains(&key) {
        let Some(size) = number::<usize>(name, &text)? else {
            return Ok(None);
        };
        return Ok(Some(ResolvedValue::Number(Number::from(size))));
    }
    let Some(parsed) = number::<f64>(name, &text)? else {
        return Ok(None);
    };
    Number::from_f64(parsed).map_or_else(
        || Err(number_error(name)),
        |seconds| Ok(Some(ResolvedValue::Number(seconds))),
    )
}
