use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number};
use crate::sections::bedrock_legacy_models::families::{Penalty, PenaltyValue, StopValue};

// OpenAI's stop is one string or a list of strings, and the Bedrock list keeps its own shape.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawStop {
    One(String),
    Many(Vec<String>),
    Other(IgnoredAny),
}

// AI21's penalty block is a free-form map; an OpenAI deployment carries a bare number in the slot.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawPenalty {
    Block(Penalty),
    Number(RawNumber),
    Other(IgnoredAny),
}

pub(super) fn stop_value(
    raw: Option<RawStop>,
    path: &str,
) -> Result<Option<StopValue>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawStop::One(text)) => Ok(Some(StopValue::One(text))),
        Some(RawStop::Many(items)) => Ok(Some(StopValue::Many(items))),
        Some(RawStop::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

pub(super) fn penalty_value<L>(
    raw: Option<RawPenalty>,
    path: &str,
    lookup: &L,
) -> Result<Option<PenaltyValue>, ConfigError>
where
    L: EnvironmentLookup,
{
    match raw {
        None => Ok(None),
        Some(RawPenalty::Block(fields)) => Ok(Some(PenaltyValue::Block(fields))),
        Some(RawPenalty::Number(scalar)) => {
            let parsed = resolve_number(Some(scalar), path, lookup, number)?;
            Ok(parsed.map(PenaltyValue::Number))
        }
        Some(RawPenalty::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

// Keep the integer or decimal spelling the YAML gave, as LiteLLM's Python value does.
pub(super) fn number(text: &str, path: &str) -> Result<Number, ConfigError> {
    let _validated = parse_float(text, path)?;
    text.parse().map_err(|_source| ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    })
}
