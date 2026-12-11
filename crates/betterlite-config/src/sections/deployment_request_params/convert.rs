use std::str::FromStr;

use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};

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

pub(super) fn modalities(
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

// A number field's scalar, read from the YAML spelling or the environment variable it names.
pub(super) fn resolved_scalar<T, L, F>(
    raw: Option<RawParam>,
    path: &str,
    lookup: &L,
    parser: F,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    T: FromStr,
    F: Fn(&str, &str) -> Result<T, ConfigError>,
{
    let Some(raw) = raw else {
        return Ok(None);
    };
    let RawParam::Scalar(value) = raw else {
        return Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        });
    };
    resolve_number(Some(value), path, lookup, parser)
}

fn text(raw: Option<RawParam>, path: &str) -> Result<Option<String>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawParam::Scalar(RawNumber::Text(text))) => Ok(Some(text)),
        Some(RawParam::Scalar(_)) | Some(RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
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
    let Some(text) = text(raw, path)? else {
        return Ok(None);
    };
    Ok(Some(resolve_string(text, path, lookup)?))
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
    if let Some(RawParam::Scalar(RawNumber::Boolean(value))) = &raw {
        return Ok(Some(*value));
    }
    let Some(text) = text(raw, path)? else {
        return Ok(None);
    };
    let Some(variable) = text.strip_prefix("os.environ/").map(str::to_owned) else {
        return Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        });
    };
    let resolved = resolve_string(text, path, lookup)?;
    betterlite_env::flag(&variable, &resolved)
}

pub(super) fn parse_seed(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse().map_err(|source| ConfigError::InvalidInteger {
        path: path.to_owned(),
        source,
    })
}

// Keep the integer or decimal spelling the YAML gave, as LiteLLM's Python value does.
pub(super) fn number(text: &str, path: &str) -> Result<Number, ConfigError> {
    let _validated = parse_float(text, path)?;
    text.parse().map_err(|_source| ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}

// the JSON kind an OpenAI param declares, so a wrongly shaped structured value fails at load
pub(super) enum Shape {
    Object,
    List,
    TextOrObject,
    Stop,
}

pub(super) fn check_shape(
    raw: Option<Json>,
    path: &str,
    shape: Shape,
) -> Result<Option<Json>, ConfigError> {
    let accepted = raw.as_ref().is_none_or(|value| shape_accepts(value, shape));
    if accepted {
        return Ok(raw);
    }
    Err(ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}

fn shape_accepts(value: &Json, shape: Shape) -> bool {
    match (value, shape) {
        (Json::Object(_), Shape::Object | Shape::TextOrObject)
        | (Json::Text(_), Shape::TextOrObject | Shape::Stop)
        | (Json::List(_), Shape::List) => true,
        (Json::List(items), Shape::Stop) => items.iter().all(|item| matches!(item, Json::Text(_))),
        _ => false,
    }
}
