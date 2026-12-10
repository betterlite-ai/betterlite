use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;
use serde::de::IgnoredAny;

use super::RawFlag;
use crate::loader::ConfigError;

const MODE_KEY: &str = "mode";
const TIMEOUT_KEY: &str = "health_check_timeout";
const DISABLE_BACKGROUND_KEY: &str = "disable_background_health_check";
const PARAMS_KEY: &str = "health_check_params";
const MODEL_KEY: &str = "health_check_model";
const MAX_TOKENS_KEY: &str = "health_check_max_tokens";
const MAX_TOKENS_REASONING_KEY: &str = "health_check_max_tokens_reasoning";
const MAX_TOKENS_NON_REASONING_KEY: &str = "health_check_max_tokens_non_reasoning";
const SUPPORTS_MAX_TOKENS_KEY: &str = "health_check_supports_max_tokens";
const REASONING_EFFORT_KEY: &str = "health_check_reasoning_effort";
const VOICE_KEY: &str = "health_check_voice";

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawDeployment {
    // absent and null both leave the deployment with no probe overrides
    model_info: Option<RawInfo>,
}

// the probe reads these keys from each deployment's model_info map, under LiteLLM's names
#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    mode: Option<RawText>,
    #[serde(rename = "health_check_timeout")]
    timeout: Option<RawSeconds>,
    #[serde(rename = "disable_background_health_check")]
    background: Option<RawFlag>,
    #[serde(rename = "health_check_params")]
    params: Option<RawParams>,
    #[serde(rename = "health_check_model")]
    model: Option<RawText>,
    #[serde(rename = "health_check_max_tokens")]
    max_tokens: Option<RawInteger>,
    #[serde(rename = "health_check_max_tokens_reasoning")]
    reasoning: Option<RawInteger>,
    #[serde(rename = "health_check_max_tokens_non_reasoning")]
    non_reasoning: Option<RawInteger>,
    #[serde(rename = "health_check_supports_max_tokens")]
    supports_max_tokens: Option<RawFlag>,
    #[serde(rename = "health_check_reasoning_effort")]
    reasoning_effort: Option<RawText>,
    #[serde(rename = "health_check_voice")]
    voice: Option<RawText>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawInteger {
    Integer(i64),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSeconds {
    Integer(i64),
    Float(f64),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawParams {
    Mapping(JsonObject),
    Other(IgnoredAny),
}

// the per-deployment model_info keys the probe reads; a value stays as configured, null included
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Deployment {
    pub mode: Option<String>,
    pub timeout: Option<f64>,
    pub background_disabled: Option<bool>,
    pub params: Option<JsonObject>,
    pub model: Option<String>,
    pub max_tokens: Option<i64>,
    pub max_tokens_reasoning: Option<i64>,
    pub max_tokens_non_reasoning: Option<i64>,
    pub supports_max_tokens: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub voice: Option<String>,
}

impl RawDeployment {
    pub(super) fn convert(self, index: usize) -> Result<Deployment, ConfigError> {
        let base = format!("model_list.{index}.model_info");
        let RawInfo {
            mode,
            timeout,
            background,
            params,
            model,
            max_tokens,
            reasoning,
            non_reasoning,
            supports_max_tokens,
            reasoning_effort,
            voice,
        } = self.model_info.unwrap_or_default();
        let reasoning_tokens = integer(reasoning, &base, MAX_TOKENS_REASONING_KEY)?;
        let non_reasoning_tokens = integer(non_reasoning, &base, MAX_TOKENS_NON_REASONING_KEY)?;
        let supports = flag(supports_max_tokens, &base, SUPPORTS_MAX_TOKENS_KEY)?;
        Ok(Deployment {
            mode: text(mode, &base, MODE_KEY)?,
            timeout: seconds(timeout, &base, TIMEOUT_KEY)?,
            background_disabled: flag(background, &base, DISABLE_BACKGROUND_KEY)?,
            params: mapping(params, &base, PARAMS_KEY)?,
            model: text(model, &base, MODEL_KEY)?,
            max_tokens: integer(max_tokens, &base, MAX_TOKENS_KEY)?,
            max_tokens_reasoning: reasoning_tokens,
            max_tokens_non_reasoning: non_reasoning_tokens,
            supports_max_tokens: supports,
            reasoning_effort: text(reasoning_effort, &base, REASONING_EFFORT_KEY)?,
            voice: text(voice, &base, VOICE_KEY)?,
        })
    }
}

fn text(value: Option<RawText>, base: &str, key: &str) -> Result<Option<String>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawText::Text(text)) => Ok(Some(text)),
        Some(RawText::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}

fn flag(value: Option<RawFlag>, base: &str, key: &str) -> Result<Option<bool>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(enabled)) => Ok(Some(enabled)),
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}

fn integer(value: Option<RawInteger>, base: &str, key: &str) -> Result<Option<i64>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawInteger::Integer(number)) => Ok(Some(number)),
        Some(RawInteger::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}

fn seconds(value: Option<RawSeconds>, base: &str, key: &str) -> Result<Option<f64>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawSeconds::Float(seconds)) => Ok(Some(seconds)),
        Some(RawSeconds::Integer(seconds)) => {
            seconds
                .to_string()
                .parse::<f64>()
                .map(Some)
                .map_err(|source| ConfigError::InvalidFloat {
                    path: format!("{base}.{key}"),
                    source,
                })
        }
        Some(RawSeconds::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}

fn mapping(
    value: Option<RawParams>,
    base: &str,
    key: &str,
) -> Result<Option<JsonObject>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawParams::Mapping(params)) => Ok(Some(params)),
        Some(RawParams::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}
