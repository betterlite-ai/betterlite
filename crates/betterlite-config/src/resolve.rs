use std::str::FromStr;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;

type Lookup<'lookup> = &'lookup dyn EnvironmentLookup;

pub(super) trait SecretText {
    fn secret_text(self) -> String;
}

impl SecretText for String {
    fn secret_text(self) -> String {
        self
    }
}

impl SecretText for SecretString {
    fn secret_text(self) -> String {
        self.expose_secret().to_owned()
    }
}

pub(super) fn resolve_secret<T>(
    value: Option<T>,
    path: &str,
    lookup: Lookup<'_>,
) -> Result<Option<SecretString>, ConfigError>
where
    T: SecretText,
{
    let Some(text) = value.map(SecretText::secret_text) else {
        return Ok(None);
    };
    let resolved = resolve_string(text, path, lookup)?;
    Ok(Some(SecretString::from(resolved)))
}

pub(super) fn resolve_string(
    value: String,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<String, ConfigError> {
    let Some(name) = value.strip_prefix("os.environ/") else {
        return Ok(value);
    };
    lookup
        .lookup(name)
        .ok_or_else(|| ConfigError::MissingEnvironment {
            variable: name.to_owned(),
            path: path.to_owned(),
        })
}

pub(super) fn parse_float(text: &str, path: &str) -> Result<f64, ConfigError> {
    let parsed = text.parse::<f64>();
    parsed.map_or_else(
        |source| {
            Err(ConfigError::InvalidFloat {
                path: path.to_owned(),
                source,
            })
        },
        Ok,
    )
}

pub(super) fn parse_integer(text: &str, path: &str) -> Result<u32, ConfigError> {
    match u32::from_str(text) {
        Ok(value) => Ok(value),
        Err(source) => Err(ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        }),
    }
}

pub(super) fn parse_money(text: &str, path: &str) -> Result<Decimal, ConfigError> {
    text.parse::<Decimal>()
        .map_err(|_source| ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        })
}

pub(super) fn resolve_number<T, F>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
    parser: F,
) -> Result<Option<T>, ConfigError>
where
    T: FromStr,
    F: Fn(&str, &str) -> Result<T, ConfigError>,
{
    let Some(number) = value else {
        return Ok(None);
    };
    if let RawNumber::Text(reference) = &number
        && let Some(name) = reference.strip_prefix("os.environ/")
    {
        let Some(text) = lookup.lookup(name) else {
            return Err(ConfigError::MissingEnvironment {
                variable: name.to_owned(),
                path: path.to_owned(),
            });
        };
        return Ok(betterlite_env::number::<T>(name, &text)?);
    }
    let text = number_text(number, path, lookup)?;
    Ok(Some(parser(&text, path)?))
}

fn number_text(
    value: RawNumber,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<String, ConfigError> {
    match value {
        RawNumber::Integer(integer) => Ok(integer.to_string()),
        RawNumber::Float(float) => Ok(float.to_string()),
        RawNumber::Text(text) => resolve_string(text, path, lookup),
        RawNumber::Boolean(boolean) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: boolean,
        }),
    }
}

// A flag key as YAML writes it: a boolean, a text that may be an os.environ/ reference, or any other value, which is refused.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawFlag {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// A YAML boolean is used as given, an os.environ/ reference is read as the flag it names, and an empty value counts as unset.
pub(super) fn resolve_flag(
    value: Option<RawFlag>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<Option<bool>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(enabled)) => Ok(Some(enabled)),
        Some(RawFlag::Text(text)) => {
            let Some(name) = text.strip_prefix("os.environ/").map(str::to_owned) else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?)
        }
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}
