use super::{HeaderDefaults, RawParams};
use std::fmt;
use std::str::FromStr;

use betterlite_models::decisions::Json;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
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
    let Some(given) = raw else {
        return Ok(None);
    };
    let RawParam::Scalar(value) = given else {
        return Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        });
    };
    resolve_number(Some(value), path, lookup, parser)
}

fn text(raw: Option<RawParam>, path: &str) -> Result<Option<String>, ConfigError> {
    let Some(given) = raw else {
        return Ok(None);
    };
    let RawParam::Scalar(RawNumber::Text(text)) = given else {
        return Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        });
    };
    Ok(Some(text))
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
    Ok(betterlite_env::flag(&variable, &resolved)?)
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

#[serde_with::skip_serializing_none]
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct EmbeddingDefaults {
    input_type: Option<String>,
    use_cache: Option<bool>,
    wait_for_model: Option<bool>,
    encoding_format: Option<String>,
    normalize: Option<bool>,
    dimensions: Option<i64>,
    top_k: Option<u32>,
    min_length: Option<u32>,
    max_length: Option<u32>,
    max_time: Option<Number>,
    repetition_penalty: Option<Number>,
    headers: Option<HeaderDefaults>,
    extra_headers: Option<HeaderDefaults>,
}

impl fmt::Debug for EmbeddingDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmbeddingDefaults")
    }
}

pub(super) fn embedding_options<L>(
    raw: &mut RawParams,
    prefix: &str,
    lookup: &L,
) -> Result<EmbeddingDefaults, ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |key| format!("{prefix}.{key}");
    let flag = |value, key| {
        // The router's resolved rows carry values read from the environment as text.
        if let Some(RawParam::Scalar(RawNumber::Text(text))) = &value
            && !text.starts_with("os.environ/")
        {
            return betterlite_env::flag(&path(key), text).map_err(ConfigError::from);
        }
        flag_param(value, &path(key), lookup)
    };
    let integer = |value, key| resolved_scalar(value, &path(key), lookup, parse_integer);
    let decimal = |value, key| resolved_scalar(value, &path(key), lookup, number);
    let text = |value, key| text_param(value, &path(key), lookup);
    let signed = |value, key| resolved_scalar(value, &path(key), lookup, parse_seed);
    Ok(EmbeddingDefaults {
        input_type: text(raw.input_type.take(), "input_type")?,
        use_cache: flag(raw.use_cache.take(), "use_cache")?,
        wait_for_model: flag(raw.wait_for_model.take(), "wait_for_model")?,
        encoding_format: text(raw.encoding_format.take(), "encoding_format")?,
        normalize: flag(raw.normalize.take(), "normalize")?,
        dimensions: signed(raw.dimensions.take(), "dimensions")?,
        top_k: integer(raw.top_k.take(), "top_k")?,
        min_length: integer(raw.min_length.take(), "min_length")?,
        max_length: integer(raw.max_length.take(), "max_length")?,
        max_time: decimal(raw.max_time.take(), "max_time")?,
        repetition_penalty: decimal(raw.repetition_penalty.take(), "repetition_penalty")?,
        headers: raw.headers.take(),
        extra_headers: raw.extra_headers.take(),
    })
}
