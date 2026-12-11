use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, parse_integer, resolve_number, resolve_string};

// one YAML scalar of any kind, or another shape that convert refuses where the value enters
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawParam {
    Scalar(RawNumber),
    Other(IgnoredAny),
}

// OpenAI types modalities as a list of strings, and any other shape enters here only to be refused
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawModalities {
    Many(Vec<String>),
    Other(IgnoredAny),
}

pub(super) fn scalar(raw: Option<RawParam>, path: &str) -> Result<Option<RawNumber>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(value)) => Ok(Some(value)),
        Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

pub(super) fn text_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(RawNumber::Text(text))) => {
            Ok(Some(resolve_string(text, path, lookup)?))
        }
        Some(RawParam::Scalar(_)) | Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

pub(super) fn number_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<Number>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, number)
}

pub(super) fn integer_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<u32>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, parse_integer)
}

pub(super) fn seed_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<i64>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(scalar(raw, path)?, path, lookup, parse_seed)
}

// a text is a bool only through LiteLLM's os.environ/ marker, which reads into the declared type
pub(super) fn flag_param<L>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(RawNumber::Boolean(value))) => Ok(Some(value)),
        Some(RawParam::Scalar(RawNumber::Text(text))) => {
            let Some(variable) = text.strip_prefix("os.environ/") else {
                return Err(ConfigError::InvalidScalar {
                    path: path.to_owned(),
                    value: false,
                });
            };
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(variable, &resolved)?)
        }
        Some(RawParam::Scalar(_)) | Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

pub(super) fn modality_list(
    raw: Option<RawModalities>,
    path: &str,
) -> Result<Option<Vec<String>>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawModalities::Many(items)) => Ok(Some(items)),
        Some(RawModalities::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn parse_seed(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse().map_err(|source| ConfigError::InvalidInteger {
        path: path.to_owned(),
        source,
    })
}

// Keep the integer or decimal spelling the YAML gave, as LiteLLM's Python value does.
fn number(text: &str, path: &str) -> Result<Number, ConfigError> {
    let _validated = parse_float(text, path)?;
    text.parse().map_err(|_source| ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}
