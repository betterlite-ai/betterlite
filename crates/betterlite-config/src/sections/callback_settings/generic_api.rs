use std::str::FromStr as _;
use std::time::Duration;

use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::{CallbackValue, RawValue};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{parse_float, resolve_string};

pub const CALLBACK_TYPE: &str = "generic_api";

// the seven values LiteLLM's _add_custom_callback_generic_api_str reads from an entry with callback_type generic_api
#[derive(Clone, Debug, Default)]
pub struct GenericApiEntry {
    pub endpoint: Option<SecretString>,
    pub headers: Option<IndexMap<String, SecretString>>,
    pub event_types: Option<Vec<String>>,
    pub log_format: Option<String>,
    pub max_retries: i64,
    pub retry_delay: f64,
    pub timeout: Option<Duration>,
}

// the two nested values only a generic_api entry may carry; every other nested value stays unsupported
#[derive(Default)]
pub(super) struct Nested {
    headers: Option<IndexMap<String, SecretString>>,
    event_types: Option<Vec<String>>,
}

impl Nested {
    pub(super) fn take<L>(
        &mut self,
        key: &str,
        value: RawValue,
        path: &str,
        lookup: &L,
    ) -> Result<Option<RawValue>, ConfigError>
    where
        L: EnvironmentLookup,
    {
        match (key, value) {
            ("headers", RawValue::Table(table)) => {
                let mut headers = IndexMap::new();
                for (name, text) in table {
                    let header_path = format!("{path}.{name}");
                    let resolved = resolve_string(text, &header_path, lookup)?;
                    headers.insert(name, SecretString::from(resolved));
                }
                self.headers = Some(headers);
                Ok(None)
            }
            ("event_types", RawValue::Strings(names)) => {
                self.event_types = Some(names);
                Ok(None)
            }
            (_, unclaimed) => Ok(Some(unclaimed)),
        }
    }
}

fn scalar_text(
    values: &IndexMap<String, CallbackValue>,
    key: &str,
    path: &str,
) -> Result<Option<String>, ConfigError> {
    match values.get(key) {
        Some(CallbackValue::Text(secret)) => Ok(Some(secret.expose_secret().to_owned())),
        Some(CallbackValue::Number(number)) => Ok(Some(number.clone())),
        Some(CallbackValue::Flag(set)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: *set,
        }),
        Some(CallbackValue::Null) | None => Ok(None),
    }
}

// an empty os.environ value counts as unset, as every other env-read number does
fn number<T>(
    values: &IndexMap<String, CallbackValue>,
    key: &str,
    path: &str,
    parse: fn(&str, &str) -> Result<T, ConfigError>,
) -> Result<Option<T>, ConfigError> {
    let text = scalar_text(values, key, path)?;
    let trimmed = text
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    trimmed.map(|value| parse(value, path)).transpose()
}

fn parse_count(text: &str, path: &str) -> Result<i64, ConfigError> {
    i64::from_str(text).map_err(|source| ConfigError::InvalidInteger {
        path: path.to_owned(),
        source,
    })
}

pub(super) fn entry(
    nested: Nested,
    values: &IndexMap<String, CallbackValue>,
    name: &str,
) -> Result<GenericApiEntry, ConfigError> {
    let path = |key: &str| format!("callback_settings.{name}.{key}");
    let timeout_path = path("timeout");
    let timeout = number(values, "timeout", &timeout_path, parse_float)?
        .map(|seconds| {
            Duration::try_from_secs_f64(seconds).map_err(|_invalid| ConfigError::InvalidScalar {
                path: timeout_path.clone(),
                value: false,
            })
        })
        .transpose()?;
    let max_retries = number(values, "max_retries", &path("max_retries"), parse_count)?;
    let retry_delay = number(values, "retry_delay", &path("retry_delay"), parse_float)?;
    Ok(GenericApiEntry {
        endpoint: scalar_text(values, "endpoint", &path("endpoint"))?.map(SecretString::from),
        headers: nested.headers,
        event_types: nested.event_types,
        log_format: scalar_text(values, "log_format", &path("log_format"))?,
        max_retries: max_retries.unwrap_or(0).max(0),
        retry_delay: retry_delay.unwrap_or(0.0_f64).max(0.0_f64),
        timeout,
    })
}
