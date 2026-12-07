use std::str::FromStr;

use secrecy::{ExposeSecret as _, SecretString};
use serde::de::DeserializeOwned;
use serde::de::value::{Error as ValueError, StrDeserializer};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};
use crate::sections::llm_classifier::ClassifierType;

use super::{
    Config, DEFAULT_BREAKER_ENABLED, DEFAULT_COOLDOWN_SECONDS, DEFAULT_MODEL, DEFAULT_TIMEOUT_MS,
    PATH_ROOT, RawFlag, RawJevConfig, RawRouterConfig,
};

const ENV_MARKER: &str = "os.environ/";

// _validate_jev_classifier_config: the config and classifier_type 'jev' require each other
pub(super) fn router_config<L>(
    raw: RawRouterConfig,
    index: usize,
    lookup: &L,
) -> Result<Option<Config>, ConfigError>
where
    L: EnvironmentLookup,
{
    let prefix = format!("model_list.{index}.{PATH_ROOT}");
    let type_path = format!("{prefix}.classifier_type");
    let jev_path = format!("{prefix}.jev_classifier_config");
    let classifier_type: Option<ClassifierType> = choice(raw.classifier_type, &type_path, lookup)?;
    let is_jev = classifier_type == Some(ClassifierType::Jev);
    match (is_jev, raw.jev_classifier_config) {
        (true, None) | (false, Some(_)) => Err(invalid(&jev_path)),
        (false, None) => Ok(None),
        (true, Some(config)) => jev_config(config, &jev_path, lookup).map(Some),
    }
}

// JevClassifierConfig: model and every safeguard fall back to their declaration defaults
fn jev_config<L>(raw: RawJevConfig, prefix: &str, lookup: &L) -> Result<Config, ConfigError>
where
    L: EnvironmentLookup,
{
    let deployment_path = format!("{prefix}.deployment_name");
    let deployment_name: Option<String> = choice(raw.deployment_name, &deployment_path, lookup)?;
    if deployment_name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return Err(invalid(&deployment_path));
    }
    let model_path = format!("{prefix}.model");
    let model = choice(raw.model, &model_path, lookup)?.unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let key_path = format!("{prefix}.api_key");
    let key_text: Option<String> = choice(
        raw.api_key.map(|secret| secret.expose_secret().to_owned()),
        &key_path,
        lookup,
    )?;
    let api_key = key_text.map(SecretString::from);
    if api_key
        .as_ref()
        .is_some_and(|key| key.expose_secret().trim().is_empty())
    {
        return Err(invalid(&key_path));
    }
    let base_path = format!("{prefix}.api_base");
    let api_base: Option<String> = choice(raw.api_base, &base_path, lookup)?;
    let timeout_path = format!("{prefix}.timeout_ms");
    let timeout_ms = declared_number(raw.timeout_ms, &timeout_path, lookup, parse_timeout)?
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms < 1 {
        return Err(invalid(&timeout_path));
    }
    let instructions_path = format!("{prefix}.instructions");
    let instructions: Option<String> = choice(raw.instructions, &instructions_path, lookup)?;
    if instructions
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Err(invalid(&instructions_path));
    }
    let breaker_path = format!("{prefix}.circuit_breaker_enabled");
    let circuit_breaker_enabled = declared_flag(
        raw.circuit_breaker_enabled,
        &breaker_path,
        lookup,
        DEFAULT_BREAKER_ENABLED,
    )?;
    let cooldown_path = format!("{prefix}.circuit_breaker_cooldown_seconds");
    let cooldown = declared_number(raw.cooldown_seconds, &cooldown_path, lookup, parse_float)?;
    if cooldown.is_some_and(|found| !found.is_finite() || found <= 0.0_f64) {
        return Err(invalid(&cooldown_path));
    }
    if deployment_name.is_some() && (api_key.is_some() || api_base.is_some()) {
        return Err(invalid(&deployment_path));
    }
    if api_base.is_some() && api_key.is_none() {
        return Err(invalid(&base_path));
    }
    Ok(Config {
        deployment_name,
        model,
        api_key,
        api_base,
        timeout_ms,
        instructions,
        circuit_breaker_enabled,
        cooldown_seconds: cooldown.unwrap_or(DEFAULT_COOLDOWN_SECONDS),
    })
}

// a declared string resolved once here; an empty os.environ value counts as unset
fn choice<L, T>(value: Option<String>, path: &str, lookup: &L) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    T: DeserializeOwned,
{
    let Some(text) = value else {
        return Ok(None);
    };
    let from_environment = text.starts_with(ENV_MARKER);
    let resolved = resolve_string(text, path, lookup)?;
    if from_environment && resolved.is_empty() {
        return Ok(None);
    }
    T::deserialize(StrDeserializer::<ValueError>::new(&resolved))
        .map(Some)
        .map_err(|_error| invalid(path))
}

// a quoted number is text to the declaration; only an os.environ reference may be text
fn declared_number<L, T>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &L,
    parse: fn(&str, &str) -> Result<T, ConfigError>,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    T: FromStr,
{
    if let Some(RawNumber::Text(text)) = &value
        && !text.starts_with(ENV_MARKER)
    {
        return Err(invalid(path));
    }
    resolve_number(value, path, lookup, parse)
}

// an os.environ/ reference resolves once here, and an empty variable counts as unset
fn declared_flag<L>(
    declared: Option<RawFlag>,
    path: &str,
    lookup: &L,
    default: bool,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = declared else {
        return Ok(default);
    };
    match raw {
        RawFlag::Literal(found) => Ok(found),
        RawFlag::Text(text) if !text.starts_with(ENV_MARKER) => Err(invalid(path)),
        RawFlag::Text(text) => {
            let name = text.strip_prefix(ENV_MARKER).unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(default))
        }
    }
}

// JevClassifierConfig.timeout_ms is ge=1; a quoted value is text to the declaration
fn parse_timeout(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
