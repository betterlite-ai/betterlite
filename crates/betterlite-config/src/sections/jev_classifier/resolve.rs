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

// the connection fields of JevClassifierConfig, resolved with the checks between them
struct Connection {
    deployment_name: Option<String>,
    model: String,
    api_key: Option<SecretString>,
    api_base: Option<String>,
}

// the safeguard fields of JevClassifierConfig, resolved with their declared bounds
struct Safeguards {
    timeout_ms: i64,
    instructions: Option<String>,
    circuit_breaker_enabled: bool,
    cooldown_seconds: f64,
}

// the section prefix and the environment lookup every field resolution needs
struct Resolver<'a, L> {
    prefix: &'a str,
    lookup: &'a L,
}

impl<L> Resolver<'_, L>
where
    L: EnvironmentLookup,
{
    // deployment_name, model, api_key and api_base, with the connection checks
    fn connection(
        &self,
        declared_name: Option<String>,
        declared_model: Option<String>,
        declared_key: Option<SecretString>,
        declared_base: Option<String>,
    ) -> Result<Connection, ConfigError> {
        let deployment_path = format!("{}.deployment_name", self.prefix);
        let deployment_name: Option<String> = choice(declared_name, &deployment_path, self.lookup)?;
        if deployment_name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(invalid(&deployment_path));
        }
        let model_path = format!("{}.model", self.prefix);
        let model = choice(declared_model, &model_path, self.lookup)?
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let key_path = format!("{}.api_key", self.prefix);
        let api_key = self.api_key(declared_key, &key_path)?;
        let base_path = format!("{}.api_base", self.prefix);
        let api_base: Option<String> = choice(declared_base, &base_path, self.lookup)?;
        if deployment_name.is_some() && (api_key.is_some() || api_base.is_some()) {
            return Err(invalid(&deployment_path));
        }
        if api_base.is_some() && api_key.is_none() {
            return Err(invalid(&base_path));
        }
        Ok(Connection {
            deployment_name,
            model,
            api_key,
            api_base,
        })
    }

    // timeout_ms, instructions, circuit_breaker_enabled and cooldown_seconds, with their bounds
    fn safeguards(
        &self,
        declared_timeout: Option<RawNumber>,
        declared_instructions: Option<String>,
        declared_breaker: Option<RawFlag>,
        declared_cooldown: Option<RawNumber>,
    ) -> Result<Safeguards, ConfigError> {
        let timeout_path = format!("{}.timeout_ms", self.prefix);
        let timeout_ms = self.timeout(declared_timeout, &timeout_path)?;
        let instructions_path = format!("{}.instructions", self.prefix);
        let instructions: Option<String> =
            choice(declared_instructions, &instructions_path, self.lookup)?;
        if instructions
            .as_deref()
            .is_some_and(|text| text.trim().is_empty())
        {
            return Err(invalid(&instructions_path));
        }
        let breaker_path = format!("{}.circuit_breaker_enabled", self.prefix);
        let circuit_breaker_enabled = declared_flag(
            declared_breaker,
            &breaker_path,
            self.lookup,
            DEFAULT_BREAKER_ENABLED,
        )?;
        let cooldown_path = format!("{}.circuit_breaker_cooldown_seconds", self.prefix);
        let cooldown_seconds = self.cooldown(declared_cooldown, &cooldown_path)?;
        Ok(Safeguards {
            timeout_ms,
            instructions,
            circuit_breaker_enabled,
            cooldown_seconds,
        })
    }

    // an api key declared inline or through os.environ/, never blank
    fn api_key(
        &self,
        declared: Option<SecretString>,
        path: &str,
    ) -> Result<Option<SecretString>, ConfigError> {
        let text: Option<String> = choice(
            declared.map(|secret| secret.expose_secret().to_owned()),
            path,
            self.lookup,
        )?;
        let api_key = text.map(SecretString::from);
        if api_key
            .as_ref()
            .is_some_and(|key| key.expose_secret().trim().is_empty())
        {
            return Err(invalid(path));
        }
        Ok(api_key)
    }

    // JevClassifierConfig.timeout_ms is ge=1
    fn timeout(&self, declared: Option<RawNumber>, path: &str) -> Result<i64, ConfigError> {
        let timeout_ms = declared_number(declared, path, self.lookup, parse_timeout)?
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms < 1 {
            return Err(invalid(path));
        }
        Ok(timeout_ms)
    }

    // circuit_breaker_cooldown_seconds is gt=0 and finite
    fn cooldown(&self, declared: Option<RawNumber>, path: &str) -> Result<f64, ConfigError> {
        let cooldown = declared_number(declared, path, self.lookup, parse_float)?;
        if cooldown.is_some_and(|found| !found.is_finite() || found <= 0.0_f64) {
            return Err(invalid(path));
        }
        Ok(cooldown.unwrap_or(DEFAULT_COOLDOWN_SECONDS))
    }
}

// JevClassifierConfig: model and every safeguard fall back to their declaration defaults
fn jev_config<L>(raw: RawJevConfig, prefix: &str, lookup: &L) -> Result<Config, ConfigError>
where
    L: EnvironmentLookup,
{
    let resolver = Resolver { prefix, lookup };
    let connection =
        resolver.connection(raw.deployment_name, raw.model, raw.api_key, raw.api_base)?;
    let safeguards = resolver.safeguards(
        raw.timeout_ms,
        raw.instructions,
        raw.circuit_breaker_enabled,
        raw.cooldown_seconds,
    )?;
    Ok(Config {
        deployment_name: connection.deployment_name,
        model: connection.model,
        api_key: connection.api_key,
        api_base: connection.api_base,
        timeout_ms: safeguards.timeout_ms,
        instructions: safeguards.instructions,
        circuit_breaker_enabled: safeguards.circuit_breaker_enabled,
        cooldown_seconds: safeguards.cooldown_seconds,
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
